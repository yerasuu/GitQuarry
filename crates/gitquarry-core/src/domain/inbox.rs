//! What each account has been told of: the issues that mention it, are assigned to
//! it, have a question for it or an answer to one of its own, or have a new comment
//! while it follows them (`docs/tracker-concept.md`).
//!
//! An inbox holds ids and nothing of what was written, and a notice in it is no
//! proof that its account may still read the issue. So who is told is decided when
//! the notice is stored ([`deliver`]) and again by every function here that says
//! anything of an inbox: a notice whose issue its account can't read is neither
//! listed, counted nor marked as read. It isn't deleted either, since a repo or a
//! role can come back.

use crate::app::{AppContext, TrackerLink};
use crate::auth::access;
use crate::auth::entities::User;
use crate::storage::uid::Uid;
use crate::storage::{entities::RepoConfig, settings};
use crate::tracker_client;
use anyhow::{Context, Result};
use futures::stream::{self, StreamExt, TryStreamExt};
use gitquarry_wire::authorship::Signature;
use gitquarry_wire::time::now_stamp;
use gitquarry_wire::tracker::{IssueSummary, NoticeReason, NoticeRecipient, NoticesRequest, NotifiedAccount, Viewer};
use gitquarry_wire::without_contents;
use s3db::{Entity, Update};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use tracing::warn;

/// Notices an inbox keeps, one for each issue. It can't pass what tracker answers
/// for in one call, 200: every one in the same repo is asked about at once.
pub const MAX_NOTICES: usize = 200;

/// Accounts or repos looked up at once.
const AT_ONCE: usize = 8;

/// Up to here [`unread`] says how many there are, and past it only that there are more.
pub const MAX_COUNTED: usize = 9;

/// Notices that [`unread`] asks about before giving up on passing [`MAX_COUNTED`]
/// because its account can't read the issues of the newest ones.
const COUNTED_OF: usize = 30;

/// An issue and why its account was told of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notice {
    pub repo: Uid,
    pub number: u64,
    /// The strongest since it was last read.
    pub reason: NoticeReason,
    /// When it last happened.
    pub at: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read: bool,
}

/// By account uid, never by name: a name passes to whoever takes it next.
#[derive(Debug, Default, Clone, Serialize, Deserialize, Entity)]
#[entity(collection = ".conf/inbox", without_history)]
struct Inbox {
    #[entity(key)]
    #[serde(default)]
    uid: String,
    /// The newest last.
    #[serde(default)]
    notices: Vec<Notice>,
}

impl Inbox {
    fn add(&mut self, mut notice: Notice) {
        if let Some(at) = self
            .notices
            .iter()
            .position(|held| held.repo == notice.repo && held.number == notice.number)
        {
            let held = self.notices.remove(at);
            if !held.read {
                notice.reason = notice.reason.max(held.reason);
            }
        }
        self.notices.push(notice);
        while self.notices.len() > MAX_NOTICES {
            let oldest_read = self.notices.iter().position(|held| held.read);
            self.notices.remove(oldest_read.unwrap_or(0));
        }
    }
}

/// A notice whose issue its account can read now.
#[derive(Debug, Clone)]
pub struct ReadableNotice {
    pub notice: Notice,
    /// The repo's full name.
    pub repo_name: String,
    /// The issue's title.
    pub title: String,
    /// Whether it is confidential, for whoever shows it to say so.
    pub confidential: bool,
}

/// How many notices an account hasn't read, as a page's header tells it.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Unread {
    /// At most [`MAX_COUNTED`].
    pub count: usize,
    pub has_more: bool,
}

/// In the chain of an error of [`list`] that came of asking the tracker, and not of
/// reading the bucket.
#[derive(Debug, Clone, Copy)]
pub struct TrackerFailed;

impl fmt::Display for TrackerFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("asking the tracker which issues of an inbox may be read")
    }
}

/// The repo `uid`, `None` also for a soft-deleted one.
async fn live_config(ctx: &AppContext, uid: &Uid) -> Result<Option<RepoConfig>> {
    let found = settings::find_repo_config(ctx.backend().as_ref(), uid.as_str(), &ctx.cipher).await?;
    Ok(found
        .map(|(config, _etag)| config)
        .filter(|config| config.deleted_at.is_none()))
}

/// The account `recipient` is, if there is one and it may read the issue.
async fn told(
    ctx: &AppContext,
    request: &NoticesRequest,
    config: &RepoConfig,
    recipient: &NoticeRecipient,
) -> Result<Option<NotifiedAccount>> {
    let name = &recipient.username;
    // No account has such a name, and reading one would fail instead of finding none.
    if *name == request.actor || access::validate_username(name).is_err() || User::COLLECTION.key(name).is_err() {
        return Ok(None);
    }
    let backend = ctx.backend();
    let (Some(user), _etag) = access::get_user(backend.as_ref(), &ctx.cipher, name).await? else {
        return Ok(None);
    };
    let is_them = match (&recipient.uid, &recipient.signed_at) {
        (None, None) => true,
        (uid, at) => Signature {
            username: name,
            uid: uid.as_ref(),
            at: at.as_deref().unwrap_or_default(),
        }
        .is_of(&user.account()),
    };
    if !is_them || user.uid.is_empty() {
        return Ok(None);
    }
    let reader = access::repo_reader(backend.as_ref(), &ctx.cipher, &user, &request.repo_uid, config).await?;
    let may_read = reader.is_some_and(|reader| reader.viewer.sees_issue(request.confidential, &request.readers));
    Ok(may_read.then_some(NotifiedAccount {
        username: user.username,
        uid: user.uid,
    }))
}

