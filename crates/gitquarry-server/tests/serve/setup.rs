//! The first-run wizard driven over HTTP, the way an operator's browser
//! drives it: `setup::run` serves the form, a POST either re-renders it with
//! a 400 or completes setup and hands back the outcome.

use axum::http::Method;
use gitquarry::setup::{self, Prefill, WizardOutcome};
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::entities::User;
use gitquarry_core::config::{BackendConfig, BucketConfig, LocalEngine, LocalParams, S3Params};
use gitquarry_core::shutdown::Grace;
use gitquarry_federation::entities::AccessToken;
use gitquarry_test_support::fake_s3::{FakeS3, HeldAnswer};
use gitquarry_test_support::module_process::HeldRequest;
use gitquarry_webui::webui::startup_link::LinkOutput;
use gitquarry_wire::shutdown::Signals;
use s3db::Entity;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::task::JoinHandle;

struct Wizard {
    base: String,
    url: String,
    /// What the setup link carries.
    token: String,
    http: reqwest::Client,
    handle: JoinHandle<anyhow::Result<WizardOutcome>>,
}

/// `setup::run` takes an address, not a listener, so the port is free for a
/// moment between picking it and binding it, and a wizard from another test
/// can take it. Its own token tells this wizard from that one; losing the
/// port means starting over on another.
async fn start(config_path: &Path, prefill: Option<Prefill>) -> Wizard {
    let token = gitquarry_auth_crypto::random_token();
    // Redirects are asserted on, not followed.
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    for _ in 0..10 {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let base = format!("http://127.0.0.1:{port}");
        let url = format!("{base}/_setup");
        let handle = tokio::spawn({
            let config_path = config_path.to_path_buf();
            let prefill = prefill.as_ref().map(|p| Prefill {
                name: p.name.clone(),
                bucket_cfg: p.bucket_cfg.clone(),
            });
            let token = token.clone();
            async move {
                let mut signals = Signals::register()?;
                let bind = format!("127.0.0.1:{port}");
                let output = LinkOutput::Log;
                let outcome = setup::run(
                    &config_path,
                    &bind,
                    prefill,
                    token,
                    output,
                    &mut signals,
                    Grace::DEFAULT,
                )
                .await?;
                Ok(outcome.expect("no signal was sent"))
            }
        });
        if serves(&http, &format!("{url}?token={token}"), &handle).await {
            return Wizard {
                base,
                url,
                token,
                http,
                handle,
            };
        }
        let error = handle.await.unwrap().err().expect("the wizard ended without a submit");
        let lost_port = error
            .downcast_ref::<std::io::Error>()
            .is_some_and(|e| e.kind() == std::io::ErrorKind::AddrInUse);
        assert!(lost_port, "{error:#}");
    }
    panic!("setup wizard lost its port every time");
}

/// Waits until the wizard behind `handle` answers; false once it has ended
/// instead.
async fn serves(http: &reqwest::Client, url: &str, handle: &JoinHandle<anyhow::Result<WizardOutcome>>) -> bool {
    for _ in 0..500 {
        if handle.is_finished() {
            return false;
        }
        if http.get(url).send().await.is_ok_and(|resp| resp.status().is_success()) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("setup wizard never started listening");
}

fn encode(fields: &[(&str, &str)]) -> String {
    let enc = |s: &str| {
        s.bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
                _ => format!("%{b:02X}"),
            })
            .collect::<String>()
    };
    fields
        .iter()
        .map(|(k, v)| format!("{}={}", enc(k), enc(v)))
        .collect::<Vec<_>>()
        .join("&")
}

impl Wizard {
    async fn get(&self) -> String {
        self.http
            .get(format!("{}?token={}", self.url, self.token))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap()
    }

    async fn post(&self, fields: &[(&str, &str)]) -> (u16, String) {
        let mut with_token = vec![("token", self.token.as_str())];
        with_token.extend_from_slice(fields);
        self.post_raw(&with_token).await
    }

    async fn post_raw(&self, fields: &[(&str, &str)]) -> (u16, String) {
        let resp = self
            .http
            .post(&self.url)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(encode(fields))
            .send()
            .await
            .unwrap();
        (resp.status().as_u16(), resp.text().await.unwrap())
    }

    /// Submits `fields` and leaves once `held` is reached. Returns when the
    /// wizard has closed the connection, so it knows that the browser left.
    async fn leave_at(&self, held: &HeldAnswer, fields: &[(&str, &str)]) {
        let mut with_token = vec![("token", self.token.as_str())];
        with_token.extend_from_slice(fields);
        let body = encode(&with_token);
        let address = self.base.strip_prefix("http://").unwrap();
        let mut browser = tokio::net::TcpStream::connect(address).await.unwrap();
        let request = format!(
            "POST /_setup HTTP/1.1\r\nHost: x\r\nContent-Type: application/x-www-form-urlencoded\r\n\
             Content-Length: {}\r\n\r\n{body}",
            body.len()
        );
        browser.write_all(request.as_bytes()).await.unwrap();
        let limit = Duration::from_secs(60);
        let reached = tokio::time::timeout(limit, held.reached()).await;
        reached.expect("the submit never got there");
        browser.shutdown().await.unwrap();
        let mut answer = Vec::new();
        let closed = tokio::time::timeout(limit, browser.read_to_end(&mut answer)).await;
        closed.expect("the wizard never noticed that the browser left").unwrap();
        assert!(answer.is_empty(), "{}", String::from_utf8_lossy(&answer));
    }
}

/// Every field an operator must fill in regardless of driver.
fn with_admin<'a>(driver_fields: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
    let mut fields = vec![
        ("name", "main"),
        ("passphrase", "hunter2"),
        ("admin_username", "admin"),
        ("admin_password", "pw"),
        ("admin_password_confirm", "pw"),
    ];
    fields.extend_from_slice(driver_fields);
    fields
}

/// Nothing listens there: a round trip with the stored credentials fails there
/// instead of reaching AWS, which is where a blank endpoint points.
const CLOSED_ENDPOINT: &str = "https://127.0.0.1:1";

