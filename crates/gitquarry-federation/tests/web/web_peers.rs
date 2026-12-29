//! `/_peers` as core's proxy reaches it: through `web::router`, with the
//! session identity and CSRF token core forwards as headers.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use gitquarry_federation::access;
use gitquarry_federation::entities::Peer;
use gitquarry_federation::state::FederationState;
use gitquarry_federation::validate::PeerTransport;
use gitquarry_federation::web::router;
use gitquarry_test_support::{federation_state, send};
use std::sync::Arc;

async fn get_page(state: &Arc<FederationState>, user: Option<&str>) -> (StatusCode, String) {
    let mut req = Request::get("/_peers").header("x-gitquarry-csrf", "csrf-from-core");
    if let Some(user) = user {
        req = req.header("x-gitquarry-user", user);
    }
    let page = send(&router(Arc::clone(state)), req.body(Body::empty()).unwrap()).await;
    (page.status, page.body)
}

async fn put_peer(state: &FederationState, name: &str) {
    let peer = Peer {
        name: name.to_string(),
        web_base_url: "https://acme.example:8080".to_string(),
        git_base_url: "ssh://acme.example:2222".to_string(),
        linked_at: "2026-08-05T00:00:00Z".to_string(),
        ..Default::default()
    };
    let _ = access::put_peer(state.backend.as_ref(), &state.cipher, &peer, None)
        .await
        .unwrap();
}

