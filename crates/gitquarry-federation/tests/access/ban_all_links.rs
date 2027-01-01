//! An instance linked under two names, as versions up to 0.7 allowed: a ban of
//! either link cuts both off, and lifting it from either lifts it from both.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use gitquarry_federation::core_client::CoreClient;
use gitquarry_federation::domain::fork::{DestOwnerKind, RequestFork, request_fork};
use gitquarry_federation::entities::{Peer, PeerAccessLevel};
use gitquarry_federation::sister::{self, BanAction, BanEventWire, SisterBanEntry};
use gitquarry_federation::state::FederationState;
use gitquarry_federation::validate::PeerTransport::AllowInsecure;
use gitquarry_federation::web::router;
use gitquarry_federation::{access, domain};
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::{Page, federation_state, send};
use gitquarry_wire::Uid;
use s3db::Backend;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const URL: &str = "http://127.0.0.7:1";
/// The same instance as [`URL`], spelled another way.
const SAME_URL: &str = "http://127.0.0.7:1/ui/";

fn peer(name: &str, url: &str) -> Peer {
    Peer {
        name: name.to_string(),
        web_base_url: url.to_string(),
        git_base_url: url.to_string(),
        access_level: PeerAccessLevel::Full,
        link_id: name.to_string(),
        ..Default::default()
    }
}

async fn store(state: &FederationState, peer: &Peer) {
    let _ = access::put_peer(state.backend.as_ref(), &state.cipher, peer, None)
        .await
        .unwrap();
}

/// `old` and `new`, two links to one instance, and `other`, to another one.
async fn linked_twice(root: &std::path::Path) -> Arc<FederationState> {
    let state = federation_state(root, "http://127.0.0.1:1");
    store(&state, &peer("old", URL)).await;
    store(&state, &peer("new", SAME_URL)).await;
    store(&state, &peer("other", "http://127.0.0.8:1")).await;
    state
}

async fn ban(state: &FederationState, name: &str) {
    let (backend, cipher) = (state.backend.as_ref(), &state.cipher);
    let banned = domain::peer::ban(backend, cipher, name, "sends spam", "alice", AllowInsecure).await;
    assert!(banned.unwrap());
}

async fn unban(state: &FederationState, name: &str) -> bool {
    domain::peer::unban(state.backend.as_ref(), &state.cipher, name, AllowInsecure)
        .await
        .unwrap()
}

async fn stored(state: &FederationState, name: &str) -> Peer {
    access::get_peer(state.backend.as_ref(), &state.cipher, name)
        .await
        .unwrap()
        .unwrap()
}

async fn get(state: &Arc<FederationState>, uri: &str, uid: &Uid) -> Page {
    let req = Request::get(uri)
        .header("x-gitquarry-user", "alice")
        .header("x-gitquarry-user-uid", uid.to_string())
        .header("x-gitquarry-csrf", "csrf-from-core")
        .body(Body::empty())
        .unwrap();
    send(&router(Arc::clone(state)), req).await
}

/// What core is told before it lets anyone browse the peer.
async fn is_cut_off(state: &Arc<FederationState>, name: &str) -> bool {
    let page = get(state, &format!("/_internal-out/peer/{name}"), &Uid::new()).await;
    let answer: Value = serde_json::from_str(&page.body).unwrap();
    answer["banned"].as_bool().unwrap()
}

async fn post_peers(state: &Arc<FederationState>, form: &str) -> String {
    let req = Request::post("/_peers")
        .header("x-gitquarry-user", "alice")
        .header("x-gitquarry-csrf", "csrf-from-core")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(form.to_string()))
        .unwrap();
    send(&router(Arc::clone(state)), req).await.body
}

fn event(action: BanAction, name: &str, web_base_url: Option<&str>) -> BanEventWire {
    BanEventWire {
        peer_name: name.to_string(),
        git_base_url: "https://git.example".to_string(),
        web_base_url: web_base_url.map(str::to_string),
        action,
        reason: Some("abuse".to_string()),
        banned_by: "bob".to_string(),
        banned_at: Some("2026-12-01T00:00:00Z".to_string()),
    }
}