fn s3_prefill() -> Prefill {
    let mut params = S3Params::new("my-bucket", "AKIA", "s3cret".to_string().into());
    params.region = Some("us-east-1".to_string());
    params.endpoint_url = Some(CLOSED_ENDPOINT.to_string());
    params.path_style = true;
    Prefill {
        name: "main".to_string(),
        bucket_cfg: BucketConfig {
            backend: BackendConfig::S3(params),
            passphrase: "hunter2".to_string().into(),
            resilience: Default::default(),
        },
    }
}

fn local_prefill(bucket: &Path) -> Prefill {
    Prefill {
        name: "main".to_string(),
        bucket_cfg: BucketConfig {
            backend: BackendConfig::Local(LocalParams::new(bucket.to_string_lossy(), LocalEngine::Redb)),
            passphrase: "hunter2".to_string().into(),
            resilience: Default::default(),
        },
    }
}

#[tokio::test]
async fn the_root_sends_to_setup_and_the_form_posts_back_there() {
    let dir = tempfile::tempdir().unwrap();
    let wizard = start(&dir.path().join("gitquarry.toml"), None).await;
    let root = wizard.http.get(format!("{}/", wizard.base)).send().await.unwrap();
    assert_eq!(root.status().as_u16(), 303);
    assert_eq!(root.headers()["location"], "/_setup");
    assert!(wizard.get().await.contains(r#"<form method="post" action="/_setup">"#));
}

/// The wizard answers before any account exists: reaching the port first
/// must not be enough to read the form or to create the admin.
#[tokio::test]
async fn without_the_link_s_token_the_wizard_shows_and_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("gitquarry.toml");
    let bucket = dir.path().join("bucket");
    std::fs::create_dir(&bucket).unwrap();
    let wizard = start(&config, None).await;

    for url in [wizard.url.clone(), format!("{}?token=wrong", wizard.url)] {
        let resp = wizard.http.get(&url).send().await.unwrap();
        assert_eq!(resp.status().as_u16(), 403, "{url}");
        assert!(!resp.text().await.unwrap().contains("admin_password"), "{url}");
    }

    let bucket = bucket.to_string_lossy().to_string();
    let fields = with_admin(&[("driver", "local"), ("local_bucket", bucket.as_str())]);
    let (status, _) = wizard.post_raw(&fields).await;
    assert_eq!(status, 403);
    let mut wrong = vec![("token", "wrong")];
    wrong.extend_from_slice(&fields);
    let (status, _) = wizard.post_raw(&wrong).await;
    assert_eq!(status, 403);

    assert!(!config.exists());
    assert!(!wizard.handle.is_finished());
}

/// The wizard is its own short-lived server, so it has to serve the
/// stylesheet and scripts the shared page chrome links, or the one page it
/// shows renders unstyled.
#[tokio::test]
async fn every_asset_the_wizard_page_links_is_served() {
    let dir = tempfile::tempdir().unwrap();
    let wizard = start(&dir.path().join("gitquarry.toml"), None).await;
    let html = wizard.get().await;
    let assets: Vec<&str> = html
        .split(['"', '\''])
        .filter(|chunk| chunk.starts_with("/_assets/"))
        .collect();
    assert!(assets.iter().any(|a| a.starts_with("/_assets/style.css")), "{html}");
    for asset in assets {
        let resp = wizard.http.get(format!("{}{asset}", wizard.base)).send().await.unwrap();
        assert_eq!(resp.status().as_u16(), 200, "{asset}");
    }
}

#[tokio::test]
async fn blank_form_defaults_to_s3_with_every_field_empty() {
    let dir = tempfile::tempdir().unwrap();
    let wizard = start(&dir.path().join("gitquarry.toml"), None).await;
    let html = wizard.get().await;
    assert!(html.contains(r#"name="name" size="40" required autofocus value="""#));
    assert!(html.contains(r#"<option value="s3" selected>"#));
    assert!(!html.contains(r#"value="my-bucket""#));
    // Only the drivers s3db keeps: s3, r2 (the same driver) and local.
    let offered: Vec<&str> = html
        .split(r#"<option value=""#)
        .skip(1)
        .filter_map(|rest| rest.split('"').next())
        .collect();
    assert_eq!(offered, ["s3", "r2", "local"]);
    assert!(!html.contains("azure") && !html.contains("gcs"), "{html}");
}

/// The wizard is served before any admin exists, to whoever reaches the
/// port — so the stored credentials themselves never go back out.
#[tokio::test]
async fn prefilled_form_carries_the_existing_config_but_never_a_secret_or_an_admin() {
    let dir = tempfile::tempdir().unwrap();
    let wizard = start(&dir.path().join("gitquarry.toml"), Some(s3_prefill())).await;
    let html = wizard.get().await;
    for value in ["main", "my-bucket", "us-east-1", "AKIA"] {
        assert!(html.contains(&format!(r#"value="{value}""#)), "{value} not prefilled");
    }
    for secret in ["s3cret", "hunter2"] {
        assert!(!html.contains(secret), "{secret} rendered into the page");
    }
    assert!(html.contains(r#"<option value="s3" selected>"#));
    assert!(html.contains(r#"name="s3_path_style" value="1" checked"#));
    // Seeding an admin is the whole point of this run of the wizard.
    assert!(!html.contains(r#"name="admin_username" size="30" required value"#));
}

#[tokio::test]
async fn a_prefilled_local_bucket_claims_no_stored_secret_for_other_drivers() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = dir.path().join("bucket");
    let wizard = start(&dir.path().join("gitquarry.toml"), Some(local_prefill(&bucket))).await;
    let html = wizard.get().await;
    for driver in ["s3", "r2"] {
        let field = format!(r#"name="{driver}_secret_access_key" size="40">"#);
        assert!(html.contains(&field), "{driver}: {html}");
    }
    assert!(
        html.contains(r#"name="passphrase" size="40" placeholder="(stored"#),
        "{html}"
    );
}

/// Leaving a secret blank keeps the stored one only while it would go to the
/// same place: pointing the form at another endpoint with the secret left
/// blank must not hand the stored secret to that endpoint.
#[tokio::test]
async fn a_blank_secret_is_reused_only_for_the_same_destination() {
    let dir = tempfile::tempdir().unwrap();
    let wizard = start(&dir.path().join("gitquarry.toml"), Some(s3_prefill())).await;
    let s3 = |endpoint: &'static str| {
        [
            ("driver", "s3"),
            ("s3_bucket", "my-bucket"),
            ("s3_region", "us-east-1"),
            ("s3_endpoint_url", endpoint),
            ("s3_access_key_id", "AKIA"),
            ("s3_path_style", "1"),
        ]
    };
    let mut elsewhere = with_admin(&s3("https://attacker.example"));
    elsewhere.retain(|(k, _)| *k != "passphrase");
    let (status, html) = wizard.post(&elsewhere).await;
    assert_eq!(status, 400);
    assert!(html.contains("s3: secret access key is empty"), "{html}");

    // Same destination: the blanks pass validation and the stored values are
    // used for the real round trip (which then fails on the closed endpoint,
    // but never on a missing secret or passphrase).
    let mut same = with_admin(&s3(CLOSED_ENDPOINT));
    same.retain(|(k, _)| *k != "passphrase");
    let (status, html) = wizard.post(&same).await;
    assert_eq!(status, 400);
    assert!(
        !html.contains("is empty") && !html.contains("can&#39;t be empty"),
        "{html}"
    );
}

/// A bucket on MinIO at an `http://` endpoint, as set up by hand: submitting the
/// form as it came must neither ask for the secret again nor refuse the endpoint.
#[tokio::test]
async fn resubmitting_the_form_keeps_what_an_http_endpoint_needs() {
    let dir = tempfile::tempdir().unwrap();
    let params = FakeS3::start().await.params();
    let endpoint = params.endpoint_url.clone().unwrap();
    let prefill = Prefill {
        name: "main".to_string(),
        bucket_cfg: BucketConfig {
            backend: BackendConfig::S3(params),
            passphrase: "hunter2".to_string().into(),
            resilience: Default::default(),
        },
    };
    let wizard = start(&dir.path().join("gitquarry.toml"), Some(prefill)).await;

    let mut fields = with_admin(&[
        ("driver", "s3"),
        ("s3_bucket", "bucket"),
        ("s3_region", "us-east-1"),
        ("s3_endpoint_url", &endpoint),
        ("s3_access_key_id", "id"),
        ("s3_path_style", "1"),
    ]);
    fields.retain(|(k, _)| *k != "passphrase");
    let (status, html) = wizard.post(&fields).await;
    assert_eq!(status, 200, "{html}");

    let outcome = wizard.handle.await.unwrap().unwrap();
    let BackendConfig::S3(kept) = &outcome.bucket_cfg.backend else {
        panic!("another driver");
    };
    assert!(kept.allow_insecure_http);
}

/// The opt-in to plain http is for the endpoint it was written for.
#[tokio::test]
async fn an_http_endpoint_other_than_the_stored_one_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let mut prefill = s3_prefill();
    let BackendConfig::S3(params) = &mut prefill.bucket_cfg.backend else {
        panic!("another driver");
    };
    params.endpoint_url = Some("http://127.0.0.1:1".to_string());
    params.allow_insecure_http = true;
    let wizard = start(&dir.path().join("gitquarry.toml"), Some(prefill)).await;
    let (status, html) = wizard
        .post(&with_admin(&[
            ("driver", "s3"),
            ("s3_bucket", "my-bucket"),
            ("s3_region", "us-east-1"),
            ("s3_endpoint_url", "http://127.0.0.1:2"),
            ("s3_access_key_id", "AKIA"),
            ("s3_secret_access_key", "s"),
            ("s3_path_style", "1"),
        ]))
        .await;
    assert_eq!(status, 400);
    assert!(html.contains("allow_insecure_http"), "{html}");
}

#[tokio::test]
async fn a_prefilled_local_resubmit_with_a_blank_passphrase_keeps_the_stored_one() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("gitquarry.toml");
    let bucket = dir.path().join("bucket");
    std::fs::create_dir(&bucket).unwrap();
    let bucket_str = bucket.to_string_lossy().to_string();
    let prefill = Prefill {
        name: "main".to_string(),
        bucket_cfg: BucketConfig {
            backend: BackendConfig::Local(LocalParams::new(bucket_str.clone(), LocalEngine::Redb)),
            passphrase: "stored passphrase".to_string().into(),
            resilience: Default::default(),
        },
    };
    let wizard = start(&config, Some(prefill)).await;

    let mut fields = with_admin(&[("driver", "local"), ("local_bucket", &bucket_str)]);
    fields.retain(|(k, _)| *k != "passphrase");
    let (status, _) = wizard.post(&fields).await;
    assert_eq!(status, 200);
    let outcome = wizard.handle.await.unwrap().unwrap();
    assert_eq!(outcome.bucket_cfg.passphrase.expose(), "stored passphrase");
}

#[tokio::test]
async fn invalid_submissions_re_render_with_the_reason_and_write_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("gitquarry.toml");
    let wizard = start(&config, None).await;

    let cases: [(&[(&str, &str)], &str); 7] = [
        (
            &[
                ("driver", "s3"),
                ("s3_access_key_id", "k"),
                ("s3_secret_access_key", "s"),
            ],
            "s3: bucket name can&#39;t be empty",
        ),
        (
            &[("driver", "s3"), ("s3_bucket", "b"), ("s3_secret_access_key", "s")],
            "s3: access key id is empty",
        ),
        (
            &[
                ("driver", "r2"),
                ("r2_bucket", "b"),
                ("r2_access_key_id", "k"),
                ("r2_secret_access_key", "s"),
            ],
            "r2: account id is empty",
        ),
        // Dropped drivers, even with their old fields filled in.
        (
            &[
                ("driver", "azure"),
                ("azure_bucket", "c"),
                ("azure_account_name", "a"),
                ("azure_tenant_id", "t"),
                ("azure_client_id", "i"),
                ("azure_client_secret", "s"),
            ],
            "unknown driver: azure",
        ),
        (
            &[
                ("driver", "gcs"),
                ("gcs_bucket", "b"),
                ("gcs_service_account_json_path", "/k.json"),
            ],
            "unknown driver: gcs",
        ),
        (&[("driver", "local")], "local: directory can&#39;t be empty"),
        (&[("driver", "ftp")], "unknown driver: ftp"),
    ];
    for (driver_fields, reason) in cases {
        let (status, html) = wizard.post(&with_admin(driver_fields)).await;
        assert_eq!(status, 400, "{reason}");
        assert!(html.contains(reason), "expected {reason:?} in the re-rendered form");
    }

    let mut mismatch = with_admin(&[("driver", "local"), ("local_bucket", "/unused")]);
    mismatch.retain(|(k, _)| *k != "admin_password_confirm");
    mismatch.push(("admin_password_confirm", "other"));
    let (status, html) = wizard.post(&mismatch).await;
    assert_eq!(status, 400);
    assert!(html.contains("admin password and confirmation don&#39;t match"));

    assert!(!config.exists());
    assert!(!wizard.handle.is_finished());
}

#[tokio::test]
async fn a_local_submit_writes_the_config_seeds_the_admin_and_starts_on_redb() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("gitquarry.toml");
    let bucket = dir.path().join("bucket");
    std::fs::create_dir(&bucket).unwrap();
    let wizard = start(&config, None).await;

    let bucket_str = bucket.to_string_lossy();
    let (status, _) = wizard
        .post(&with_admin(&[("driver", "local"), ("local_bucket", &bucket_str)]))
        .await;
    assert_eq!(status, 200);

    let outcome = wizard.handle.await.unwrap().unwrap();
    assert_eq!(outcome.bucket, "main");
    assert!(matches!(
        &outcome.bucket_cfg.backend,
        BackendConfig::Local(LocalParams {
            engine: LocalEngine::Redb,
            ..
        })
    ));
    assert!(config.exists());
    assert_eq!(
        gitquarry_core::auth::access::list_usernames(outcome.backend.as_ref())
            .await
            .unwrap(),
        ["admin"]
    );
    let created = ["operator", "user.add_user", "admin", "is_admin=true"].map(str::to_string);
    assert_eq!(creations(&outcome).await, [created]);
}

/// Who created which account, as the audit trail of the bucket has it.
async fn creations(outcome: &WizardOutcome) -> Vec<[String; 4]> {
    let entries = gitquarry_core::storage::audit::list_recent(&outcome.backend, &outcome.cipher)
        .await
        .unwrap();
    entries
        .into_iter()
        .filter(|e| e.action.starts_with("user."))
        .map(|e| [e.actor, e.action, e.target, e.detail.unwrap_or_default()])
        .collect()
}

/// A new config for a bucket in use: whoever submitted would otherwise try to log
/// in with an account that isn't there.
#[tokio::test]
async fn a_bucket_that_already_has_users_gets_no_admin_and_the_page_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = dir.path().join("bucket");
    std::fs::create_dir(&bucket).unwrap();
    let bucket = bucket.to_string_lossy();
    let mut fields = with_admin(&[("driver", "local"), ("local_bucket", &bucket)]);
    let first = start(&dir.path().join("first.toml"), None).await;
    let (status, html) = first.post(&fields).await;
    assert_eq!(status, 200, "{html}");
    assert!(!html.contains("wasn't created"), "{html}");
    // A `redb` bucket is open in one place at a time.
    drop(first.handle.await.unwrap().unwrap());

    for (name, value) in &mut fields {
        if *name == "admin_username" {
            *value = "second";
        }
    }
    let config = dir.path().join("second.toml");
    let second = start(&config, None).await;
    let (status, html) = second.post(&fields).await;

    assert_eq!(status, 200, "{html}");
    assert!(html.contains("The admin user typed here wasn't created"), "{html}");
    assert!(html.contains("Configuration saved"), "{html}");
    assert!(config.exists());
    let outcome = second.handle.await.unwrap().unwrap();
    assert_eq!(
        access::list_usernames(outcome.backend.as_ref()).await.unwrap(),
        ["admin"]
    );
}

/// Whoever reaches the port can leave a request half sent, with no token.
#[tokio::test(flavor = "multi_thread")]
async fn a_half_sent_request_does_not_hold_the_server_back_once_setup_is_done() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = dir.path().join("bucket");
    std::fs::create_dir(&bucket).unwrap();
    let wizard = start(&dir.path().join("gitquarry.toml"), None).await;
    let bucket = bucket.to_string_lossy();
    let fields = with_admin(&[("driver", "local"), ("local_bucket", &bucket)]);
    let port = wizard.base.rsplit(':').next().unwrap().parse().unwrap();
    let hold = |body: &str| {
        let form = "Content-Type: application/x-www-form-urlencoded\r\n";
        let held = HeldRequest::open(port, "POST", "/_setup", form, body.as_bytes(), 5);
        held.wait_served(std::process::id());
        held
    };
    let _stranger = hold("token=x");
    let mut second = vec![("token", wizard.token.as_str())];
    second.extend_from_slice(&fields);
    let second = hold(&encode(&second));

    let (status, html) = wizard.post(&fields).await;
    assert_eq!(status, 200, "{html}");

    let outcome = tokio::time::timeout(Duration::from_secs(30), wizard.handle)
        .await
        .expect("the wizard waits for a request nobody finishes");
    assert_eq!(outcome.unwrap().unwrap().bucket, "main");
    // Nor can one configure anything any more.
    let late = second.finish();
    assert!(late.starts_with("HTTP/1.1 409"), "{late}");
}

#[tokio::test]
async fn a_prefilled_local_resubmit_keeps_the_engine_already_on_disk() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("gitquarry.toml");
    let bucket = dir.path().join("bucket");
    std::fs::create_dir(&bucket).unwrap();
    let bucket_str = bucket.to_string_lossy().to_string();
    #[allow(deprecated)] // the Files engine is exactly the legacy layout this must not silently flip
    let files = LocalEngine::Files;
    let prefill = Prefill {
        name: "main".to_string(),
        bucket_cfg: BucketConfig {
            backend: BackendConfig::Local(LocalParams::new(bucket_str.clone(), files)),
            passphrase: "hunter2".to_string().into(),
            resilience: Default::default(),
        },
    };
    let wizard = start(&config, Some(prefill)).await;

    let (status, _) = wizard
        .post(&with_admin(&[("driver", "local"), ("local_bucket", &bucket_str)]))
        .await;
    assert_eq!(status, 200);

    let outcome = wizard.handle.await.unwrap().unwrap();
    #[allow(deprecated)]
    let kept_files = matches!(
        &outcome.bucket_cfg.backend,
        BackendConfig::Local(LocalParams {
            engine: LocalEngine::Files,
            ..
        })
    );
    assert!(kept_files);
    // The prefill path's config already exists by definition; it's never rewritten.
    assert!(!config.exists());
}

/// Whoever is refused can still finish with another name, so the bucket never
/// ends up without an admin.
#[tokio::test]
async fn an_admin_name_taken_by_a_repo_or_a_group_is_refused_until_another_is_typed() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("gitquarry.toml");
    let bucket = dir.path().join("bucket");
    std::fs::create_dir(&bucket).unwrap();
    let bucket_str = bucket.to_string_lossy().to_string();
    let bucket_cfg = BucketConfig {
        backend: BackendConfig::Local(LocalParams::new(bucket_str.clone(), LocalEngine::Redb)),
        passphrase: "hunter2".to_string().into(),
        resilience: Default::default(),
    };
    {
        let mut live = bucket_cfg.clone();
        live.resilience.local_dir = dir.path().join("local");
        let backend = gitquarry_core::storage::build_backend(&live).unwrap().backend;
        let cipher = gitquarry_core::crypto::bootstrap::get_or_create_cipher(backend.as_ref(), "hunter2")
            .await
            .unwrap();
        let uid = gitquarry_core::storage::uid::Uid::new();
        let claimed = gitquarry_core::storage::settings::claim_repo_name_self_healing(
            backend.as_ref(),
            &cipher,
            "site",
            &uid,
            |_| async { Ok(true) },
        );
        assert!(claimed.await.unwrap());
        gitquarry_test_support::repo_config(backend.as_ref(), &cipher, &uid, "site").await;
        let left = gitquarry_core::storage::uid::Uid::new();
        let claimed = gitquarry_core::storage::settings::claim_repo_name_self_healing(
            backend.as_ref(),
            &cipher,
            "ana/secret",
            &left,
            |_| async { Ok(true) },
        );
        assert!(claimed.await.unwrap());
        gitquarry_test_support::repo_config(backend.as_ref(), &cipher, &left, "ana/secret").await;
        assert!(
            access::reserve_namespace(backend.as_ref(), &cipher, "team", "group")
                .await
                .unwrap()
        );
    }
    let prefill = Prefill {
        name: "main".to_string(),
        bucket_cfg,
    };
    let wizard = start(&config, Some(prefill)).await;
    let submit = async |username: &'static str| {
        let mut fields = with_admin(&[("driver", "local"), ("local_bucket", &bucket_str)]);
        for (name, value) in &mut fields {
            if *name == "admin_username" {
                *value = username;
            }
        }
        wizard.post(&fields).await
    };

    for (taken, reason) in [
        ("site", "is already taken"),
        ("team", "is already taken"),
        ("ana", "deleted account or group left repos under"),
    ] {
        let (status, html) = submit(taken).await;
        assert_eq!(status, 400, "{taken}: {html}");
        assert!(html.contains(reason), "{taken}: {html}");
        assert!(html.contains(r#"name="admin_username""#), "{taken}: {html}");
        assert!(!wizard.handle.is_finished(), "{taken}");
    }
    let (status, html) = submit("admin").await;
    assert_eq!(status, 200, "{html}");

    let outcome = wizard.handle.await.unwrap().unwrap();
    let backend = outcome.backend.as_ref();
    assert_eq!(access::list_usernames(backend).await.unwrap(), ["admin"]);
    let (admin, _) = access::get_user(backend, &outcome.cipher, "admin").await.unwrap();
    assert!(admin.unwrap().is_admin);
}

/// Whoever submitted would otherwise be sent to log in with a password that isn't
/// the account's.
#[tokio::test]
async fn an_admin_created_meanwhile_from_elsewhere_is_not_reported_as_this_one() {
    let dir = tempfile::tempdir().unwrap();
    let endpoint = FakeS3::start().await;
    let params = endpoint.params();
    let url = params.endpoint_url.clone().unwrap();
    let bucket_cfg = BucketConfig {
        backend: BackendConfig::S3(params),
        passphrase: "hunter2".to_string().into(),
        resilience: Default::default(),
    };
    let key = User::COLLECTION.key("admin").unwrap();
    let rival = {
        let mut live = bucket_cfg.clone();
        live.resilience.local_dir = dir.path().join("local");
        let backend = gitquarry_core::storage::build_backend(&live).unwrap().backend;
        let cipher = gitquarry_core::crypto::bootstrap::get_or_create_cipher(backend.as_ref(), "hunter2")
            .await
            .unwrap();
        // In a bucket of its own, for the record sealed as this one keeps it.
        let elsewhere = AppContext {
            cipher: Arc::new(cipher),
            ..gitquarry_test_support::ctx(&dir.path().join("elsewhere"))
        };
        let rival = gitquarry_test_support::account(&elsewhere, "admin", None).await;
        let (sealed, _) = elsewhere.backend().get(&key).await.unwrap();
        endpoint.beat_next_put(key, sealed);
        rival
    };
    let prefill = Prefill {
        name: "main".to_string(),
        bucket_cfg,
    };
    let wizard = start(&dir.path().join("gitquarry.toml"), Some(prefill)).await;
    let fields = with_admin(&[
        ("driver", "s3"),
        ("s3_bucket", "bucket"),
        ("s3_region", "us-east-1"),
        ("s3_endpoint_url", &url),
        ("s3_access_key_id", "id"),
        ("s3_path_style", "1"),
    ]);

    let (status, html) = wizard.post(&fields).await;
    assert_eq!(status, 400, "{html}");
    assert!(html.contains("was created from elsewhere meanwhile"), "{html}");
    assert!(!wizard.handle.is_finished());

    let (status, html) = wizard.post(&fields).await;
    assert_eq!(status, 200, "{html}");
    assert!(html.contains("The admin user typed here wasn't created"), "{html}");
    let outcome = wizard.handle.await.unwrap().unwrap();
    let (backend, cipher) = (outcome.backend.as_ref(), &outcome.cipher);
    let (stored, _) = access::get_user(backend, cipher, "admin").await.unwrap();
    assert_eq!(stored.unwrap().uid, rival.uid);
    let is_name_free = access::reserve_namespace(backend, cipher, "admin", "group")
        .await
        .unwrap();
    assert!(!is_name_free, "a group could take the account's name");
}

fn fake_s3_prefill(endpoint: &FakeS3) -> Prefill {
    Prefill {
        name: "main".to_string(),
        bucket_cfg: BucketConfig {
            backend: BackendConfig::S3(endpoint.params()),
            passphrase: "hunter2".to_string().into(),
            resilience: Default::default(),
        },
    }
}

/// The form of [`fake_s3_prefill`] sent as it came, with an admin.
fn fake_s3_fields(url: &str) -> Vec<(&str, &str)> {
    with_admin(&[
        ("driver", "s3"),
        ("s3_bucket", "bucket"),
        ("s3_region", "us-east-1"),
        ("s3_endpoint_url", url),
        ("s3_access_key_id", "id"),
        ("s3_path_style", "1"),
    ])
}

/// The bucket stops taking writes at the admin's record, so the name reserved
/// just before can't be given back either.
#[tokio::test]
async fn an_admin_whose_record_could_not_be_written_can_be_submitted_again() {
    let dir = tempfile::tempdir().unwrap();
    let endpoint = FakeS3::start().await;
    let url = endpoint.params().endpoint_url.unwrap();
    let wizard = start(&dir.path().join("gitquarry.toml"), Some(fake_s3_prefill(&endpoint))).await;
    let fields = fake_s3_fields(&url);

    endpoint.refuse_writes_from(User::COLLECTION.key("admin").unwrap());
    let (status, html) = wizard.post(&fields).await;
    assert_eq!(status, 400, "{html}");
    assert!(html.contains("admin not created"), "{html}");
    assert!(!wizard.handle.is_finished());

    endpoint.accept_writes();
    let (status, html) = wizard.post(&fields).await;
    assert_eq!(status, 200, "{html}");
    let outcome = wizard.handle.await.unwrap().unwrap();
    let (backend, cipher) = (outcome.backend.as_ref(), &outcome.cipher);
    let (admin, _) = access::get_user(backend, cipher, "admin").await.unwrap();
    assert!(admin.unwrap().is_admin);
    let is_name_free = access::reserve_namespace(backend, cipher, "admin", "group")
        .await
        .unwrap();
    assert!(!is_name_free, "a group could take the account's name");
}

/// The driver sends the write again and it is refused, as the record is there.
#[tokio::test]
async fn an_admin_stored_with_its_answer_lost_is_created() {
    let dir = tempfile::tempdir().unwrap();
    let endpoint = FakeS3::start().await;
    let url = endpoint.params().endpoint_url.unwrap();
    let wizard = start(&dir.path().join("gitquarry.toml"), Some(fake_s3_prefill(&endpoint))).await;

    endpoint.lose_put_reply_at(User::COLLECTION.key("admin").unwrap());
    let (status, html) = wizard.post(&fake_s3_fields(&url)).await;

    assert_eq!(status, 200, "{html}");
    let outcome = wizard.handle.await.unwrap().unwrap();
    let (backend, cipher) = (outcome.backend.as_ref(), &outcome.cipher);
    let (admin, _) = access::get_user(backend, cipher, "admin").await.unwrap();
    let by_uid = access::resolve_user_uid(backend, cipher, &admin.unwrap().uid).await;
    assert_eq!(by_uid.unwrap().unwrap().username, "admin");
    assert_eq!(creations(&outcome).await.len(), 1);
}

#[tokio::test]
async fn a_refused_submit_keeps_what_was_typed_except_the_passwords() {
    let dir = tempfile::tempdir().unwrap();
    let wizard = start(&dir.path().join("gitquarry.toml"), None).await;
    let fields = [
        ("name", "typed-name"),
        ("driver", "r2"),
        ("s3_bucket", "typed-s3-bucket"),
        ("s3_region", "typed-region"),
        ("s3_endpoint_url", "https://typed.example"),
        ("s3_access_key_id", "typed-s3-key-id"),
        ("s3_secret_access_key", "hidden-s3-secret"),
        ("s3_path_style", "1"),
        ("r2_bucket", "typed-r2-bucket"),
        ("r2_account_id", "typed-account"),
        ("r2_access_key_id", "typed-r2-key-id"),
        ("r2_secret_access_key", "hidden-r2-secret"),
        ("local_bucket", "/typed/directory"),
        ("passphrase", "hidden-passphrase"),
        ("admin_username", "typed-admin"),
        ("admin_email", "typed\"@example.com"),
        ("admin_password", "hidden-password"),
        ("admin_password_confirm", "hidden-mismatch"),
    ];
    let (status, html) = wizard.post(&fields).await;
    assert_eq!(status, 400, "{html}");
    for (field, value) in fields {
        if value.starts_with("hidden-") {
            assert!(!html.contains(value), "{field} was rendered back: {html}");
        } else if value.starts_with("typed-") || value.starts_with("https://typed") || value.starts_with('/') {
            assert!(html.contains(&format!(r#"value="{value}""#)), "{field} lost: {html}");
        }
    }
    assert!(html.contains(r#"value="typed&quot;@example.com""#), "{html}");
    assert!(html.contains(r#"<option value="r2" selected>"#), "{html}");
    assert!(html.contains(r#"name="s3_path_style" value="1" checked"#), "{html}");
}

/// The file of a prefilled wizard is the operator's, comments and unknown keys
/// included: the page must not claim to have saved what it only applied.
#[tokio::test]
async fn an_edit_to_a_prefilled_config_is_reported_as_not_saved() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("gitquarry.toml");
    let written = "# by hand\n[buckets.main]\nfuture_key = 1\n";
    std::fs::write(&config, written).unwrap();
    let (stored, edited) = (dir.path().join("stored"), dir.path().join("edited"));
    std::fs::create_dir(&edited).unwrap();
    let wizard = start(&config, Some(local_prefill(&stored))).await;
    let html = wizard.get().await;
    assert!(html.contains("never writes to <code>gitquarry.toml</code>"), "{html}");

    let edited = edited.to_string_lossy();
    let mut fields = with_admin(&[("driver", "local"), ("local_bucket", &edited)]);
    for (name, value) in &mut fields {
        if *name == "passphrase" {
            *value = "typed passphrase";
        }
    }
    let (status, html) = wizard.post(&fields).await;
    assert_eq!(status, 200, "{html}");
    assert!(!html.contains("Configuration saved"), "{html}");
    assert!(html.contains("until it restarts"), "{html}");
    for key in ["bucket", "passphrase"] {
        assert!(html.contains(&format!("<code>{key}</code>")), "{key}: {html}");
    }
    for same in ["name", "driver", "engine"] {
        assert!(!html.contains(&format!("<code>{same}</code>")), "{same}: {html}");
    }
    assert!(!html.contains("typed passphrase"), "{html}");

    wizard.handle.await.unwrap().unwrap();
    assert_eq!(std::fs::read_to_string(&config).unwrap(), written);
}

#[tokio::test]
async fn a_prefilled_config_left_as_it_was_gets_no_warning() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = dir.path().join("bucket");
    std::fs::create_dir(&bucket).unwrap();
    let wizard = start(&dir.path().join("gitquarry.toml"), Some(local_prefill(&bucket))).await;
    let bucket = bucket.to_string_lossy();
    let mut fields = with_admin(&[("driver", "local"), ("local_bucket", &bucket)]);
    fields.retain(|(k, _)| *k != "passphrase");
    let (status, html) = wizard.post(&fields).await;
    assert_eq!(status, 200, "{html}");
    assert!(!html.contains("Configuration saved"), "{html}");
    assert!(!html.contains("until it restarts"), "{html}");
}

/// Until the next start the server would run with other limits, and its cache in
/// memory, than the file says.
#[tokio::test]
async fn a_prefilled_submit_keeps_the_configured_resilience() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = dir.path().join("bucket");
    std::fs::create_dir(&bucket).unwrap();
    let cache = dir.path().join("cache");
    let mut prefill = local_prefill(&bucket);
    let resilience = &mut prefill.bucket_cfg.resilience;
    resilience.max_concurrent_get = 3;
    resilience.max_retries = 9;
    resilience.local_dir = dir.path().join("spool-here");
    resilience.cache.backing = s3db::CacheBacking::disk(cache.clone());
    let wizard = start(&dir.path().join("gitquarry.toml"), Some(prefill)).await;

    let bucket = bucket.to_string_lossy();
    let (status, html) = wizard
        .post(&with_admin(&[("driver", "local"), ("local_bucket", &bucket)]))
        .await;
    assert_eq!(status, 200, "{html}");
    let outcome = wizard.handle.await.unwrap().unwrap();
    let kept = &outcome.bucket_cfg.resilience;
    assert_eq!((kept.max_concurrent_get, kept.max_retries), (3, 9));
    assert_eq!(kept.local_dir, dir.path().join("spool-here"));
    // The backend handed over is the server's own, so it caches where it was told.
    let caches = std::fs::read_dir(&cache).map_or(0, Iterator::count);
    assert_ne!(caches, 0);
}

/// The default spool directory is named after the entry, so it has to follow
/// the name typed, as it will once the file has it.
#[tokio::test]
async fn a_renamed_entry_gets_the_default_spool_directory_of_its_new_name() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("gitquarry.toml");
    let bucket = dir.path().join("bucket");
    std::fs::create_dir(&bucket).unwrap();
    let default_dir = |name| {
        let unset = s3db::ResilienceConfig::default().local_dir;
        gitquarry_core::config::resolve_local_dir(name, &unset, &config)
    };
    let mut prefill = local_prefill(&bucket);
    prefill.bucket_cfg.resilience.local_dir = default_dir("main");
    let wizard = start(&config, Some(prefill)).await;

    let bucket = bucket.to_string_lossy();
    let mut fields = with_admin(&[("driver", "local"), ("local_bucket", &bucket)]);
    fields[0] = ("name", "renamed");
    let (status, html) = wizard.post(&fields).await;
    assert_eq!(status, 200, "{html}");
    let outcome = wizard.handle.await.unwrap().unwrap();
    assert_eq!(outcome.bucket_cfg.resilience.local_dir, default_dir("renamed"));
}

/// A federation token, and its secret, that an earlier `admin` left in the bucket.
async fn left_token(bucket_cfg: &BucketConfig, local_dir: &Path) -> (AccessToken, String) {
    let mut live = bucket_cfg.clone();
    live.resilience.local_dir = local_dir.to_path_buf();
    let backend = gitquarry_core::storage::build_backend(&live).unwrap().backend;
    let cipher = gitquarry_core::crypto::bootstrap::get_or_create_cipher(backend.as_ref(), "hunter2")
        .await
        .unwrap();
    let repos = std::collections::BTreeSet::from([gitquarry_wire::Uid::new()]);
    let owner = gitquarry_test_support::token_owner("admin");
    let created =
        gitquarry_federation::domain::token::create(backend.as_ref(), &cipher, &owner, "ci", repos, true, None);
    created.await.unwrap().unwrap()
}

/// Every account of the bucket was deleted by a version that left their tokens,
/// so the wizard's admin takes a name one of them is still under.
#[tokio::test]
async fn the_admin_inherits_no_federation_token() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = dir.path().join("bucket");
    std::fs::create_dir(&bucket).unwrap();
    let bucket_str = bucket.to_string_lossy().to_string();
    let bucket_cfg = BucketConfig {
        backend: BackendConfig::Local(LocalParams::new(bucket_str.clone(), LocalEngine::Redb)),
        passphrase: "hunter2".to_string().into(),
        resilience: Default::default(),
    };
    let (token, secret) = left_token(&bucket_cfg, &dir.path().join("local")).await;
    let prefill = Prefill {
        name: "main".to_string(),
        bucket_cfg,
    };
    let wizard = start(&dir.path().join("gitquarry.toml"), Some(prefill)).await;

    let fields = with_admin(&[("driver", "local"), ("local_bucket", &bucket_str)]);
    let (status, html) = wizard.post(&fields).await;

    assert_eq!(status, 200, "{html}");
    let outcome = wizard.handle.await.unwrap().unwrap();
    let (backend, cipher) = (&outcome.backend, &outcome.cipher);
    assert_eq!(access::list_usernames(backend.as_ref()).await.unwrap(), ["admin"]);
    let resolved = gitquarry_federation::access::resolve_by_token(backend.as_ref(), cipher, &secret).await;
    assert!(resolved.unwrap().is_none());
    let entries = gitquarry_core::storage::audit::list_recent(backend, cipher)
        .await
        .unwrap();
    let is_revocation = |e: &&gitquarry_core::storage::audit::AuditEntry| {
        e.action == "federation_token.revoke" && e.target == token.uid.as_str()
    };
    assert_eq!(entries.iter().filter(is_revocation).count(), 1, "{entries:?}");
}

/// The token no longer exists, so a retry would find nothing left to audit.
#[tokio::test]
async fn a_submit_whose_browser_left_is_finished_and_audits_what_it_revoked() {
    let dir = tempfile::tempdir().unwrap();
    let endpoint = FakeS3::start().await;
    let params = endpoint.params();
    let url = params.endpoint_url.clone().unwrap();
    let bucket_cfg = BucketConfig {
        backend: BackendConfig::S3(params),
        passphrase: "hunter2".to_string().into(),
        resilience: Default::default(),
    };
    let (token, _secret) = left_token(&bucket_cfg, &dir.path().join("local")).await;
    let mut prefill = Prefill {
        name: "main".to_string(),
        bucket_cfg,
    };
    prefill.bucket_cfg.resilience.local_dir = dir.path().join("spool");
    let wizard = start(&dir.path().join("gitquarry.toml"), Some(prefill)).await;
    let fields = with_admin(&[
        ("driver", "s3"),
        ("s3_bucket", "bucket"),
        ("s3_region", "us-east-1"),
        ("s3_endpoint_url", &url),
        ("s3_access_key_id", "id"),
        ("s3_path_style", "1"),
    ]);
    // The revocation: without conditional deletes, s3db writes a marker over the token.
    let held = endpoint.hold_next(Method::PUT, format!(".conf/tokens/{}", token.uid));

    wizard.leave_at(&held, &fields).await;
    held.let_go();

    let outcome = tokio::time::timeout(Duration::from_secs(60), wizard.handle)
        .await
        .expect("the submit was cut when its browser left");
    let outcome = outcome.unwrap().unwrap();
    let (backend, cipher) = (&outcome.backend, &outcome.cipher);
    assert_eq!(access::list_usernames(backend.as_ref()).await.unwrap(), ["admin"]);
    let entries = gitquarry_core::storage::audit::list_recent(backend, cipher)
        .await
        .unwrap();
    let is_revocation = |e: &&gitquarry_core::storage::audit::AuditEntry| {
        e.action == "federation_token.revoke" && e.target == token.uid.as_str()
    };
    assert_eq!(entries.iter().filter(is_revocation).count(), 1, "{entries:?}");
}

/// The next submit finds no token to revoke, so this is the only trace of it (#1339).
#[tokio::test]
async fn a_token_whose_delete_the_bucket_never_confirms_is_audited_as_unconfirmed() {
    let dir = tempfile::tempdir().unwrap();
    let endpoint = FakeS3::start().await;
    let url = endpoint.params().endpoint_url.unwrap();
    let mut prefill = fake_s3_prefill(&endpoint);
    // A retry would find the token gone, and take that for the answer.
    prefill.bucket_cfg.resilience.max_retries = 0;
    prefill.bucket_cfg.resilience.local_dir = dir.path().join("spool");
    let (token, _secret) = left_token(&prefill.bucket_cfg, &dir.path().join("local")).await;
    let wizard = start(&dir.path().join("gitquarry.toml"), Some(prefill)).await;
    let fields = fake_s3_fields(&url);

    // On an endpoint without conditional deletes, a delete is a `PUT` of a marker.
    endpoint.lose_put_reply_at(AccessToken::COLLECTION.key(token.uid.as_str()).unwrap());
    let (status, html) = wizard.post(&fields).await;
    assert_eq!(status, 400, "{html}");
    assert!(html.contains("admin not created"), "{html}");
    let (status, html) = wizard.post(&fields).await;
    assert_eq!(status, 200, "{html}");

    let outcome = wizard.handle.await.unwrap().unwrap();
    let entries = gitquarry_core::storage::audit::list_recent(&outcome.backend, &outcome.cipher)
        .await
        .unwrap();
    let trail: Vec<_> = entries
        .iter()
        .filter(|e| e.action.starts_with("federation_token."))
        .map(|e| (e.action.as_str(), e.target.as_str(), e.detail.as_deref()))
        .collect();
    let detail = "action=revoke, owner=admin, no answer from the bucket";
    assert_eq!(
        trail,
        [("federation_token.unconfirmed", token.uid.as_str(), Some(detail))]
    );
}