#[tokio::test]
async fn is_refused_without_the_user_core_forwards() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    assert_eq!(get_page(&state, None).await.0, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn lists_each_peer_with_a_delete_button_carrying_cores_csrf_token() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    put_peer(&state, "acme-instance").await;

    let (status, html) = get_page(&state, Some("alice")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("acme-instance"));
    assert!(html.contains(r#"value="delete_peer""#));
    assert!(html.contains(r#"name="csrf" value="csrf-from-core""#));
}

#[tokio::test]
async fn shows_the_empty_hint_without_peers() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let (_, html) = get_page(&state, Some("alice")).await;
    assert!(html.contains("no linked instances yet"));
}

#[tokio::test]
async fn escapes_a_hostile_peer_name() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    put_peer(&state, r#"<script>alert('x')&"y"</script>"#).await;

    let (_, html) = get_page(&state, Some("alice")).await;
    assert!(!html.contains("<script>alert"));
    assert!(html.contains("&lt;script&gt;alert(&#39;x&#39;)&amp;&quot;y&quot;&lt;/script&gt;"));
}

async fn post(state: &Arc<FederationState>, form: &str) -> String {
    let req = Request::post("/_peers")
        .header("x-gitquarry-user", "alice")
        .header("x-gitquarry-csrf", "csrf-from-core")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(form.to_string()))
        .unwrap();
    send(&router(Arc::clone(state)), req).await.body
}

async fn stored_override(state: &FederationState, name: &str) -> Option<u32> {
    access::get_peer(state.backend.as_ref(), &state.cipher, name)
        .await
        .unwrap()
        .unwrap()
        .rate_limit_override
}

/// A peer's own public rate limit is the moderator's to set (FED-D-018),
/// and takes effect at the next request, not after a cache expires.
#[tokio::test]
async fn a_moderator_sets_and_clears_a_peers_rate_limit() {
    let dir = tempfile::tempdir().unwrap();
    let state = Arc::new(FederationState {
        rate_limit_public_max: 1,
        ..Arc::unwrap_or_clone(federation_state(dir.path(), "http://127.0.0.1:1"))
    });
    let peer = Peer {
        name: "acme".to_string(),
        web_base_url: "https://203.0.113.9".to_string(),
        git_base_url: "https://203.0.113.9".to_string(),
        ..Default::default()
    };
    let _ = access::put_peer(state.backend.as_ref(), &state.cipher, &peer, None)
        .await
        .unwrap();
    let from_acme = || async {
        let req = Request::get("/_api/banned-peers")
            .header("x-forwarded-for", "203.0.113.9")
            .body(Body::empty())
            .unwrap();
        send(&router(Arc::clone(&state)), req).await.status
    };
    assert_eq!(from_acme().await, StatusCode::OK);
    assert_eq!(from_acme().await, StatusCode::TOO_MANY_REQUESTS);

    let html = post(
        &state,
        "csrf=csrf-from-core&action=set_rate_limit&name=acme&rate_limit=5",
    )
    .await;
    assert_eq!(stored_override(&state, "acme").await, Some(5));
    assert!(html.contains(r#"name="rate_limit" value="5""#), "{html}");
    assert_eq!(from_acme().await, StatusCode::OK);

    let html = post(
        &state,
        "csrf=csrf-from-core&action=set_rate_limit&name=acme&rate_limit=lots",
    )
    .await;
    assert!(html.contains("invalid rate limit"), "{html}");
    assert_eq!(stored_override(&state, "acme").await, Some(5));

    post(
        &state,
        "csrf=csrf-from-core&action=set_rate_limit&name=acme&rate_limit=",
    )
    .await;
    assert_eq!(stored_override(&state, "acme").await, None);
}

async fn stored(state: &FederationState, name: &str) -> bool {
    access::get_peer(state.backend.as_ref(), &state.cipher, name)
        .await
        .unwrap()
        .is_some()
}

#[tokio::test]
async fn a_peer_is_not_linked_under_a_name_that_misleads() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    for (sent, name) in [
        ("%3Cb%3Eacme", "<b>acme"),
        ("%D0%B0cme", "\u{430}cme"),
        ("acme%E2%80%AEgro", "acme\u{202e}gro"),
        ("a%3Fb", "a?b"),
        ("-rf", "-rf"),
    ] {
        let html = post(
            &state,
            &format!("action=add_peer&name={sent}&web_base_url=https://a.example&git_base_url=https://a.example"),
        )
        .await;
        assert!(html.contains("invalid peer name"), "{sent}: {html}");
        assert!(!stored(&state, name).await, "{sent}");
    }
}

/// Names were only checked for separators and control characters once.
#[tokio::test]
async fn a_peer_stored_under_an_older_name_still_loads_and_is_unlinked() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    put_peer(&state, "Jos\u{e9} #1?").await;
    assert!(
        get_page(&state, Some("alice"))
            .await
            .1
            .contains("<td>Jos\u{e9} #1?</td>")
    );

    post(&state, "action=set_rate_limit&name=Jos%C3%A9+%231%3F&rate_limit=5").await;
    assert_eq!(stored_override(&state, "Jos\u{e9} #1?").await, Some(5));
    post(&state, "action=delete_peer&name=Jos%C3%A9+%231%3F").await;
    assert!(!stored(&state, "Jos\u{e9} #1?").await);
}

/// Core serves the page under a CSP without `unsafe-inline`, which drops both.
#[tokio::test]
async fn the_page_needs_no_inline_style_or_handler() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    put_peer(&state, "acme-instance").await;
    let (_, html) = get_page(&state, Some("alice")).await;
    assert!(!html.contains("style="), "{html}");
    assert!(!html.contains(" on"), "{html}");
    let level = html.split("<select name=\"access_level\"").nth(1).unwrap();
    let form = level.split("</form>").next().unwrap();
    assert!(
        form.contains("<button type=\"submit\">"),
        "no way to send the level: {form}"
    );
}

async fn send_in_spanish(state: &Arc<FederationState>, form: Option<&str>) -> String {
    let req = match form {
        Some(_) => Request::post("/_peers").header("content-type", "application/x-www-form-urlencoded"),
        None => Request::get("/_peers"),
    };
    let req = req
        .header("x-gitquarry-user", "alice")
        .header("x-gitquarry-csrf", "csrf-from-core")
        .header("x-gitquarry-locale", "es")
        .body(Body::from(form.unwrap_or_default().to_string()))
        .unwrap();
    send(&router(Arc::clone(state)), req).await.body
}

#[tokio::test]
async fn the_page_and_its_refusals_follow_the_language_core_names() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let html = send_in_spanish(&state, None).await;
    for text in ["aún no hay instancias enlazadas.", "añadir un par", "nivel de acceso"] {
        assert!(html.contains(text), "{text}: {html}");
    }
    assert!(!html.contains("add a peer"), "{html}");

    put_peer(&state, "acme").await;
    let html = send_in_spanish(&state, None).await;
    for text in [
        "solo explorar",
        "solicitar hermandad",
        "motivo (obligatorio)",
        "eliminar",
    ] {
        assert!(html.contains(text), "{text}: {html}");
    }

    for (form, answer) in [
        ("action=ban_peer&name=acme&reason=", "un veto necesita un motivo"),
        (
            "action=ban_peer&name=nobody&reason=x",
            "no hay ningún par enlazado con ese nombre: nobody",
        ),
        (
            "action=add_peer&name=-rf&web_base_url=https://a.example&git_base_url=https://a.example",
            "nombre de par no válido",
        ),
        (
            "action=add_peer&name=other&web_base_url=ftp://a.example&git_base_url=https://a.example",
            "se esperaba https:// o http://",
        ),
        (
            "action=request_sister&name=nobody",
            "no hay ningún par enlazado con ese nombre: nobody",
        ),
        (
            "action=set_rate_limit&name=acme&rate_limit=lots",
            "límite de peticiones no válido",
        ),
    ] {
        let html = send_in_spanish(&state, Some(form)).await;
        assert!(html.contains(answer), "{form}: {html}");
    }
}