/// Applies `event` as the sister `sis` sends it.
async fn from_sister(state: &FederationState, event: &BanEventWire) {
    sister::apply_ban_event(state.backend.as_ref(), &state.cipher, "sis", event)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_ban_of_one_link_cuts_the_other_off_everywhere() {
    let dir = tempfile::tempdir().unwrap();
    let state = linked_twice(dir.path()).await;
    let (backend, cipher) = (state.backend.as_ref(), &state.cipher);
    let uid = Uid::new();
    for name in ["new", "other"] {
        domain::peer_credential::set(backend, cipher, &uid, name, "a_secret", "")
            .await
            .unwrap();
    }
    domain::peer::set_rate_limit_override(backend, cipher, "new", Some(1000))
        .await
        .unwrap();
    let credential = "/_internal-out/credential/new";
    assert_eq!(get(&state, credential, &uid).await.status, StatusCode::OK);

    ban(&state, "old").await;

    assert!(is_cut_off(&state, "old").await && is_cut_off(&state, "new").await);
    assert!(!is_cut_off(&state, "other").await);
    assert_eq!(get(&state, credential, &uid).await.status, StatusCode::FORBIDDEN);
    let other = get(&state, "/_internal-out/credential/other", &uid).await;
    assert_eq!(other.status, StatusCode::OK);

    let listed = get(&state, "/_internal-out/peers", &uid).await.body;
    let listed: Vec<Value> = serde_json::from_str(&listed).unwrap();
    let names: Vec<_> = listed.iter().map(|p| p["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["other"]);
    let repos = get(&state, "/_internal-out/peer-repos", &uid).await.body;
    assert!(!repos.contains("\"new\""), "{repos}");

    let limit = state
        .peer_overrides
        .for_ip(backend, cipher, AllowInsecure, "127.0.0.7")
        .await;
    assert_eq!(limit, None);

    let comment = json!({"peer": "new", "repo": "acme/demo", "number": 1, "body": "hi"});
    let req = Request::post("/_remote_pulls/comment")
        .header("content-type", "application/json")
        .header("x-gitquarry-user-uid", uid.to_string())
        .body(Body::from(comment.to_string()))
        .unwrap();
    let comment = send(&router(Arc::clone(&state)), req).await;
    assert_eq!(comment.status, StatusCode::FORBIDDEN, "{}", comment.body);

    let core = CoreClient::new("http://127.0.0.1:1/_internal".to_string(), "secret".to_string()).unwrap();
    let request = RequestFork {
        peer_name: "new",
        source_repo_name: "acme/demo",
        dest_full_name: "alice/demo",
        dest_owner_kind: DestOwnerKind::User,
        dest_owner_uid: &uid,
        description: None,
        acting_username: "alice",
        acting_uid: &uid,
    };
    let refused = request_fork(backend, cipher, &core, AllowInsecure, request)
        .await
        .unwrap_err();
    assert_eq!(refused.to_string(), "peer 'new' is banned: sends spam");
}

#[tokio::test]
async fn lifting_the_ban_from_either_link_opens_both_at_the_lowest_level() {
    for from in ["old", "new"] {
        let dir = tempfile::tempdir().unwrap();
        let state = linked_twice(dir.path()).await;
        let page = post_peers(&state, "action=ban_peer&name=old&reason=sends+spam").await;
        // One button per link, whichever holds the ban.
        assert_eq!(page.matches("value=\"unban_peer\"").count(), 2, "{page}");

        post_peers(&state, &format!("action=unban_peer&name={from}")).await;

        for name in ["old", "new"] {
            assert!(!is_cut_off(&state, name).await, "{name}, lifted from {from}");
            let level = stored(&state, name).await.access_level;
            assert_eq!(level, PeerAccessLevel::BrowseOnly, "{name}, lifted from {from}");
        }
        assert_eq!(stored(&state, "other").await.access_level, PeerAccessLevel::Full);
        assert!(!unban(&state, from).await, "nothing left to lift");
    }
}

/// What someone who banned the second link by hand has.
#[tokio::test]
async fn one_unban_lifts_the_bans_of_both_links() {
    let dir = tempfile::tempdir().unwrap();
    let state = linked_twice(dir.path()).await;
    ban(&state, "old").await;
    ban(&state, "new").await;

    assert!(unban(&state, "new").await);

    assert!(!is_cut_off(&state, "old").await && !is_cut_off(&state, "new").await);
}

#[tokio::test]
async fn a_sisters_ban_and_its_lifting_reach_every_link() {
    // By the name of a link, or by the address under a name nobody linked here.
    for (name, url) in [("old", None), ("evil", Some(URL))] {
        let dir = tempfile::tempdir().unwrap();
        let state = linked_twice(dir.path()).await;

        from_sister(&state, &event(BanAction::Ban, name, url)).await;
        assert!(
            is_cut_off(&state, "old").await && is_cut_off(&state, "new").await,
            "{name}"
        );
        assert!(!is_cut_off(&state, "other").await, "{name}");

        from_sister(&state, &event(BanAction::Unban, name, None)).await;
        for link in ["old", "new"] {
            assert!(!is_cut_off(&state, link).await, "{link}, banned as {name}");
            let level = stored(&state, link).await.access_level;
            assert_eq!(level, PeerAccessLevel::BrowseOnly, "{link}, banned as {name}");
        }
    }
}

#[tokio::test]
async fn an_admin_lifting_a_sisters_ban_from_one_link_keeps_it_off_all() {
    let dir = tempfile::tempdir().unwrap();
    let state = linked_twice(dir.path()).await;
    let bans = [
        event(BanAction::Ban, "old", None),
        event(BanAction::Ban, "evil", Some(URL)),
    ];
    for ban in &bans {
        from_sister(&state, ban).await;
    }

    assert!(unban(&state, "new").await);
    // Its list repeats them, and may add the other link's name.
    for ban in bans.iter().chain([&event(BanAction::Ban, "new", None)]) {
        from_sister(&state, ban).await;
    }

    assert!(!is_cut_off(&state, "old").await && !is_cut_off(&state, "new").await);
}

/// The sister relationship is both admins' decision, under whatever name.
#[tokio::test]
async fn a_sisters_ban_of_one_link_does_not_cut_off_another_that_is_a_sister() {
    let dir = tempfile::tempdir().unwrap();
    let state = linked_twice(dir.path()).await;
    sister::request(state.backend.as_ref(), &state.cipher, "new")
        .await
        .unwrap();

    from_sister(&state, &event(BanAction::Ban, "old", None)).await;
    assert!(is_cut_off(&state, "old").await && !is_cut_off(&state, "new").await);

    ban(&state, "other").await;
    ban(&state, "old").await;
    assert!(is_cut_off(&state, "new").await, "this instance's own ban does");
}

#[tokio::test]
async fn a_ban_of_another_link_suspends_the_sync_with_a_sister() {
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    let app = axum::Router::new().fallback(move || {
        counter.fetch_add(1, Ordering::SeqCst);
        async { "{}" }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let (backend, cipher) = (state.backend.as_ref(), &state.cipher);
    for (name, url) in [("sis", url.as_str()), ("twin", &url), ("other", "http://127.0.0.8:1")] {
        store(&state, &peer(name, url)).await;
    }
    sister::request(backend, cipher, "sis").await.unwrap();
    sister::confirm_after_handshake(backend, cipher, "sis", "shared")
        .await
        .unwrap();
    let opens = || async {
        let req = Request::get("/_federation/sister/bans")
            .header("authorization", "Bearer shared")
            .body(Body::empty())
            .unwrap();
        send(&router(Arc::clone(&state)), req).await.status
    };
    assert_eq!(opens().await, StatusCode::OK);

    ban(&state, "twin").await;
    ban(&state, "other").await;

    assert_eq!(opens().await, StatusCode::UNAUTHORIZED);
    assert_eq!(calls.load(Ordering::SeqCst), 0, "a banned instance was told of a ban");

    unban(&state, "twin").await;
    assert_eq!(opens().await, StatusCode::OK);
}

/// A bucket where the rate limit of `name` changes right before the next write to it.
fn contended(state: &FederationState, name: &'static str) -> Interrupted {
    let (admins, cipher) = (Arc::clone(&state.backend), Arc::clone(&state.cipher));
    Interrupted::new(
        Arc::clone(&state.backend),
        Before::Put,
        format!(".conf/peers/{name}.json"),
        async move {
            domain::peer::set_rate_limit_override(admins.as_ref(), &cipher, name, Some(7))
                .await
                .unwrap();
        },
    )
}

#[tokio::test]
async fn an_unban_that_lifts_only_some_bans_says_so_and_can_be_repeated() {
    let dir = tempfile::tempdir().unwrap();
    let state = linked_twice(dir.path()).await;
    ban(&state, "old").await;
    ban(&state, "new").await;

    let busy = contended(&state, "old");
    let partly = domain::peer::unban(&busy, &state.cipher, "new", AllowInsecure)
        .await
        .unwrap_err();

    assert!(busy.happened().await);
    let shown = partly.to_string();
    assert!(shown.contains("still banned"), "{shown}");
    assert!(shown.contains("lifted from 'new', but not from 'old'"), "{shown}");
    assert!(is_cut_off(&state, "old").await && is_cut_off(&state, "new").await);

    assert!(unban(&state, "new").await);
    assert!(!is_cut_off(&state, "old").await && !is_cut_off(&state, "new").await);
    assert_eq!(stored(&state, "old").await.rate_limit_override, Some(7));
}

#[tokio::test]
async fn a_link_changed_during_an_unban_keeps_the_ban_and_its_change() {
    let dir = tempfile::tempdir().unwrap();
    let state = linked_twice(dir.path()).await;
    ban(&state, "old").await;

    let busy = contended(&state, "new");
    let refused = domain::peer::unban(&busy, &state.cipher, "old", AllowInsecure)
        .await
        .unwrap_err();

    assert!(refused.to_string().contains("try again"), "{refused}");
    assert!(is_cut_off(&state, "old").await && is_cut_off(&state, "new").await);
    assert_eq!(stored(&state, "new").await.rate_limit_override, Some(7));
    assert!(unban(&state, "old").await);
}

/// Of the two bans here, the sister learns both and is told of both ends.
#[tokio::test]
async fn sisters_are_told_of_every_ban_an_unban_lifts() {
    let told = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let log = Arc::clone(&told);
    let app = axum::Router::new().fallback(move |body: String| {
        let event: Value = serde_json::from_str(&body).unwrap();
        let of = |key: &str| event[key].as_str().unwrap().to_string();
        log.lock().unwrap().push((of("action"), of("peer_name")));
        async { "{}" }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let state = linked_twice(dir.path()).await;
    let (backend, cipher): (&dyn Backend, _) = (state.backend.as_ref(), &state.cipher);
    store(&state, &peer("sis", &url)).await;
    sister::request(backend, cipher, "sis").await.unwrap();
    sister::confirm_after_handshake(backend, cipher, "sis", "shared")
        .await
        .unwrap();

    ban(&state, "old").await;
    ban(&state, "new").await;
    assert!(unban(&state, "old").await);

    let mut lifted: Vec<_> = told.lock().unwrap().drain(..).filter(|(a, _)| a == "unban").collect();
    lifted.sort();
    let unban_of = |name: &str| ("unban".to_string(), name.to_string());
    assert_eq!(lifted, [unban_of("new"), unban_of("old")]);
    let req = Request::get("/_federation/sister/bans")
        .header("authorization", "Bearer shared")
        .body(Body::empty())
        .unwrap();
    let left = send(&router(Arc::clone(&state)), req).await.body;
    assert!(serde_json::from_str::<Vec<SisterBanEntry>>(&left).unwrap().is_empty());
}

/// The bans it did lift had no entry in the audit trail (#1060).
#[tokio::test]
async fn an_unban_that_lifts_only_some_bans_is_reported_for_the_audit_trail() {
    let dir = tempfile::tempdir().unwrap();
    let state = linked_twice(dir.path()).await;
    ban(&state, "old").await;
    ban(&state, "new").await;
    let mut busy = Arc::into_inner(state).unwrap();
    busy.backend = Arc::new(contended(&busy, "old"));
    let app = router(Arc::new(busy));

    let unban = || {
        Request::post("/_peers")
            .header("x-gitquarry-user", "alice")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from("action=unban_peer&name=old"))
            .unwrap()
    };
    let mut page = send(&app, unban()).await;
    assert!(page.body.contains("still banned"), "{}", page.body);
    let note = gitquarry_wire::take_audit(&mut page.headers).expect("nothing for the audit trail");
    assert_eq!((note.action.as_str(), note.target.as_str()), ("peer.unban", "old"));
    let detail = note.detail.unwrap();
    assert!(
        detail.starts_with("incomplete: lifted from 'new', still banned as 'old': "),
        "{detail}"
    );
    assert!(detail.contains("try again"), "{detail}");

    let mut page = send(&app, unban()).await;
    let note = gitquarry_wire::take_audit(&mut page.headers).unwrap();
    assert_eq!((note.action.as_str(), note.detail), ("peer.unban", None));
}

/// `POST /_peers` lifting the ban of `old` while the record of `changing` is
/// being changed, and what it left for the audit trail.
async fn unban_old_while(state: FederationState, changing: &'static str) -> (Page, Option<gitquarry_wire::AuditNote>) {
    let mut busy = state;
    busy.backend = Arc::new(contended(&busy, changing));
    let req = Request::post("/_peers")
        .header("x-gitquarry-user", "alice")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from("action=unban_peer&name=old"))
        .unwrap();
    let mut page = send(&router(Arc::new(busy)), req).await;
    let note = gitquarry_wire::take_audit(&mut page.headers);
    (page, note)
}

/// Nothing changed, so there is nothing to record.
#[tokio::test]
async fn an_unban_that_changes_nothing_is_not_reported_for_the_audit_trail() {
    let dir = tempfile::tempdir().unwrap();
    let state = linked_twice(dir.path()).await;
    ban(&state, "old").await;

    let (page, note) = unban_old_while(Arc::into_inner(state).unwrap(), "new").await;

    assert!(page.body.contains("try again"), "{}", page.body);
    assert_eq!(note, None);
}

/// It leaves the instance banned, but its links at another level than an admin
/// gave them, whichever step it failed at.
#[tokio::test]
async fn an_unban_that_only_lowers_links_is_reported_for_the_audit_trail() {
    for (changing, lowered, kept) in [("old", "'a', 'new'", None), ("new", "'a'", Some("new"))] {
        let dir = tempfile::tempdir().unwrap();
        let state = linked_twice(dir.path()).await;
        store(&state, &peer("a", URL)).await;
        ban(&state, "old").await;

        let (page, note) = unban_old_while(Arc::into_inner(state).unwrap(), changing).await;

        assert!(page.body.contains("try again"), "{}", page.body);
        let note = note.expect("nothing for the audit trail");
        assert_eq!((note.action.as_str(), note.target.as_str()), ("peer.unban", "old"));
        let detail = note.detail.unwrap();
        let expected = format!("incomplete: reset to browse_only {lowered}, still banned as 'old': ");
        assert!(detail.starts_with(&expected), "{detail}");
        assert!(detail.contains("try again"), "{detail}");

        let state = federation_state(dir.path(), "http://127.0.0.1:1");
        assert_eq!(stored(&state, "a").await.access_level, PeerAccessLevel::BrowseOnly);
        if let Some(kept) = kept {
            assert_eq!(stored(&state, kept).await.access_level, PeerAccessLevel::Full);
        }
        assert!(stored(&state, "old").await.banned);
    }
}
