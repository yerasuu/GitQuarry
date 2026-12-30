//! `gitquarry repack` run beside a server that is bringing its mirror up to date
//! for a push.

use super::app;
use super::late_body::world;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use gitquarry_core::app::{AppContext, Locks};
use gitquarry_core::git::DEFAULT_MAX_PACK_SIZE_BYTES;
use gitquarry_core::maintenance::repack::{RepackOutcome, repack_repo};
use gitquarry_core::storage::Backend;
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::{PASSWORD, send};
use std::sync::Arc;

#[tokio::test]
async fn a_push_begins_although_the_packs_it_waits_for_are_replaced() {
    let w = world().await;
    let _ = w.push_to_side().await;
    let packs = w.proj.remote.list_pack_names().await.unwrap();
    assert!(packs.len() > 1, "{packs:?}");
    let (backend, cipher, uid) = (w.elsewhere.backend(), Arc::clone(&w.server.cipher), w.proj.uid.clone());
    // On a thread of its own, as its future can't be proved `Send`.
    let runtime = tokio::runtime::Handle::current();
    let repack = move || {
        runtime.block_on(repack_repo(
            &backend,
            &cipher,
            &uid,
            DEFAULT_MAX_PACK_SIZE_BYTES,
            &Locks::default(),
            async |_, _, _| Ok(Vec::new()),
        ))
    };
    let repack = async {
        let outcome = tokio::task::spawn_blocking(repack).await.unwrap().unwrap();
        assert!(matches!(outcome, RepackOutcome::Repacked { .. }), "{outcome:?}");
    };
    let bucket = Arc::new(Interrupted::new(
        w.elsewhere.backend(),
        Before::Download,
        format!("repos/{}/objects/pack/{}.idx", w.proj.uid, packs[0]),
        repack,
    ));
    // Without a mirror of the repo yet.
    let server = AppContext {
        backend: Arc::clone(&bucket) as Arc<dyn Backend>,
        cipher: Arc::clone(&w.server.cipher),
        ..gitquarry_test_support::ctx(&w.dir.path().join("another-server"))
    };

    let login = BASE64.encode(format!("alice:{PASSWORD}"));
    let request = Request::get("/alice/proj/info/refs?service=git-receive-pack")
        .header(header::AUTHORIZATION, format!("Basic {login}"))
        .body(Body::empty())
        .unwrap();
    let page = send(&app(Arc::new(server)), request).await;

    assert!(bucket.happened().await);
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains(&w.side().await), "{}", page.body);
}
