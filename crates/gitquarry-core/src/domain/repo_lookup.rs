//! Finding the repo of a name that a request sent, for whoever may not be told
//! that there is one.
//!
//! [`RepoLookup::find`] says what the name stands for, a repo or one that had it
//! before a move, and the caller decides whether the request may see it. If not,
//! [`RepoLookup::refuse`] has to come before the answer: it makes a hidden repo, one
//! that moved, a deleted or damaged one and a name nobody has take the same reads.

use crate::app::{AppContext, ResolvedRepo};
use crate::auth::access;
use crate::auth::entities::{Permission, User};
use crate::domain::repo_redirect;
use crate::storage::entities::{OwnerRef, RepoConfig};
use crate::storage::even_reads::EvenReads;
use crate::storage::settings;
use crate::storage::uid::Uid;
use anyhow::Result;
use gitquarry_wire::without_contents;

/// The most that [`RepoLookup::find`] reads: a claim whose repo goes by another
/// name now, its config and the redirect under the name.
const FOUND: usize = 3;
/// As [`FOUND`], of what isn't there: a claim and a redirect, or a config and a redirect.
const MISSING: usize = 2;

/// A repo as its own config has it.
pub struct NamedRepo {
    /// The name asked for, or the one the repo has now if it moved.
    pub full_name: String,
    pub resolved: ResolvedRepo,
    pub config: RepoConfig,
}

impl NamedRepo {
    fn new(ctx: &AppContext, uid: Uid, full_name: String, config: RepoConfig) -> Self {
        NamedRepo {
            full_name,
            resolved: ResolvedRepo {
                remote: ctx.remote_for_uid(&uid),
                uid,
            },
            config,
        }
    }
}

/// What a name stands for.
pub enum Named {
    /// The repo called so, soft-deleted ones included.
    Repo(NamedRepo),
    /// A repo that was called so before a move. Whoever may see it under its
    /// present name still has to ask [`RepoLookup::still_leads`].
    Former(NamedRepo),
    /// Nothing, or a repo whose config is missing or can't be read.
    Nothing,
}

/// Who is refused, which says how much there is to read about them.
pub enum Asker<'a> {
    /// Nobody: what isn't public needs no group read to be refused.
    Anonymous,
    /// Somebody who sent a credential that isn't good for this.
    Refused,
    User(&'a User),
}

pub struct RepoLookup<'a> {
    ctx: &'a AppContext,
    name: String,
    reads: EvenReads<'a>,
    has_read_groups: bool,
    holder: Option<Uid>,
    /// The repo whose config is there and can't be read.
    damaged: Option<(Uid, anyhow::Error)>,
}

impl<'a> RepoLookup<'a> {
    /// What `name` stands for now, past the caches.
    ///
    /// # Errors
    ///
    /// The bucket didn't answer. A damaged record is [`Named::Nothing`], and an
    /// error of [`Self::refuse`] for whoever may know of it.
    pub async fn find(ctx: &'a AppContext, name: &str) -> Result<(Self, Named)> {
        let mut lookup = RepoLookup {
            ctx,
            name: name.to_string(),
            reads: EvenReads::new(ctx),
            has_read_groups: false,
            holder: None,
            damaged: None,
        };
        let named = lookup.look().await?;
        Ok((lookup, named))
    }

    async fn look(&mut self) -> Result<Named> {
        let (ctx, reads) = (self.ctx, &self.reads);
        let claim = settings::repo_name_claim(reads.backend(), &ctx.cipher, &self.name);
        let holder = match reads.read(claim).await? {
            Ok(holder) => holder.filter(|uid| !uid.is_empty()),
            Err(e) => {
                self.damaged = Some((Uid::default(), e));
                return Ok(Named::Nothing);
            }
        };
        if let Some(uid) = &holder {
            match self.config(uid).await? {
                Some(config) if config.full_name.is_empty() || config.full_name == self.name => {
                    self.holder = Some(uid.clone());
                    return Ok(Named::Repo(NamedRepo::new(ctx, uid.clone(), self.name.clone(), config)));
                }
                Some(_) => tracing::warn!(
                    target: "gitquarry::repo",
                    repo = %uid,
                    "refused a repo's former name, which its move didn't release"
                ),
                None => {
                    self.holder = Some(uid.clone());
                    if self.damaged.is_some() {
                        return Ok(Named::Nothing);
                    }
                    tracing::warn!(target: "gitquarry::repo", repo = %uid, "refusing a repo that has no config.json");
                }
            }
        }
        let reads = &self.reads;
        let redirect = settings::repo_redirect(reads.backend(), &ctx.cipher, &self.name);
        let uid = match reads.read(redirect).await? {
            Ok(Some(uid)) => uid,
            Ok(None) => return Ok(Named::Nothing),
            Err(e) => {
                self.damaged = Some((Uid::default(), e));
                return Ok(Named::Nothing);
            }
        };
        // Another repo has taken the name, even if it can't be served.
        if holder.is_some_and(|holder| holder != uid) {
            return Ok(Named::Nothing);
        }
        Ok(match self.config(&uid).await? {
            Some(config)
                if config.deleted_at.is_none() && !config.full_name.is_empty() && config.full_name != self.name =>
            {
                Named::Former(NamedRepo::new(ctx, uid, config.full_name.clone(), config))
            }
            _ => Named::Nothing,
        })
    }

    async fn config(&mut self, uid: &Uid) -> Result<Option<RepoConfig>> {
        let reads = &self.reads;
        let config = settings::find_repo_config(reads.backend(), uid.as_str(), &self.ctx.cipher);
        match reads.read(config).await? {
            Ok(found) => Ok(found.map(|(config, _etag)| config)),
            Err(e) => {
                self.damaged = Some((uid.clone(), e));
                Ok(None)
            }
        }
    }

