//! Stars, watches, and what is recomputed after a push: primary language and search index.

use crate::app::AppContext;
use crate::auth::access;
use crate::storage::uid::Uid;
use crate::storage::{self, Cas};
use anyhow::Result;
use gitquarry_wire::without_contents;
use std::collections::BTreeSet;

/// Toggles `username`'s star on `repo_uid`: read/modify/CAS-write the user
/// plus a best-effort ±1 on the repo's own `star_count`. `None` if the user
/// vanished between the caller's own session check and this call (rare —
/// `auth::web::favorites` re-reads the etag right before this for the same
/// reason). The visibility leak-guard (don't let a new star fingerprint a
/// private repo's existence) is a session/authorization concern and stays
/// in `auth::web::favorites`, checked before this is ever called.
pub async fn toggle_star(ctx: &AppContext, username: &str, repo_uid: &Uid) -> Result<Option<(Cas, bool)>> {
    // Bounded retry, unlike most CAS writes in this codebase (best-effort,
    // a lost race just drifts a display counter by one -- see
    // `bump_star_count`'s own doc comment): a lost race here would
    // silently drop the actual toggle a rapid double-click represents,
    // while `auth::web::favorites` still reports success back to the
    // browser as if it had taken. `starred` is a single user's own small
    // set, so a fresh read + retry is cheap and just resolves the race
    // instead of misreporting it.
    const MAX_ATTEMPTS: u8 = 5;
    for _ in 0..MAX_ATTEMPTS {
        let (Some(mut user), etag) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, username).await? else {
            return Ok(None);
        };
        let now_starred = if user.starred.remove(repo_uid) {
            false
        } else {
            user.starred.insert(repo_uid.clone());
            true
        };
        let cas = access::put_user(ctx.backend().as_ref(), &ctx.cipher, &user, etag.as_deref()).await?;
        if cas == Cas::Ok {
            bump_star_count(ctx, repo_uid, now_starred).await;
            return Ok(Some((Cas::Ok, now_starred)));
        }
    }
    Ok(Some((Cas::Conflict, false)))
}

