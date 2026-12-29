//! A stand-in OpenID Connect provider: discovery, keys and a token endpoint
//! that signs what [`FakeIdp::sign_in`] said about who signed in. The browser's
//! half, the authorization page, is that same call.

use crate::authenticator::Key;
use axum::extract::{Form, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use data_encoding::BASE64URL_NOPAD;
use gitquarry_auth_crypto::oidc::{OidcClient, OidcSettings, discover};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

const CLIENT_ID: &str = "gitquarry";

#[derive(Clone)]
pub struct FakeIdp {
    issuer: String,
    /// The claims each code not exchanged yet stands for.
    codes: Arc<Mutex<HashMap<String, Value>>>,
}

fn signing_key() -> ed25519_dalek::SigningKey {
    ed25519_dalek::SigningKey::from_bytes(&[42; 32])
}

impl FakeIdp {
    pub async fn start() -> FakeIdp {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("binding");
        let issuer = format!("http://{}", listener.local_addr().expect("a bound address"));
        let idp = FakeIdp {
            issuer,
            codes: Arc::default(),
        };
        let app = Router::new()
            .route("/.well-known/openid-configuration", get(configuration))
            .route("/jwks", get(jwks))
            .route("/token", post(token))
            .with_state(idp.clone());
        tokio::spawn(async move { axum::serve(listener, app).await });
        idp
    }

    pub async fn client(&self) -> OidcClient {
        discover(&OidcSettings {
            issuer_url: Some(self.issuer.clone()),
            client_id: Some(CLIENT_ID.to_string()),
            client_secret: Some("secret".to_string()),
            redirect_base_url: Some("https://git.example.com".to_string()),
        })
        .await
        .expect("discovering the fake provider")
        .expect("every OIDC field is set")
    }

    /// Signs `email` in at the authorization URL the server redirected to.
    /// Answers the path and query the browser is sent back to; the ID token
    /// says `auth_time` only if there is one.
    pub fn sign_in(&self, authorize_url: &str, email: &str, auth_time: Option<u64>) -> String {
        let query = authorize_url.split_once('?').expect("an authorization URL").1;
        let asked: HashMap<String, String> = form_urlencoded::parse(query.as_bytes()).into_owned().collect();
        let now = gitquarry_wire::time::unix_secs();
        let mut claims = json!({
            "iss": self.issuer,
            "aud": CLIENT_ID,
            "sub": email,
            "iat": now,
            "exp": now + 300,
            "nonce": asked["nonce"],
            "email": email,
            "email_verified": true,
        });
        if let Some(at) = auth_time {
            claims["auth_time"] = at.into();
        }
        let mut codes = self.codes.lock().expect("no test panics holding it");
        let code = format!("code-{}", asked["state"]);
        let back = form_urlencoded::Serializer::new(String::new())
            .append_pair("code", &code)
            .append_pair("state", &asked["state"])
            .finish();
        codes.insert(code, claims);
        format!("/_callback?{back}")
    }
}

async fn configuration(State(idp): State<FakeIdp>) -> Json<Value> {
    let issuer = &idp.issuer;
    Json(json!({
        "issuer": issuer,
        "authorization_endpoint": format!("{issuer}/authorize"),
        "token_endpoint": format!("{issuer}/token"),
        "jwks_uri": format!("{issuer}/jwks"),
        "response_types_supported": ["code"],
        "subject_types_supported": ["public"],
        "id_token_signing_alg_values_supported": ["EdDSA"],
    }))
}

async fn jwks() -> Json<Value> {
    let x = BASE64URL_NOPAD.encode(signing_key().verifying_key().as_bytes());
    Json(json!({ "keys": [{ "kty": "OKP", "crv": "Ed25519", "use": "sig", "alg": "EdDSA", "x": x }] }))
}

async fn token(State(idp): State<FakeIdp>, Form(form): Form<HashMap<String, String>>) -> Response {
    let claims = form
        .get("code")
        .and_then(|code| idp.codes.lock().expect("no test panics holding it").remove(code));
    let Some(claims) = claims else {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "invalid_grant" }))).into_response();
    };
    let part = |value: Value| BASE64URL_NOPAD.encode(value.to_string().as_bytes());
    let signed = format!("{}.{}", part(json!({ "alg": "EdDSA", "typ": "JWT" })), part(claims));
    let signature = BASE64URL_NOPAD.encode(&Key::Ed25519(signing_key()).sign(signed.as_bytes()));
    Json(json!({
        "access_token": "unused",
        "token_type": "Bearer",
        "expires_in": 300,
        "id_token": format!("{signed}.{signature}"),
    }))
    .into_response()
}