    /// The repo that keeps the name from being given to another, also when it is
    /// [`Named::Nothing`] for having no config or a damaged one.
    pub fn holder(&self) -> Option<&Uid> {
        self.holder.as_ref()
    }

    /// Reads the groups that the permission on `repo`, which this lookup found,
    /// depends on. Before asking for it of a [`Named::Former`], and of nothing
    /// else: those of the name asked for are the same whatever it stands for.
    ///
    /// # Errors
    ///
    /// The bucket didn't answer.
    pub async fn read_groups_of(&mut self, repo: &NamedRepo) -> Result<()> {
        if repo.full_name == self.name || std::mem::replace(&mut self.has_read_groups, true) {
            return Ok(());
        }
        // First, or the groups that both names share would be read once here and twice
        // for a name of no repo.
        self.check_asked_groups().await?;
        match repo.full_name.rsplit_once('/') {
            Some((namespace, _slug)) => self.reads.read_groups(namespace).await,
            None => Ok(()),
        }
    }

    /// Fails for a name in a damaged group, whatever the name stands for. Before a
    /// credential is looked at where only a repo that exists would have it read the
    /// groups, and fail having counted no refused credential.
    ///
    /// # Errors
    ///
    /// The bucket didn't answer, or a group in the name asked for can't be read.
    pub async fn check_asked_groups(&mut self) -> Result<()> {
        match self.read_asked_groups().await {
            Err(e) => self.fail(e).await,
            Ok(()) => Ok(()),
        }
    }

    /// `error`, from a group in the name asked for, after the reads of a refusal: any
    /// other name there fails too, but for a repo it would come sooner.
    async fn fail<T>(&mut self, error: anyhow::Error) -> Result<T> {
        self.reads.fill_groups().await?;
        self.reads.fill(FOUND, MISSING).await?;
        Err(error)
    }

    async fn read_asked_groups(&self) -> Result<()> {
        if let Some((namespace, _slug)) = self.name.rsplit_once('/') {
            let backend = self.ctx.backend();
            access::ancestor_group_chain(backend.as_ref(), &self.ctx.cipher, namespace).await?;
        }
        Ok(())
    }

    /// The permission of `user` on `repo`, which this lookup found.
    ///
    /// # Errors
    ///
    /// As [`Self::judge`].
    pub async fn permission(&mut self, user: &User, repo: &NamedRepo) -> Result<Option<Permission>> {
        let ctx = self.ctx;
        let (uid, owner) = (&repo.resolved.uid, repo.config.owner.as_ref());
        self.judge(repo, permission_at(ctx, user, &repo.full_name, uid, owner))
            .await
    }

    /// What `permission`, which is on `repo` and may read the groups in its name, comes to.
    ///
    /// # Errors
    ///
    /// The bucket didn't answer, or a group in the name asked for can't be read: the
    /// same error for any name there. One in the name of a [`Named::Former`] would say
    /// where it went, and gives no permission.
    pub async fn judge(
        &mut self,
        repo: &NamedRepo,
        permission: impl Future<Output = Result<Option<Permission>>>,
    ) -> Result<Option<Permission>> {
        self.read_groups_of(repo).await?;
        match permission.await {
            Err(e) if repo.full_name != self.name => {
                tracing::error!(
                    target: "gitquarry::repo",
                    repo = %repo.resolved.uid,
                    error = %without_contents(&e),
                    "a moved repo in a damaged group is answered as one that doesn't exist"
                );
                Ok(None)
            }
            Err(e) => self.fail(e).await,
            judged => judged,
        }
    }

    /// Whether the name asked for still leads to `repo`, a [`Named::Former`]: not
    /// once a group or an account has it, nor if the repo's present name isn't its
    /// own. Only for whoever may see `repo`, being more to read.
    ///
    /// # Errors
    ///
    /// A record can't be read.
    pub async fn still_leads(&self, repo: &NamedRepo) -> Result<bool> {
        repo_redirect::still_leads(self.ctx, &self.name, &repo.full_name, &repo.resolved.uid).await
    }

    /// Reads what is left for this refusal to have taken as much as any other.
    ///
    /// # Errors
    ///
    /// The bucket didn't answer, or the repo asked for is damaged and `asker` may
    /// see it. To anyone else it is a repo that doesn't exist, and the operator
    /// finds it in the log.
    pub async fn refuse(&mut self, asker: Asker<'_>) -> Result<()> {
        if !matches!(asker, Asker::Anonymous) {
            self.check_asked_groups().await?;
            self.reads.fill_groups().await?;
        }
        self.reads.fill(FOUND, MISSING).await?;
        let Some((uid, error)) = self.damaged.take() else {
            return Ok(());
        };
        let error = error.context(format!("the records of the repo {} can't be read", self.name));
        let sees = match asker {
            Asker::User(user) => {
                user.is_admin
                    || permission_at(self.ctx, user, &self.name, &uid, None).await? >= Some(Permission::Reporter)
            }
            Asker::Anonymous | Asker::Refused => false,
        };
        if sees {
            return Err(error);
        }
        tracing::error!(
            target: "gitquarry::repo",
            repo = %uid,
            error = %without_contents(&error),
            "a damaged repo is answered as one that doesn't exist"
        );
        Ok(())
    }
}

async fn permission_at(
    ctx: &AppContext,
    user: &User,
    full_name: &str,
    uid: &Uid,
    owner: Option<&OwnerRef>,
) -> Result<Option<Permission>> {
    access::permission_by_config(ctx.backend().as_ref(), &ctx.cipher, user, full_name, uid, owner).await
}