/// Best-effort ±1 on the repo's own `star_count` — same pattern as
/// `bump_fork_count`. A lost race under concurrent star/unstar just
/// drifts by one (see the field's own doc comment); not worth a retry loop
/// for a display counter. A soft-deleted repo's config is left alone: only
/// removing a star reaches one, and the count comes back one too high if the
/// repo is restored.
async fn bump_star_count(ctx: &AppContext, repo_uid: &Uid, now_starred: bool) {
    let Ok((mut config, etag)) =
        storage::settings::get_repo_config(ctx.backend().as_ref(), repo_uid.as_str(), &ctx.cipher).await
    else {
        return;
    };
    if config.deleted_at.is_some() {
        return;
    }
    if now_starred {
        config.star_count = config.star_count.saturating_add(1);
    } else {
        config.star_count = config.star_count.saturating_sub(1);
    }
    let _ = storage::settings::put_repo_config(
        ctx.backend().as_ref(),
        repo_uid.as_str(),
        &config,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await;
}

/// Best-effort refresh of `RepoConfig::primary_language` after a push —
/// same "read config, mutate, CAS put, drop the result" shape as
/// [`bump_star_count`], just called from `git::ssh`/`git::http` right after
/// a successful `receive-pack` instead of a star/watch toggle. Callers
/// `tokio::spawn` this detached (a full tree walk —
/// `git::browse::language_stats` — has no business delaying the push
/// response the client is already waiting on) which is exactly why this
/// takes its own fresh `ctx.locks` guard on `repo_uid` rather than
/// borrowing the caller's already-held `Mirror` guard: that one's lifetime
/// ends with the caller's own scope, which returns to the client long
/// before a detached task like this one is guaranteed to finish, and
/// reading a mirror after its lock's already been released (a concurrent
/// push or `mirror::gc` eviction could be touching it by then) is exactly
/// what the lock exists to prevent. Silently does nothing for an empty
/// repo (`resolve_head` returns `None`) or a repo with no
/// recognized-extension files (`language_stats` returns `[]`) — leaves
/// `primary_language` however it was, not forced back to `None`.
pub async fn update_primary_language(ctx: &AppContext, repo_uid: &Uid, git_dir: &std::path::Path) {
    let _guard = ctx.locks.lock(repo_uid.as_str()).await;
    let Ok(Some(head)) = crate::git::browse::resolve_head(git_dir).await else {
        return;
    };
    let Ok(stats) = crate::git::browse::language_stats(git_dir, &head).await else {
        return;
    };
    let Some((top_language, _bytes)) = stats.into_iter().max_by_key(|(_, bytes)| *bytes) else {
        return;
    };
    let Ok((mut config, etag)) =
        storage::settings::get_repo_config(ctx.backend().as_ref(), repo_uid.as_str(), &ctx.cipher).await
    else {
        return;
    };
    config.primary_language = Some(top_language);
    let _ = storage::settings::put_repo_config(
        ctx.backend().as_ref(),
        repo_uid.as_str(),
        &config,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await;
}

/// Rebuilds `repo_uid`'s file list, and appends whatever commits are new
/// since [`crate::storage::search_index::SearchIndex::last_indexed_sha`] (or, on a
/// first-ever build, up to [`crate::storage::search_index::MAX_INDEXED_COMMITS`]) —
/// see that module's own doc comment for why this exists at all
/// (`webui::search` reads the result instead of shelling out to `git` on
/// every query) and why this runs detached after a push, same call site
/// and same "no client is waiting on this" reasoning as
/// [`update_primary_language`]. A no-op if `git_dir` is empty
/// (`resolve_head` returns `None`) or already indexed at the current HEAD.
pub async fn update_search_index(ctx: &AppContext, repo_uid: &Uid, git_dir: &std::path::Path) {
    let _guard = ctx.locks.lock(repo_uid.as_str()).await;
    // `resolve_head` only gives the symbolic ref name (`refs/heads/main`),
    // never a commit sha — needed here so `last_indexed_sha` actually
    // changes across pushes instead of comparing the same ref-name string
    // to itself every time, which would look like "nothing changed" even
    // when new commits landed.
    let Ok(Some(head_ref)) = crate::git::browse::resolve_head(git_dir).await else {
        return;
    };
    let Ok(Some(head)) = crate::git::browse::resolve_commit(git_dir, &head_ref).await else {
        return;
    };
    let (existing, etag) = storage::search_index::get_search_index(ctx.backend().as_ref(), &ctx.cipher, repo_uid)
        .await
        .unwrap_or((None, None));
    let mut existing = existing.unwrap_or_default();
    if existing.last_indexed_sha.as_deref() == Some(head.as_str()) {
        return;
    }
    // A repack drops the indexed commit once a force push has left it behind, and
    // a fork may have got the index of a push it didn't get. What was new since
    // then can't be told, and what is indexed may be gone too.
    if let Some(prev) = &existing.last_indexed_sha
        && matches!(crate::git::browse::resolve_commit(git_dir, prev).await, Ok(None))
    {
        existing = Default::default();
    }
    let Ok(files) = crate::git::browse::search_filenames(git_dir, &head, "").await else {
        return;
    };
    let range = match &existing.last_indexed_sha {
        Some(prev) => format!("{prev}..{head}"),
        None => head.clone(),
    };
    let Ok(new_commits) =
        crate::git::browse::log(git_dir, &range, storage::search_index::MAX_INDEXED_COMMITS, None).await
    else {
        return;
    };
    let mut commits: Vec<storage::search_index::IndexedCommit> = new_commits
        .into_iter()
        .map(|c| storage::search_index::IndexedCommit {
            sha: c.sha,
            subject: c.subject,
        })
        .collect();
    commits.extend(existing.commits);
    commits.truncate(storage::search_index::MAX_INDEXED_COMMITS);

    let index = storage::search_index::SearchIndex {
        last_indexed_sha: Some(head),
        files,
        commits,
    };
    let stored =
        storage::search_index::put_search_index(ctx.backend().as_ref(), &ctx.cipher, repo_uid, &index, etag.as_deref())
            .await;
    // An error doesn't say that nothing was written.
    if !matches!(stored, Ok(Cas::Conflict))
        && let Err(e) = drop_index_if_purged(ctx, repo_uid).await
    {
        tracing::warn!(target: "gitquarry::repo", repo = %repo_uid, error = %without_contents(&e),
            "couldn't tell whether the repo was purged while it was being indexed, or delete that index");
    }
}

/// A purge that listed the repo before its index was written leaves the index
/// behind, and nothing else would ever look there again.
async fn drop_index_if_purged(ctx: &AppContext, repo_uid: &Uid) -> Result<()> {
    if ctx.remote_for_uid(repo_uid).discard_if_purged(&BTreeSet::new()).await? {
        storage::search_index::delete_search_index(ctx.backend().as_ref(), repo_uid).await?;
    }
    Ok(())
}

/// Toggles `username`'s watch on `repo_uid` — exact mirror of
/// [`toggle_star`], down to the same `None`-if-user-vanished and
/// leak-guard-stays-in-the-caller reasoning. Watching a repo doesn't
/// currently make anything happen beyond this toggle and the visible
/// count: no notification delivery exists in this codebase yet.
pub async fn toggle_watch(ctx: &AppContext, username: &str, repo_uid: &Uid) -> Result<Option<(Cas, bool)>> {
    // Bounded retry -- see `toggle_star`'s own doc comment on why this one
    // isn't left best-effort like the count it drives.
    const MAX_ATTEMPTS: u8 = 5;
    for _ in 0..MAX_ATTEMPTS {
        let (Some(mut user), etag) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, username).await? else {
            return Ok(None);
        };
        let now_watched = if user.watched.remove(repo_uid) {
            false
        } else {
            user.watched.insert(repo_uid.clone());
            true
        };
        let cas = access::put_user(ctx.backend().as_ref(), &ctx.cipher, &user, etag.as_deref()).await?;
        if cas == Cas::Ok {
            bump_watcher_count(ctx, repo_uid, now_watched).await;
            return Ok(Some((Cas::Ok, now_watched)));
        }
    }
    Ok(Some((Cas::Conflict, false)))
}

/// Best-effort ±1 on the repo's own `watcher_count` — exact mirror of
/// [`bump_star_count`], a deleted repo included.
async fn bump_watcher_count(ctx: &AppContext, repo_uid: &Uid, now_watched: bool) {
    let Ok((mut config, etag)) =
        storage::settings::get_repo_config(ctx.backend().as_ref(), repo_uid.as_str(), &ctx.cipher).await
    else {
        return;
    };
    if config.deleted_at.is_some() {
        return;
    }
    if now_watched {
        config.watcher_count = config.watcher_count.saturating_add(1);
    } else {
        config.watcher_count = config.watcher_count.saturating_sub(1);
    }
    let _ = storage::settings::put_repo_config(
        ctx.backend().as_ref(),
        repo_uid.as_str(),
        &config,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await;
}