#[tokio::test]
async fn why_a_peer_could_not_be_checked_follows_the_viewers_language() {
    let dir = tempfile::tempdir().unwrap();
    let lab = federation_state(dir.path(), "http://127.0.0.1:1");
    let secure = Arc::new(FederationState {
        peer_transport: PeerTransport::SecureOnly,
        ..Arc::unwrap_or_clone(Arc::clone(&lab))
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let answering = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let app = axum::Router::new().route("/garbled/_api/instance", axum::routing::get(|| async { "not json" }));
        axum::serve(listener, app).await.unwrap()
    });

    for (state, url, why) in [
        (&lab, "http://127.0.0.1:1".to_string(), "no se puede conectar con"),
        (&lab, format!("{answering}/missing"), "ha respondido 404"),
        (&lab, format!("{answering}/garbled"), "ha devuelto un JSON mal formado"),
        (
            &secure,
            "https://127.0.0.1:1".to_string(),
            "una dirección de bucle local",
        ),
    ] {
        let form = format!("action=add_peer&name=other&web_base_url={url}&git_base_url={url}");
        let html = send_in_spanish(state, Some(&form)).await;
        assert!(html.contains("no se ha podido comprobar la instancia: "), "{html}");
        assert!(html.contains(why), "{url}: {html}");
        for english in ["reach", "returned", "malformed", "refusing"] {
            assert!(!html.contains(english), "{url}: {english}: {html}");
        }
    }
}

/// What core is told to write in its audit trail for `form`, as
/// `action target detail`.
async fn reported(state: &Arc<FederationState>, form: &str) -> Option<String> {
    let req = Request::post("/_peers")
        .header("x-gitquarry-user", "alice")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(form.to_string()))
        .unwrap();
    let mut page = send(&router(Arc::clone(state)), req).await;
    assert_eq!(page.status, StatusCode::OK, "{form}");
    let note = gitquarry_wire::take_audit(&mut page.headers)?;
    Some(format!(
        "{} {} {}",
        note.action,
        note.target,
        note.detail.unwrap_or_default()
    ))
}

