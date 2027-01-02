//! What each account has been told of: the issues that mention it, are assigned to
//! it or have a new comment while it follows them (`docs/tracker-concept.md`).
//!
//! An inbox holds ids and nothing of what was written, and a notice in it is no
//! proof that its account may still read the issue. So who is told is decided when
//! the notice is stored ([`deliver`]) and again by every function here that says
//! anything of an inbox: a notice whose issue its account can't read is neither
//! listed nor counted. It isn't deleted either, since a repo or a role can come
//! back.

use crate::app::AppContext;
use crate::auth::access;
use crate::auth::entities::User;
use crate::storage::uid::Uid;
use crate::storage::{entities::RepoConfig, settings};
use crate::tracker_client;
use anyhow::Result;
use futures::stream::{self, StreamExt, TryStreamExt};
use gitquarry_wire::authorship::Signature;
use gitquarry_wire::time::now_stamp;
use gitquarry_wire::tracker::{NoticeReason, NoticeRecipient, NoticesRequest, NotifiedAccount};
use gitquarry_wire::without_contents;
use s3db::{Entity, Update};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use tracing::warn;

/// Notices an inbox keeps, one for each issue. It can't pass what tracker answers
/// for in one call, 200: every one in the same repo is asked about at once.
pub const MAX_NOTICES: usize = 200;

/// Accounts or repos looked up at once.
const AT_ONCE: usize = 8;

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

/// The notices of `user` whose issues they may read now, the newest first, at most
/// [`MAX_NOTICES`]. Nothing tells that others were left out. Empty without a
/// tracker, as none leads anywhere then.
///
/// It goes by what the account itself may read: one acting through a token that
/// may do less must not be shown this.
///
/// # Errors
///
/// The inbox, a repo's config or the tracker can't be read. Never a shorter list.
pub async fn list(ctx: &AppContext, user: &User) -> Result<Vec<ReadableNotice>> {
    let (Some(tracker), false) = (&ctx.tracker, user.uid.is_empty()) else {
        return Ok(Vec::new());
    };
    let (inbox, _etag) = Inbox::COLLECTION
        .get::<Inbox>(ctx.backend().as_ref(), &ctx.cipher, user.uid.as_str())
        .await?;
    let notices = inbox.map(|inbox| inbox.notices).unwrap_or_default();
    let mut by_repo: BTreeMap<Uid, Vec<u64>> = BTreeMap::new();
    for notice in &notices {
        by_repo.entry(notice.repo.clone()).or_default().push(notice.number);
    }
    let readable: Vec<_> = stream::iter(by_repo)
        .map(|(repo, numbers)| async move {
            let Some(config) = live_config(ctx, &repo).await? else {
                return Ok(None);
            };
            let reader = access::repo_reader(ctx.backend().as_ref(), &ctx.cipher, user, &repo, &config).await?;
            let Some(reader) = reader else {
                return Ok(None);
            };
            let issues = tracker_client::brief_issues(tracker, &repo, &reader.viewer, &numbers).await?;
            let titles: HashMap<u64, String> = issues.into_iter().map(|issue| (issue.number, issue.title)).collect();
            anyhow::Ok(Some((repo, (config.full_name, titles))))
        })
        .buffer_unordered(AT_ONCE)
        .try_collect()
        .await?;
    let readable: HashMap<Uid, _> = readable.into_iter().flatten().collect();
    Ok(notices
        .iter()
        .rev()
        .filter_map(|notice| {
            let (repo_name, titles) = readable.get(&notice.repo)?;
            Some(ReadableNotice {
                notice: notice.clone(),
                repo_name: repo_name.clone(),
                title: titles.get(&notice.number)?.clone(),
            })
        })
        .collect())
}

/// How many of [`list`]'s notices aren't read.
///
/// # Errors
///
/// As [`list`].
pub async fn unread(ctx: &AppContext, user: &User) -> Result<usize> {
    let notices = list(ctx, user).await?;
    Ok(notices.iter().filter(|readable| !readable.notice.read).count())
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
