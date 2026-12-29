//! `{:?}` ends up in logs and error chains, so no type holding a secret may
//! print it.

use gitquarry_core::app::{ArtifactsLink, FederationLink, TrackerLink};
use gitquarry_core::auth::entities::{PersonalAccessToken, User};
use gitquarry_core::peer_guard::PeerTransport;
use gitquarry_core::storage::entities::ServerSettings;
use gitquarry_core::webhooks::{DestinationPolicy, Webhook};

const SECRET: &str = "s3cr3t-must-not-be-printed";

fn assert_hidden(value: &dyn std::fmt::Debug) {
    for shown in [format!("{value:?}"), format!("{value:#?}")] {
        assert!(!shown.contains(SECRET), "{shown}");
    }
}

#[test]
fn user_hides_password_hash_totp_secret_and_recovery_codes() {
    let user = User {
        username: "ana".to_owned(),
        password_hash: Some(SECRET.to_owned()),
        totp_secret: Some(SECRET.to_owned()),
        totp_recovery_codes: vec![SECRET.to_owned()],
        ..User::default()
    };
    assert_hidden(&user);
    assert!(format!("{user:?}").contains("ana"));
}

#[test]
fn personal_access_token_hides_its_hash() {
    assert_hidden(&PersonalAccessToken {
        token_hash: SECRET.to_owned(),
        ..PersonalAccessToken::default()
    });
}

#[test]
fn server_settings_hide_the_oidc_client_secret() {
    assert_hidden(&ServerSettings {
        oidc_client_secret: Some(SECRET.to_owned()),
        ..ServerSettings::default()
    });
}

#[test]
fn module_links_hide_the_internal_token() {
    let http = gitquarry_wire::ipc::loopback_client().unwrap();
    let base_url = "http://127.0.0.1:1".to_owned();
    assert_hidden(&FederationLink {
        base_url: base_url.clone(),
        internal_token: SECRET.to_owned(),
        http: http.clone(),
        peer_transport: PeerTransport::SecureOnly,
    });
    assert_hidden(&TrackerLink {
        base_url: base_url.clone(),
        internal_token: SECRET.to_owned(),
        http: http.clone(),
    });
    assert_hidden(&ArtifactsLink {
        base_url,
        internal_token: SECRET.to_owned(),
        http,
        max_request_bytes: 1,
    });
}

#[test]
fn webhook_urls_hide_the_credential_they_may_carry() {
    let url = format!("https://hooks.example.com/services/{SECRET}?key={SECRET}");
    assert_hidden(&Webhook {
        url: url.clone(),
        ..Webhook::default()
    });
    assert_hidden(&DestinationPolicy::default().validate_url(&url).unwrap());
}