/// Stores a notice for every one of the request's recipients that is an account
/// which may read the issue, and gives those. One that can't be looked up or
/// stored is logged and doesn't keep the rest from being told.
///
/// # Errors
///
/// The repo's config can't be read; nobody was told.
pub(crate) async fn deliver(ctx: &AppContext, request: &NoticesRequest) -> Result<Vec<NotifiedAccount>> {
    let Some(config) = live_config(ctx, &request.repo_uid).await? else {
        return Ok(Vec::new());
    };
    let config = &config;
    let found: Vec<_> = stream::iter(request.recipients.clone())
        .map(|recipient| async move {
            let account = told(ctx, request, config, &recipient).await;
            (recipient.reason, account)
        })
        .buffer_unordered(AT_ONCE)
        .collect()
        .await;
    let mut accounts: BTreeMap<Uid, (String, NoticeReason)> = BTreeMap::new();
    for (reason, account) in found {
        match account {
            Ok(Some(NotifiedAccount { username, uid })) => {
                let (_name, strongest) = accounts.entry(uid).or_insert((username, reason));
                *strongest = reason.max(*strongest);
            }
            Ok(None) => {}
            Err(e) => {
                warn!(target: "gitquarry_core::inbox", repo = %request.repo_uid, issue = request.number, error = %without_contents(&e), "couldn't tell whether somebody may be told of an issue");
            }
        }
    }
    // Here and not before the lookups: until then a name may have no uid to go by.
    accounts.retain(|uid, (_name, reason)| *reason != NoticeReason::Commented || !request.muted.contains(uid));
    let at = now_stamp();
    let notices = accounts.iter().map(|(uid, (_name, reason))| {
        let notice = Notice {
            repo: request.repo_uid.clone(),
            number: request.number,
            reason: *reason,
            at: at.clone(),
            read: false,
        };
        (uid.clone(), notice)
    });
    stream::iter(notices.collect::<Vec<_>>())
        .for_each_concurrent(AT_ONCE, |(uid, notice)| async move {
            if let Err(e) = store(ctx, &uid, &notice).await {
                warn!(target: "gitquarry_core::inbox", account = %uid, error = %without_contents(&e), "couldn't store a notice");
            }
        })
        .await;
    Ok(accounts
        .into_iter()
        .map(|(uid, (username, _reason))| NotifiedAccount { username, uid })
        .collect())
}

async fn store(ctx: &AppContext, account: &Uid, notice: &Notice) -> Result<()> {
    Inbox::COLLECTION
        .update(
            ctx.backend().as_ref(),
            &ctx.cipher,
            account.as_str(),
            |inbox: &mut Inbox| {
                inbox.uid = account.to_string();
                inbox.add(notice.clone());
                Ok(Update::Write)
            },
        )
        .await?;
    Ok(())
}

/// What the inbox of `user` holds, whether or not they may still read it: for
/// [`readable`] alone, and never told to anybody. The newest first.
async fn held(ctx: &AppContext, user: &User) -> Result<Vec<Notice>> {
    if user.uid.is_empty() {
        return Ok(Vec::new());
    }
    let (inbox, _etag) = Inbox::COLLECTION
        .get::<Inbox>(ctx.backend().as_ref(), &ctx.cipher, user.uid.as_str())
        .await?;
    let mut notices = inbox.map(|inbox| inbox.notices).unwrap_or_default();
    notices.reverse();
    Ok(notices)
}

/// Those of `notices` whose issue the tracker shows to whom `viewer` gives for its
/// repo, `None` being nobody. One call to the tracker for each repo.
async fn readable<V, F>(
    ctx: &AppContext,
    tracker: &TrackerLink,
    notices: Vec<Notice>,
    viewer: V,
) -> Result<Vec<ReadableNotice>>
where
    V: Fn(Uid, RepoConfig) -> F,
    F: Future<Output = Result<Option<Viewer>>>,
{
    let mut by_repo: BTreeMap<Uid, Vec<u64>> = BTreeMap::new();
    for notice in &notices {
        by_repo.entry(notice.repo.clone()).or_default().push(notice.number);
    }
    let viewer = &viewer;
    let issues: Vec<_> = stream::iter(by_repo)
        .map(|(repo, numbers)| async move {
            let Some(config) = live_config(ctx, &repo).await? else {
                return Ok(None);
            };
            let repo_name = config.full_name.clone();
            let Some(viewer) = viewer(repo.clone(), config).await? else {
                return Ok(None);
            };
            let issues = tracker_client::brief_issues(tracker, &repo, &viewer, &numbers)
                .await
                .context(TrackerFailed)?;
            let issues: HashMap<u64, IssueSummary> = issues.into_iter().map(|issue| (issue.number, issue)).collect();
            anyhow::Ok(Some((repo, (repo_name, issues))))
        })
        .buffer_unordered(AT_ONCE)
        .try_collect()
        .await?;
    let issues: HashMap<Uid, _> = issues.into_iter().flatten().collect();
    Ok(notices
        .into_iter()
        .filter_map(|notice| {
            let (repo_name, issues) = issues.get(&notice.repo)?;
            let issue = issues.get(&notice.number)?;
            Some(ReadableNotice {
                repo_name: repo_name.clone(),
                title: issue.title.clone(),
                confidential: issue.confidential,
                notice,
            })
        })
        .collect())
}

