//! What a request that moves a ref shares with a git push: the target that
//! [`crate::mirror::receive`] lands it in and what follows once it has landed.

use super::auth::{ApiPrincipal, Area};
use super::error::{ApiError, ErrorCode};
use crate::app::{AppContext, Mirror, REQUEST_BACKEND, ResolvedRepo};
use crate::events::{self, RepoEvent};
use crate::mirror::{self, PushTarget, Refusal};
use crate::storage::Backend;
use crate::storage::uid::Uid;
use std::sync::Arc;

/// `uid` past every read cache, for a decision on refs that another process may
/// have moved, or protected, since this one last read them.
pub(super) fn latest(ctx: &AppContext, uid: &Uid) -> ResolvedRepo {
    over(ctx, uid, ctx.latest_backend())
}

fn over(ctx: &AppContext, uid: &Uid, backend: Arc<dyn Backend>) -> ResolvedRepo {
    ResolvedRepo {
        uid: uid.clone(),
        remote: REQUEST_BACKEND.sync_scope(backend, || ctx.remote_for_uid(uid)),
    }
}

/// Where [`mirror::receive`] lands a write of `principal`'s in `area` that
/// touches `paths` (`""` for the whole repo), which is asked again whether it
/// may right before its refs are stored.
pub(super) fn push_target(
    ctx: &Arc<AppContext>,
    principal: &ApiPrincipal,
    uid: &Uid,
    area: Area,
    paths: Vec<String>,
) -> PushTarget {
    let backend = ctx.latest_backend();
    let latest = over(ctx, uid, Arc::clone(&backend));
    PushTarget {
        remote: principal.guarded(ctx, &latest, area, paths).remote,
        backend,
        cipher: Arc::clone(&ctx.cipher),
    }
}

/// `refusal` as the API answers it, with `stale` for a ref that has moved.
pub(super) fn refused(refusal: Refusal, stale: impl FnOnce() -> ApiError) -> ApiError {
    match refusal {
        Refusal::Stale(_) => stale(),
        Refusal::Policy(message) => {
            // The API's caller has pushed nothing.
            let message = message.strip_prefix("push rejected: ").unwrap_or(&message);
            ApiError::new(ErrorCode::Forbidden, message.to_string())
        }
        Refusal::Access(lost) => lost.into(),
    }
}

/// Everything a push starts once `update` has landed: `mirror`, whose exclusive
/// lock is held, takes the new refs, and the repo's language, its search index
/// and whoever listens for a push follow in the background.
pub(super) async fn landed(
    ctx: &Arc<AppContext>,
    principal: &ApiPrincipal,
    uid: &Uid,
    mirror: &Mirror,
    update: events::RefUpdate,
) {
    if let Err(e) = mirror::resync_after_push(&mirror.remote, &mirror.path).await {
        tracing::warn!(target: "gitquarry::api", repo = %uid, error = %e, "couldn't re-sync the mirror after a write");
    }
    let (task_ctx, task_uid, task_path) = (Arc::clone(ctx), uid.clone(), mirror.path.clone());
    ctx.shutdown.spawn(async move {
        crate::domain::repo::update_primary_language(&task_ctx, &task_uid, &task_path).await;
        crate::domain::repo::update_search_index(&task_ctx, &task_uid, &task_path).await;
    });
    let event = RepoEvent::Push {
        repo_uid: uid.clone(),
        refs: vec![update],
        pusher: Some(principal.user().username.clone()),
    };
    let event_ctx = Arc::clone(ctx);
    ctx.shutdown.spawn(async move { events::emit(&event_ctx, event) });
}