/// The page answers 200 either way, so this is all core has to go by.
#[tokio::test]
async fn only_an_action_that_changed_something_is_reported_for_the_audit_trail() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    put_peer(&state, "acme").await;

    for (form, expected) in [
        (
            "action=set_access_level&name=acme&access_level=full",
            Some("peer.access acme full"),
        ),
        ("action=set_access_level&name=acme&access_level=root", None),
        ("action=set_access_level&name=nobody&access_level=full", None),
        (
            "action=set_rate_limit&name=acme&rate_limit=5",
            Some("peer.rate_limit acme 5"),
        ),
        (
            "action=set_rate_limit&name=acme&rate_limit=",
            Some("peer.rate_limit acme default"),
        ),
        ("action=set_rate_limit&name=nobody&rate_limit=5", None),
        ("action=unban_peer&name=acme", None),
        ("action=ban_peer&name=acme&reason=", None),
        ("action=ban_peer&name=nobody&reason=spam", None),
        (
            "action=ban_peer&name=acme&reason=+sends+spam+",
            Some("peer.ban acme sends spam"),
        ),
        ("action=delete_peer&name=acme", None),
        ("action=request_sister&name=acme", None),
        ("action=unban_peer&name=acme", Some("peer.unban acme ")),
        // Asked for here, though nobody can be told of it.
        ("action=request_sister&name=acme", Some("peer.request_sister acme ")),
        ("action=end_sister&name=acme", Some("peer.end_sister acme ")),
        ("action=end_sister&name=nobody", None),
        (
            "action=add_peer&name=acme&web_base_url=https://a.example&git_base_url=https://a.example",
            None,
        ),
        ("action=delete_peer&name=acme", Some("peer.remove acme ")),
        ("action=delete_peer&name=acme", None),
        ("action=make_coffee&name=acme", None),
    ] {
        assert_eq!(reported(&state, form).await.as_deref(), expected, "{form}");
    }
}

#[tokio::test]
async fn an_action_on_a_peer_that_is_not_linked_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    for form in [
        "action=set_access_level&name=nobody&access_level=full",
        "action=set_rate_limit&name=nobody&rate_limit=5",
        "action=delete_peer&name=nobody",
    ] {
        let html = post(&state, form).await;
        assert!(html.contains("flash-warn") && html.contains("nobody"), "{form}: {html}");
    }
}

/// The forms of `html` whose action is `action`.
fn forms<'a>(html: &'a str, action: &str) -> Vec<&'a str> {
    let action = format!(r#"name="action" value="{action}""#);
    html.split("<form ")
        .skip(1)
        .map(|form| form.split("</form>").next().unwrap())
        .filter(|form| form.contains(&action))
        .collect()
}

/// Core puts there its control to confirm who is asking, and refuses the form
/// without it.
#[tokio::test]
async fn every_form_that_may_give_access_has_a_place_to_confirm_who_is_there() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    for name in ["plain", "asked", "banned"] {
        let peer = Peer {
            name: name.to_string(),
            web_base_url: format!("https://{name}.example:8080"),
            git_base_url: format!("ssh://{name}.example:2222"),
            sister_requested: name == "asked",
            banned: name == "banned",
            ..Default::default()
        };
        let _ = access::put_peer(state.backend.as_ref(), &state.cipher, &peer, None)
            .await
            .unwrap();
    }
    let (_, html) = get_page(&state, Some("alice")).await;

    let (block, inline) = (gitquarry_wire::IDENTITY_SLOT, gitquarry_wire::IDENTITY_SLOT_INLINE);
    assert_eq!(html.matches(block).count(), 1, "{html}");
    assert!(forms(&html, "add_peer")[0].contains(block), "{html}");
    for action in [
        "set_access_level",
        "unban_peer",
        "request_sister",
        "end_sister",
        "delete_peer",
        "set_rate_limit",
    ] {
        let forms = forms(&html, action);
        assert!(!forms.is_empty(), "no {action} in {html}");
        assert!(forms.iter().all(|form| form.contains(inline)), "{action}: {forms:?}");
    }
    let bans = forms(&html, "ban_peer");
    assert!(!bans.is_empty(), "{html}");
    assert!(bans.iter().all(|form| !form.contains(inline)), "{bans:?}");
}