/// Whom the tracker answers for when `user` reads the repo of `config` themselves.
async fn own_viewer(ctx: &AppContext, user: &User, repo: Uid, config: RepoConfig) -> Result<Option<Viewer>> {
    let reader = access::repo_reader(ctx.backend().as_ref(), &ctx.cipher, user, &repo, &config).await?;
    Ok(reader.map(|reader| reader.viewer))
}

/// The notices of `user` whose issues they may read now, the newest first, at most
/// [`MAX_NOTICES`]. Nothing tells that others were left out. Empty without a
/// tracker, as none leads anywhere then.
///
/// It goes by what the account itself may read: one acting through a token that
/// may do less must be given [`list_as`] instead.
///
/// # Errors
///
/// The inbox, a repo's config or the tracker can't be read. Never a shorter list.
pub async fn list(ctx: &AppContext, user: &User) -> Result<Vec<ReadableNotice>> {
    list_as(ctx, user, |repo, config| own_viewer(ctx, user, repo, config)).await
}

/// [`list`] for somebody acting for `user` who may read less than they do: `viewer`
/// says whom the tracker answers for in each repo, `None` where they read nothing.
///
/// # Errors
///
/// As [`list`], and whatever `viewer` gives.
pub(crate) async fn list_as<V, F>(ctx: &AppContext, user: &User, viewer: V) -> Result<Vec<ReadableNotice>>
where
    V: Fn(Uid, RepoConfig) -> F,
    F: Future<Output = Result<Option<Viewer>>>,
{
    let Some(tracker) = &ctx.tracker else {
        return Ok(Vec::new());
    };
    readable(ctx, tracker, held(ctx, user).await?, viewer).await
}

/// How many of [`list`]'s notices aren't read, for every page to show. It asks about
/// the newest only, a few at a time and no more than it takes to pass
/// [`MAX_COUNTED`]: the tracker reads each issue and is called for each repo. So it
/// says too few when nearly all of the newest are of issues that are gone for `user`,
/// and that isn't told either.
///
/// # Errors
///
/// As [`list`].
pub async fn unread(ctx: &AppContext, user: &User) -> Result<Unread> {
    let Some(tracker) = &ctx.tracker else {
        return Ok(Unread::default());
    };
    let mut unread = held(ctx, user).await?;
    unread.retain(|notice| !notice.read);
    unread.truncate(COUNTED_OF);
    let mut count = 0;
    for some in unread.chunks(MAX_COUNTED + 1) {
        let viewer = |repo, config| own_viewer(ctx, user, repo, config);
        count += readable(ctx, tracker, some.to_vec(), viewer).await?.len();
        if count > MAX_COUNTED {
            break;
        }
    }
    Ok(Unread {
        count: count.min(MAX_COUNTED),
        has_more: count > MAX_COUNTED,
    })
}

/// Marks as read those of `seen` that are still as they were: one that something
/// happened to since stays unread. Nothing tells which of them were there, so a
/// caller may pass on what it was sent.
///
/// # Errors
///
/// The inbox can't be read or written.
pub async fn mark_read(ctx: &AppContext, user: &User, seen: &[Notice]) -> Result<()> {
    if user.uid.is_empty() {
        return Ok(());
    }
    Inbox::COLLECTION
        .update_existing(
            ctx.backend().as_ref(),
            &ctx.cipher,
            user.uid.as_str(),
            |inbox: &mut Inbox| {
                let mut changed = Update::Keep;
                for held in inbox.notices.iter_mut().filter(|held| !held.read) {
                    if seen.contains(held) {
                        held.read = true;
                        changed = Update::Write;
                    }
                }
                Ok(changed)
            },
        )
        .await?;
    Ok(())
}

/// Removes the inbox of an account that is gone. Its uid is never another's, so
/// one that stays is only untidy.
pub(crate) async fn remove(ctx: &AppContext, account: &Uid) {
    if account.is_empty() {
        return;
    }
    let removed = match Inbox::COLLECTION.key(account.as_str()) {
        Ok(key) => ctx.backend().delete(&key).await.map(|_| ()),
        Err(e) => Err(e),
    };
    if let Err(e) = removed {
        warn!(target: "gitquarry_core::inbox", %account, error = %e, "couldn't remove the inbox of a deleted account");
    }
}
