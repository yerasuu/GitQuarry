//! Publish mirrors.

mod publish_entity;
mod publish_filter;
mod publish_gc;
mod publish_history;
mod publish_inbound;
mod publish_inverse;
mod publish_preview;
mod publish_restore;
mod publish_run;

use gitquarry_core::app::AppContext;
use gitquarry_core::storage::uid::Uid;
use gitquarry_mirror_external::publish::{self, PublishMirror};
use gitquarry_test_support::store_publish_mirror;
use std::path::Path;

/// Stores `wanted` through the validated path, which only takes the URL of a
/// forge, then points its record at the local repo `target`.
async fn create_at(ctx: &AppContext, uid: &Uid, wanted: PublishMirror, target: &Path) -> PublishMirror {
    let mut mirror = publish::create(ctx, uid, wanted).await.unwrap();
    mirror.remote_url = target.to_string_lossy().into_owned();
    store(ctx, uid, &mirror).await;
    mirror
}

async fn store(ctx: &AppContext, uid: &Uid, mirror: &PublishMirror) {
    store_publish_mirror(ctx, uid, &mirror.id, mirror).await;
}

/// Saves `edit` through the `update` the settings page uses. That one only
/// takes the URL of a forge, so the record has one meanwhile.
async fn update(
    ctx: &AppContext,
    uid: &Uid,
    id: &str,
    edit: impl FnOnce(&mut PublishMirror),
) -> anyhow::Result<PublishMirror> {
    let (mut mirror, _etag) = publish::get(ctx, uid, id).await?.unwrap();
    let forge = "https://example.invalid/acme/public.git".to_string();
    let local = std::mem::replace(&mut mirror.remote_url, forge);
    store(ctx, uid, &mirror).await;
    let (mut edited, etag) = publish::get(ctx, uid, id).await?.unwrap();
    edit(&mut edited);
    let updated = publish::update(ctx, uid, &edited, &etag).await;
    if updated.is_ok() {
        mirror = edited;
    }
    mirror.remote_url = local;
    store(ctx, uid, &mirror).await;
    updated.map(|_cas| mirror)
}