#[tokio::test]
async fn a_form_core_refuses_comes_back_as_typed_and_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    put_peer(&state, "acme").await;
    put_peer(&state, "other").await;

    let typed = "action=redisplay&of=add_peer&name=new%22one&web_base_url=https%3A%2F%2Fnew.example\
                 &git_base_url=ssh%3A%2F%2Fgit%40new.example";
    let html = post(&state, typed).await;
    let add = forms(&html, "add_peer")[0];
    for value in ["new&quot;one", "https://new.example", "ssh://git@new.example"] {
        assert!(add.contains(&format!(r#"value="{value}""#)), "{value}: {add}");
    }
    assert!(!stored(&state, "new").await);

    let secret = "action=redisplay&of=add_peer&name=new&web_base_url=https%3A%2F%2Fme%3As3cr3t%40new.example";
    assert!(!post(&state, secret).await.contains("s3cr3t"));

    let level = "action=redisplay&of=set_access_level&name=acme&access_level=browse_only";
    let html = post(&state, level).await;
    let picked = r#"value="browse_only" selected"#;
    for (row, name) in forms(&html, "set_access_level").iter().zip(["acme", "other"]) {
        assert!(row.contains(&format!(r#"name="name" value="{name}""#)), "{row}");
        assert_eq!(row.contains(picked), name == "acme", "{row}");
    }
    assert!(!forms(&html, "add_peer")[0].contains(r#"value="acme""#), "{html}");

    let limit = "action=redisplay&of=set_rate_limit&name=acme&rate_limit=90%22";
    let html = post(&state, limit).await;
    for (row, name) in forms(&html, "set_rate_limit").iter().zip(["acme", "other"]) {
        assert!(row.contains(&format!(r#"name="name" value="{name}""#)), "{row}");
        assert_eq!(row.contains(r#"value="90&quot;""#), name == "acme", "{row}");
    }
    let acme = access::get_peer(state.backend.as_ref(), &state.cipher, "acme")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(acme.access_level, Peer::default().access_level);
    assert_eq!(acme.rate_limit_override, None);
}

/// Refused by federation itself, once core let it through.
#[tokio::test]
async fn a_link_that_fails_keeps_what_was_typed() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    put_peer(&state, "acme").await;

    for (web, kept) in [
        ("https%3A%2F%2Fnew.example", r#"value="https://new.example""#),
        ("ftp%3A%2F%2Fnew.example", r#"value="ftp://new.example""#),
    ] {
        let typed = format!("action=add_peer&name=acme&web_base_url={web}&git_base_url=ssh%3A%2F%2Fgit%40new.example");
        let html = post(&state, &typed).await;
        assert!(html.contains("flash-warn"), "{html}");
        let add = forms(&html, "add_peer")[0];
        for value in [r#"value="acme""#, kept, r#"value="ssh://git@new.example""#] {
            assert!(add.contains(value), "{value}: {add}");
        }
    }

    let secret = "action=add_peer&name=acme&web_base_url=https%3A%2F%2Fme%3As3cr3t%40new.example\
                  &git_base_url=https%3A%2F%2Fnew.example";
    assert!(!post(&state, secret).await.contains("s3cr3t"));

    let html = post(&state, "action=set_rate_limit&name=acme&rate_limit=lots").await;
    assert!(forms(&html, "set_rate_limit")[0].contains(r#"value="lots""#), "{html}");
    let html = post(&state, "action=set_rate_limit&name=acme&rate_limit=90").await;
    assert!(!html.contains("flash-warn"), "{html}");
    assert!(!forms(&html, "add_peer")[0].contains(r#"value="acme""#), "{html}");
}
