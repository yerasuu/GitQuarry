//! First-run web wizard: entered when `gitquarry.toml` doesn't exist yet
//! anywhere in the usual resolution order, or when it does but the bucket it
//! points at has never had an admin user created (a fresh bucket behind an
//! already-written config — infra-as-code, a config copied ahead of the
//! first real deploy, ...) — see `crate::serve::run` for both checks. One
//! form, served on the same `--web-bind` the real web UI will use once
//! configured: a storage driver (s3/r2/local) + its credentials +
//! encryption passphrase, plus an initial admin user for the web UI. On the
//! second path every field above the admin user is pre-filled from the
//! config already on disk (still editable — this is the one screen, not a
//! stripped-down variant), so the operator only has to actually type the
//! admin username/password. On submit everything is verified for real
//! against the storage backend (`gitquarry_core::crypto::bootstrap::get_or_create_cipher`,
//! which also bootstraps a brand-new bucket's encryption) before anything is
//! written — a bad credential or passphrase re-shows the form with an error
//! instead of leaving a broken config on disk. Once it succeeds, the admin
//! user is seeded into the bucket, `gitquarry.toml` is written if it didn't
//! already exist (one that did is the operator's, never touched: the page says
//! which edits aren't in it), and this temporary server hands off to normal startup in
//! the same process: no restart, no separate `gitquarry init` step.
//!
//! The wizard answers before any account exists, and a submit picks the
//! storage, writes the config and creates the first admin — so both the GET
//! and the POST demand the one-time token of the setup link `run` hands out, the
//! same way `gitquarry_webui::webui::bootstrap` guards the admin pages once a
//! config exists. Whoever can read the server's files is the operator; whoever
//! merely reaches the port first is not. The token also rides in the form
//! body, which a cross-site page can't know, so it doubles as CSRF defence.

use anyhow::{Context, Result, anyhow, bail, ensure};
use axum::Router;
use axum::extract::{Form, Query, State};
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::get;
use gitquarry_auth_crypto::password as pw;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::token_revocations;
use gitquarry_core::auth::entities::{User, UserIndexes};
use gitquarry_core::auth::federation_token;
use gitquarry_core::config::{self, BackendConfig, BucketConfig, LocalEngine, LocalParams, R2Params, S3Params};
use gitquarry_core::crypto::Cipher;
use gitquarry_core::shutdown::{Grace, Shutdown};
use gitquarry_core::storage::{self, Backend, Cas, audit, settings};
use gitquarry_domain::commands::operator;
use gitquarry_webui::webui::startup_link::{LinkFile, LinkOutput, PRINT_VAR};
use gitquarry_webui::webui::{esc, layout, non_empty};
use gitquarry_wire::shutdown::Signals;
use gitquarry_wire::without_contents;
use s3db::{ResilienceConfig, SpooledBackend};
use serde::Deserialize;
use std::collections::BTreeSet;
use std::future::IntoFuture;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use subtle::ConstantTimeEq;
use tokio::sync::oneshot;
use tracing::{info, warn};

/// What `run` hands back to [`crate::serve::run`] once the wizard succeeds —
/// exactly what it would otherwise have loaded from an existing
/// `gitquarry.toml`, so the caller can fall straight into the same startup
/// path regardless of which branch produced these.
pub struct WizardOutcome {
    pub bucket: String,
    pub bucket_cfg: BucketConfig,
    pub backend: Arc<dyn Backend>,
    pub spool: Option<Arc<SpooledBackend>>,
    pub cipher: Cipher,
}

/// What already exists and should pre-fill the form instead of starting
/// blank — a `gitquarry.toml` whose bucket connects fine but has no admin
/// user yet (see `crate::serve::run`'s "fresh bucket, existing config"
/// check). `name` is only ever pre-filled, never locked: nothing stops
/// resubmitting a different one, same freedom the blank-form path already has.
pub struct Prefill {
    pub name: String,
    pub bucket_cfg: BucketConfig,
}

struct WizardState {
    config_path: PathBuf,
    token: String,
    prefill: Option<Prefill>,
    // `Option` + taken on the one successful submit: a `oneshot::Sender`
    // only sends once, and this wizard only ever completes once ([`run`]
    // closes it right after).
    result_tx: Mutex<Option<oneshot::Sender<WizardOutcome>>>,
    /// Counts the submits under way, also those whose browser left.
    submits: Shutdown,
}

type State_ = axum::extract::State<Arc<WizardState>>;

/// The wizard's own path, under the `/_` prefix every non-repo route uses,
/// so the page it serves reads as setup and not as some repository.
const SETUP_PATH: &str = "/_setup";

/// How long the requests still open when a submit succeeds have to finish,
/// that submit's own answer among them, before the server starts without them.
/// Whoever reaches the port can leave one half sent, token or not.
const HANDOFF_LIMIT: Duration = Duration::from_secs(5);

/// Serves the wizard until one submit succeeds, or until a signal: `None`
/// then, and the caller ends the process. A submit under way at that moment has
/// `grace` to finish, since one that is cut can leave the bucket with an admin
/// and no config written.
///
/// `token` gates every request (see the module doc) and is handed out in the
/// setup link, so it must be unguessable — `gitquarry_auth_crypto::random_token`,
/// minted per process — and never empty. The link goes to `link_output`; its
/// file is gone by the time this returns.
///
/// # Errors
///
/// The wizard couldn't listen, serve or write its link, or a second signal
/// asked to exit without waiting for a submit.
pub async fn run(
    config_path: &Path,
    web_bind: &str,
    prefill: Option<Prefill>,
    token: String,
    link_output: LinkOutput,
    signals: &mut Signals,
    grace: Grace,
) -> Result<Option<WizardOutcome>> {
    ensure!(!token.is_empty(), "setup token can't be empty");
    let is_prefilled = prefill.is_some();
    let (result_tx, result_rx) = oneshot::channel();
    let state = Arc::new(WizardState {
        config_path: config_path.to_path_buf(),
        token,
        prefill,
        result_tx: Mutex::new(Some(result_tx)),
        submits: Shutdown::default(),
    });

    let app = Router::new()
        .route("/", get(|| async { Redirect::to(SETUP_PATH) }))
        .route(SETUP_PATH, get(handler_get).post(handler_post))
        .merge(gitquarry_webui::webui::asset_routes())
        .with_state(Arc::clone(&state));

    let listener = tokio::net::TcpListener::bind(web_bind)
        .await
        .with_context(|| format!("couldn't listen on {web_bind} for the setup wizard"))?;
    let reason = if is_prefilled {
        format!("{} connects but has no admin user yet", config_path.display())
    } else {
        format!("couldn't find {}", config_path.display())
    };
    let purpose = if is_prefilled {
        "create one"
    } else {
        "configure the bucket and the admin user"
    };
    let link = format!("http://{web_bind}{SETUP_PATH}?token={}", state.token);
    let link_file = match link_output {
        LinkOutput::File(path) => {
            let file = LinkFile::create(&path, &link).with_context(|| {
                format!("couldn't store the setup link (with {PRINT_VAR}=1 it goes to this log instead)")
            })?;
            info!(
                "{reason} — open the link in {} to {purpose}; it dies with the process",
                file.path().display()
            );
            Some(file)
        }
        LinkOutput::Log => {
            info!("{reason} — open {link} to {purpose}; it dies with the process");
            None
        }
    };

    let (stop_tx, stop_rx) = oneshot::channel::<()>();
    let server = axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = stop_rx.await;
        })
        .into_future();
    tokio::pin!(server);
    let outcome = tokio::select! {
        served = &mut server => {
            served.context("setup wizard failed")?;
            bail!("setup wizard closed without finishing configuration")
        }
        outcome = result_rx => outcome.context("setup wizard closed without finishing configuration")?,
        () = signals.recv() => {
            info!(
                grace_secs = grace.duration().as_secs(),
                "shutdown signal received: closing the setup wizard"
            );
            // It only fails when the wizard is closing already.
            let _ = stop_tx.send(());
            tokio::select! {
                served = tokio::time::timeout(grace.duration(), closed(&mut server, &state.submits)) => match served {
                    Ok(served) => served.context("setup wizard failed while closing")?,
                    Err(tokio::time::error::Elapsed { .. }) => warn!("grace expired: cutting a setup request still running"),
                },
                () = signals.recv() => bail!("second shutdown signal received, exited without waiting"),
            }
            return Ok(None);
        }
    };

    drop(link_file);
    let _ = stop_tx.send(());
    tokio::select! {
        served = tokio::time::timeout(HANDOFF_LIMIT, closed(&mut server, &state.submits)) => match served {
            Ok(served) => served.context("setup wizard failed while closing")?,
            Err(tokio::time::error::Elapsed { .. }) => {
                warn!("a request to the setup wizard is still open: starting the server without waiting for it");
            }
        },
        () = signals.recv() => return Ok(None),
    }
    Ok(Some(outcome))
}

/// Resolves once `server`, already told to stop, has closed every connection
/// and no submit is left, which one whose browser left outlives its own.
async fn closed(server: impl Future<Output = std::io::Result<()>>, submits: &Shutdown) -> std::io::Result<()> {
    let served = server.await;
    submits.begin_drain();
    submits.wait_idle().await;
    served
}

#[derive(Deserialize)]
struct TokenQuery {
    #[serde(default)]
    token: String,
}

impl WizardState {
    fn token_matches(&self, submitted: &str) -> bool {
        bool::from(submitted.as_bytes().ct_eq(self.token.as_bytes()))
    }

    /// `None` in it once a submit has succeeded.
    fn result_tx(&self) -> MutexGuard<'_, Option<oneshot::Sender<WizardOutcome>>> {
        self.result_tx.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Same answer for a missing and a wrong token, so the page says nothing
/// about which one it got.
fn token_refused() -> Response {
    (
        StatusCode::FORBIDDEN,
        Html(layout(
            "setup",
            "",
            "<p>Open the setup link: the server's log names the file that holds it. It carries the one-time \
             token this page needs, which changes every time the server starts.</p>",
            "",
            "",
            "",
            gitquarry_i18n::Locale::DEFAULT,
        )),
    )
        .into_response()
}

async fn handler_get(State(state): State_, Query(query): Query<TokenQuery>) -> Response {
    if !state.token_matches(&query.token) {
        return token_refused();
    }
    let values = state
        .prefill
        .as_ref()
        .map_or_else(FieldValues::blank, FieldValues::from);
    Html(render_form(None, state.prefill.is_some(), &values, &state.token)).into_response()
}

/// Every field is driver-prefixed and read only by that one driver's arm of
/// [`build_backend_config`] — no field is shared across two driver sections
/// (there used to be one `bucket`/`access_key_id`/`secret_access_key` each,
/// reused by whichever driver was picked; confusing to fill out since
/// nothing on the page said which of the sections a given value
/// actually belonged to once submitted).
#[derive(Deserialize)]
struct WizardForm {
    /// The setup token, carried as a hidden field — see the module doc.
    #[serde(default)]
    token: String,
    /// `[buckets.<name>]` section key / `--bucket` value — a separate,
    /// purely local concept from any driver's own physical storage-target
    /// identifier (see `S3Params::bucket`'s doc comment).
    name: String,
    driver: String,
    #[serde(default)]
    s3_bucket: String,
    #[serde(default)]
    s3_region: String,
    #[serde(default)]
    s3_endpoint_url: String,
    #[serde(default)]
    s3_access_key_id: String,
    #[serde(default)]
    s3_secret_access_key: String,
    #[serde(default)]
    s3_path_style: String,
    #[serde(default)]
    r2_bucket: String,
    #[serde(default)]
    r2_account_id: String,
    #[serde(default)]
    r2_access_key_id: String,
    #[serde(default)]
    r2_secret_access_key: String,
    #[serde(default)]
    local_bucket: String,
    /// Blank on a pre-filled run keeps the stored passphrase — see
    /// `try_setup`.
    #[serde(default)]
    passphrase: String,
    admin_username: String,
    /// Optional, but the only chance to set one: `User::email` can be
    /// changed afterward only by an admin through `/_users`
    /// (`auth::domain::user::set_email`), and this account *is* the first
    /// admin. Left blank, every merge commit it stamps carries the
    /// synthetic `<username>@users.noreply.gitquarry` address instead
    /// (`domain::merge_request::merger_identity`).
    #[serde(default)]
    admin_email: String,
    admin_password: String,
    admin_password_confirm: String,
}

async fn handler_post(State(state): State_, Form(form): Form<WizardForm>) -> Response {
    if !state.token_matches(&form.token) {
        return token_refused();
    }
    // A request that outlives the wizard is still answered, by then next to the
    // server that this configured.
    if state.result_tx().is_none() {
        return (
            StatusCode::CONFLICT,
            Html(layout(
                "setup",
                "",
                "<p>The setup is already done.</p>",
                "",
                "",
                "",
                gitquarry_i18n::Locale::DEFAULT,
            )),
        )
            .into_response();
    }
    // hyper drops this handler when the browser leaves, which would cut a submit
    // between revoking a token and auditing it, or between the admin and the config.
    let submits = state.submits.clone();
    match submits.run_to_end(async move { submit(&state, &form).await }).await {
        Ok(response) => response,
        Err(e) => {
            tracing::error!(error = %e, "setup wizard: a submit was cut short");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

async fn submit(state: &WizardState, form: &WizardForm) -> Response {
    match try_setup(state, form).await {
        Ok(Finished {
            outcome,
            unsaved,
            admin,
        }) => {
            if admin == AdminSeed::BucketHasUsers {
                warn!("the admin user typed in the setup page wasn't created: the bucket already has users");
            }
            if !unsaved.is_empty() {
                warn!(
                    path = %state.config_path.display(),
                    keys = unsaved.join(", "),
                    "the setup page's edits aren't in the config file: they are lost at the next restart unless added there"
                );
            }
            // Hand off the result, which closes the wizard, only once startup can
            // actually proceed — everything that can fail already happened
            // inside `try_setup` above, so there's nothing left here that
            // could strand the browser on a "done" page while the process
            // exits without ever using what it was just given.
            let result_tx = state.result_tx().take();
            if let Some(result_tx) = result_tx {
                let _ = result_tx.send(outcome);
            }
            Html(layout(
                "done",
                "",
                &done_message(state.prefill.is_some(), &unsaved, admin),
                "",
                "",
                "",
                gitquarry_i18n::Locale::DEFAULT,
            ))
            .into_response()
        }
        Err(e) => {
            warn!("setup wizard: {}", without_contents(&e));
            (
                StatusCode::BAD_REQUEST,
                Html(render_form(
                    Some(&without_contents(&e)),
                    state.prefill.is_some(),
                    &FieldValues::from(form),
                    &state.token,
                )),
            )
                .into_response()
        }
    }
}

fn done_message(prefilled: bool, unsaved: &[String], admin: AdminSeed) -> String {
    let saved = saved_message(prefilled, unsaved);
    match admin {
        AdminSeed::Created => saved,
        AdminSeed::BucketHasUsers => format!(
            "<p class=\"flash flash-err\">The admin user typed here wasn't created: the bucket already has users, and \
             none of them was changed. Log in with one of those accounts, or create another admin with \
             <code>gitquarry admin create</code>.</p>{saved}"
        ),
    }
}

fn saved_message(prefilled: bool, unsaved: &[String]) -> String {
    if !prefilled {
        return "<p>Configuration saved. Starting the server...</p>".to_string();
    }
    if unsaved.is_empty() {
        return "<p>Setup done. Starting the server...</p>".to_string();
    }
    let keys: Vec<_> = unsaved.iter().map(|key| format!("<code>{}</code>", esc(key))).collect();
    format!(
        "<p class=\"flash flash-err\">What you changed here isn't in <code>gitquarry.toml</code>: the server uses it \
         only until it restarts. To keep it, edit these in the file's <code>[buckets]</code> entry: {}.</p>\
         <p>Setup done. Starting the server...</p>",
        keys.join(", ")
    )
}

/// The keys of the stored entry that `name` and `submitted` give another value,
/// add or leave out, `name` being the entry's own. Never their values: some are
/// secrets.
fn unsaved_keys(stored: &Prefill, name: &str, submitted: &BucketConfig) -> Result<Vec<String>> {
    let table = |cfg: &BucketConfig| toml::Table::try_from(&cfg.backend).context("comparing with the stored config");
    let (old, new) = (table(&stored.bucket_cfg)?, table(submitted)?);
    let keys: BTreeSet<&String> = old.keys().chain(new.keys()).collect();
    let mut unsaved = Vec::new();
    if name != stored.name {
        unsaved.push("name".to_string());
    }
    unsaved.extend(keys.into_iter().filter(|key| old.get(*key) != new.get(*key)).cloned());
    if submitted.passphrase.expose() != stored.bucket_cfg.passphrase.expose() {
        unsaved.push("passphrase".to_string());
    }
    Ok(unsaved)
}

/// The stored settings, which the form doesn't show. The default `local_dir` is
/// put back unresolved, since it depends on the entry's name, which may be
/// another now.
fn resilience(state: &WizardState) -> ResilienceConfig {
    let default = ResilienceConfig::default();
    let Some(stored) = &state.prefill else {
        return default;
    };
    let mut resilience = stored.bucket_cfg.resilience.clone();
    if resilience.local_dir == config::resolve_local_dir(&stored.name, &default.local_dir, &state.config_path) {
        resilience.local_dir = default.local_dir;
    }
    resilience
}

/// A submit that succeeded, and what its page has to tell.
struct Finished {
    outcome: WizardOutcome,
    /// The [`unsaved_keys`] of a prefilled run.
    unsaved: Vec<String>,
    admin: AdminSeed,
}

async fn try_setup(state: &WizardState, form: &WizardForm) -> Result<Finished> {
    let name = form.name.trim().to_string();
    ensure!(!name.is_empty(), "entry name can't be empty");

    let admin_username = form.admin_username.trim().to_string();
    access::validate_username(&admin_username)?;
    let admin_email = match form.admin_email.trim() {
        "" => None,
        raw => Some(gitquarry_core::validate::validate_secondary_email(raw)?),
    };
    ensure!(!form.admin_password.is_empty(), "admin password can't be empty");
    ensure!(
        form.admin_password == form.admin_password_confirm,
        "admin password and confirmation don't match"
    );
    let backend_cfg = build_backend_config(form, state.prefill.as_ref().map(|p| &p.bucket_cfg.backend))?;
    // Blank keeps the stored passphrase, under the same "same destination"
    // rule as a blank secret (see `same_destination`).
    let passphrase = match &state.prefill {
        Some(p) if form.passphrase.trim().is_empty() && same_destination(&backend_cfg, &p.bucket_cfg.backend) => {
            p.bucket_cfg.passphrase.expose().to_owned()
        }
        _ => form.passphrase.clone(),
    };
    // Same rule `config::Config::load_from` enforces for an existing file —
    // checked here too so a typo shows up as a form error instead of a
    // config file that's already unusable the moment it's written.
    ensure!(!passphrase.trim().is_empty(), "passphrase can't be empty");
    let bucket_cfg = BucketConfig {
        backend: backend_cfg,
        passphrase: passphrase.into(),
        resilience: resilience(state),
    };
    let unsaved = match &state.prefill {
        Some(stored) => unsaved_keys(stored, &name, &bucket_cfg)?,
        None => Vec::new(),
    };

    // Written to `gitquarry.toml` as-is, keeping its portable default; the
    // live backend gets the resolved directory `Config::load_from` would give
    // it on the next start.
    let mut live_cfg = bucket_cfg.clone();
    live_cfg.resilience.local_dir =
        config::resolve_local_dir(&name, &live_cfg.resilience.local_dir, &state.config_path);
    // The server goes on with this one.
    let built = storage::build_server_backend(&live_cfg)?;
    let backend = built.backend;
    // The real round trip: wrong creds/endpoint/bucket, or a passphrase
    // that doesn't match a bucket already used before, all fail clearly
    // right here instead of writing a config that can't actually connect.
    let cipher =
        gitquarry_core::crypto::bootstrap::get_or_create_cipher(backend.as_ref(), bucket_cfg.passphrase.expose())
            .await?;

    let admin = seed_admin_user(
        backend.as_ref(),
        &cipher,
        &admin_username,
        admin_email.as_deref(),
        &form.admin_password,
    )
    .await?;
    // Only for the blank-form path: a pre-filled run's `gitquarry.toml`
    // already exists (that's what got it here — see `crate::serve::run`),
    // and `write_new` refuses to touch a path that's already there anyway.
    if state.prefill.is_none() {
        config::Config::write_new(&state.config_path, &name, &bucket_cfg)?;
    }

    let outcome = WizardOutcome {
        bucket: name,
        bucket_cfg: live_cfg,
        backend,
        spool: built.spool,
        cipher,
    };
    Ok(Finished {
        outcome,
        unsaved,
        admin,
    })
}

/// Builds the right [`BackendConfig`] variant for `form.driver`, validating
/// only the fields that driver actually needs. The form always submits
/// every driver's fields together — no JavaScript in this app to show/hide
/// sections per the selected driver (see `gitquarry_webui::webui`'s module doc) — so an
/// empty field belonging to a driver that isn't selected is expected, not
/// an error.
///
/// `existing` is the prefilled run's already-on-disk backend config, if
/// any (see [`Prefill`]) — only consulted by the `"local"` arm, to decide
/// [`LocalParams::engine`] (see there for why).
fn build_backend_config(form: &WizardForm, existing: Option<&BackendConfig>) -> Result<BackendConfig> {
    let mut cfg = backend_config_from_form(form, existing)?;
    if let Some(existing) = existing.filter(|existing| same_destination(&cfg, existing)) {
        keep_unshown(&mut cfg, existing);
    }
    match &cfg {
        BackendConfig::S3(s) => ensure!(
            !s.secret_access_key.to_string().is_empty(),
            "s3: secret access key is empty"
        ),
        BackendConfig::R2(r) => ensure!(
            !r.secret_access_key.to_string().is_empty(),
            "r2: secret access key is empty"
        ),
        _ => {}
    }
    Ok(cfg)
}

/// Whether `new` points at exactly what `stored` does, secrets and settings the
/// form doesn't show aside — the
/// condition for letting a blank secret field mean "keep the stored one".
/// The wizard answers anyone who reaches the port before an admin exists,
/// so a stored secret must never follow a changed endpoint, bucket or key
/// id to a destination it wasn't configured for.
fn same_destination(new: &BackendConfig, stored: &BackendConfig) -> bool {
    match (new, stored) {
        (BackendConfig::S3(n), BackendConfig::S3(s)) => {
            n.bucket == s.bucket
                && n.region == s.region
                && n.endpoint_url == s.endpoint_url
                && n.access_key_id == s.access_key_id
                && n.path_style == s.path_style
        }
        (BackendConfig::R2(n), BackendConfig::R2(s)) => {
            n.bucket == s.bucket && n.account_id == s.account_id && n.access_key_id == s.access_key_id
        }
        (BackendConfig::Local(n), BackendConfig::Local(s)) => n.bucket == s.bucket,
        _ => false,
    }
}

/// Fills each secret the form left blank, and what it has no field for, from
/// `stored`; only called once [`same_destination`] holds.
fn keep_unshown(cfg: &mut BackendConfig, stored: &BackendConfig) {
    match (cfg, stored) {
        (BackendConfig::S3(n), BackendConfig::S3(s)) => {
            n.allow_insecure_http = s.allow_insecure_http;
            if n.secret_access_key.to_string().is_empty() {
                n.secret_access_key = s.secret_access_key.clone();
            }
        }
        (BackendConfig::R2(n), BackendConfig::R2(s)) if n.secret_access_key.to_string().is_empty() => {
            n.secret_access_key = s.secret_access_key.clone();
        }
        _ => {}
    }
}

fn backend_config_from_form(form: &WizardForm, existing: Option<&BackendConfig>) -> Result<BackendConfig> {
    match form.driver.as_str() {
        "s3" => {
            let bucket = form.s3_bucket.trim().to_string();
            ensure!(!bucket.is_empty(), "s3: bucket name can't be empty");
            let access_key_id = form.s3_access_key_id.trim().to_string();
            let secret_access_key = form.s3_secret_access_key.trim().to_string();
            ensure!(!access_key_id.is_empty(), "s3: access key id is empty");
            // `allow_insecure_http` stays off, deliberately: an `http://`
            // endpoint would put these credentials and every object body on
            // the wire in the clear. An operator pointing at a local MinIO opts
            // in by editing the config by hand, which `keep_unshown` respects.
            let mut params = S3Params::new(bucket, access_key_id, secret_access_key.into());
            params.region = non_empty(form.s3_region.clone());
            params.endpoint_url = non_empty(form.s3_endpoint_url.clone());
            params.path_style = form.s3_path_style == "1";
            Ok(BackendConfig::S3(params))
        }
        "r2" => {
            let bucket = form.r2_bucket.trim().to_string();
            ensure!(!bucket.is_empty(), "r2: bucket name can't be empty");
            let account_id = form.r2_account_id.trim().to_string();
            ensure!(!account_id.is_empty(), "r2: account id is empty");
            let access_key_id = form.r2_access_key_id.trim().to_string();
            let secret_access_key = form.r2_secret_access_key.trim().to_string();
            ensure!(!access_key_id.is_empty(), "r2: access key id is empty");
            let params = R2Params::new(bucket, account_id, access_key_id, secret_access_key.into());
            Ok(BackendConfig::R2(params))
        }
        "local" => {
            let bucket = form.local_bucket.trim().to_string();
            ensure!(!bucket.is_empty(), "local: directory can't be empty");
            // A resubmission of an already-existing local bucket (the
            // prefill path) must keep whatever engine it's actually
            // formatted as on disk -- flipping it here would mean writing
            // a config that claims a format the directory was never
            // migrated to (see LocalParams::engine's own doc: "not
            // additive/mergeable... needs an explicit migration"). Only a
            // genuinely brand-new bucket (no prefill, nothing on disk yet)
            // gets to start on the better default.
            let engine = match existing {
                Some(BackendConfig::Local(existing)) => existing.engine,
                _ => LocalEngine::Redb,
            };
            Ok(BackendConfig::Local(LocalParams::new(bucket, engine)))
        }
        other => bail!("unknown driver: {other}"),
    }
}

/// What became of the admin typed into the form.
#[derive(Clone, Copy, PartialEq)]
enum AdminSeed {
    Created,
    /// Nothing was created or changed.
    BucketHasUsers,
}

/// Only creates the admin if the bucket has never been used with
/// gitquarry's web UI before (has no users yet) — pointing the wizard at a
/// bucket that's already set up shouldn't silently add a second admin or
/// touch existing users — manage it from `/_users` instead.
///
/// # Errors
///
/// `username` is already a repo's or a group's, whose pages would become the
/// account's, it still has the repos of a deleted account or group under it, or the federation tokens an earlier account left under it, which
/// would become the admin's, couldn't be revoked: nothing is created then, so
/// the wizard has to stay open for another try or the bucket would be left
/// without an admin. The same if another account's record got in first: whoever
/// submitted would be told of an admin whose password isn't the one they typed.
/// Also if a read or a write failed. After any of them the same name can be
/// submitted again.
async fn seed_admin_user(
    backend: &dyn Backend,
    cipher: &Cipher,
    username: &str,
    email: Option<&str>,
    password: &str,
) -> Result<AdminSeed> {
    if !access::list_usernames(backend).await?.is_empty() {
        return Ok(AdminSeed::BucketHasUsers);
    }
    let password_hash = pw::hash_password(password)?;
    let taken = || gitquarry_i18n::shared::auth::name_already_taken(gitquarry_i18n::Locale::DEFAULT, username);
    ensure!(
        settings::repo_name_claim(backend, cipher, username).await?.is_none(),
        taken()
    );
    ensure!(
        !settings::repos_left_under(backend, cipher, username).await?,
        gitquarry_i18n::shared::auth::repos_left_under_name(gitquarry_i18n::Locale::DEFAULT, username)
    );
    if !access::reserve_namespace(backend, cipher, username, "user").await? {
        // Another wizard run against the same fresh bucket may have won
        // already: "already set up, leave it" as above.
        if !access::list_usernames(backend).await?.is_empty() {
            return Ok(AdminSeed::BucketHasUsers);
        }
        // With still no user, a user's reservation is what a run that failed or
        // was cut left behind, and this one goes on with it. If its run is still
        // under way, only one of the two gets to create the record below.
        ensure!(
            access::is_reserved_for_a_user(backend, cipher, username).await?,
            taken()
        );
    }
    // One created since the check above; `AppContext::create_repo` looks for
    // the reservation the same way.
    if settings::repo_name_kept_since(backend, username).await? {
        access::release_namespace(backend, username).await;
        bail!(taken());
    }
    let mut revoked = Vec::new();
    let tokens = federation_token::revoke_stored_tokens_of(backend, cipher, username, &mut revoked).await;
    for entry in token_revocations::to_audit(username, &revoked, tokens.as_ref().err()) {
        let (actor, detail) = (operator::actor(), Some(entry.detail));
        audit::record(backend, cipher, &actor, entry.action, &entry.target, detail).await;
    }
    if let Err(e) = tokens {
        access::release_namespace(backend, username).await;
        return Err(e.context("admin not created: couldn't revoke the federation tokens left under the name"));
    }
    if let Err(e) = federation_token::forget_revoked_tokens(backend, cipher).await {
        warn!(username, error = %without_contents(&e), "archived copies of revoked federation tokens not purged");
    }
    let user = User {
        uid: gitquarry_core::storage::uid::Uid::new(),
        username: username.to_string(),
        email: email.map(str::to_string),
        pubkeys: Vec::new(),
        gpg_keys: Vec::new(),
        repos: std::collections::BTreeMap::new(),
        default_permission: None,
        password_hash: Some(password_hash),
        session_epoch: 0,
        is_admin: true,
        is_federation_moderator: false,
        starred: Default::default(),
        watched: Default::default(),
        text_size_default: String::new(),
        theme_default: String::new(),
        density_default: String::new(),
        favorites_public: false,
        totp_secret: None,
        totp_enabled: false,
        totp_recovery_codes: Default::default(),
        totp_last_step: 0,
        locale_default: String::new(),
        storage_quota_bytes: None,
        avatar_content_type: None,
        avatar_object: None,
        secondary_emails: Default::default(),
        saved_filters: Default::default(),
        created_at: Some(gitquarry_wire::time::now_stamp()),
        vouched_since: None,
    };
    let refused = match access::put_user(backend, cipher, &user, None).await {
        Ok(Cas::Ok) => None,
        // S3 also refuses a write that only overlapped another one.
        Ok(Cas::Conflict) => Some(anyhow!(
            "admin not created: another write to the bucket got in the way, submit again"
        )),
        Err(e) => Some(e.context("admin not created: couldn't write its record, submit again")),
    };
    if let Some(refused) = refused {
        // A write whose answer was lost landed all the same, and reads as an
        // error or as a conflict with itself.
        match access::get_user(backend, cipher, username).await {
            Ok((Some(stored), _)) => ensure!(
                stored.uid == user.uid,
                "'{username}' was created from elsewhere meanwhile, and the password typed here isn't its: \
                 submit again to start the server with the accounts the bucket has"
            ),
            Ok((None, _)) => {
                // The next try may be with another name.
                access::release_namespace(backend, username).await;
                return Err(refused);
            }
            Err(e) => {
                warn!(username, error = %without_contents(&e), "couldn't tell whether the admin's record was stored");
                // If it was, the next submit finds a bucket with users and creates none.
                let detail = Some("action=add_user, no answer from the bucket".to_string());
                audit::record(
                    backend,
                    cipher,
                    &operator::actor(),
                    "user.unconfirmed",
                    username,
                    detail,
                )
                .await;
                return Err(refused);
            }
        }
    }
    // As `gitquarry admin create` leaves it: `auth::domain::vouch` tells from it
    // since when the name has been this account's.
    let detail = Some("is_admin=true".to_string());
    audit::record(backend, cipher, &operator::actor(), "user.add_user", username, detail).await;
    let _ = user.claim_uid(backend, cipher).await;
    // Without this the address is stored on the record but resolves to
    // nobody — OIDC login looks it up through the index, not the field,
    // and another account could later claim the same one.
    let _ = user.claim_email(backend, cipher).await;
    // Otherwise `password_login_available` would find no counter object
    // and wrongly conclude no one can log in with a password, right
    // after creating an admin who can.
    access::bump_password_login_count(backend, cipher, 1).await;
    Ok(AdminSeed::Created)
}

/// Every field the form shows a value in, which is all of them but the
/// passwords: those are never written back into a page. The admin user is only
/// there on a refused submit, never from a config: seeding one is the reason
/// the wizard runs.
struct FieldValues {
    name: String,
    driver: &'static str,
    s3_bucket: String,
    s3_region: String,
    s3_endpoint_url: String,
    s3_access_key_id: String,
    s3_path_style: bool,
    r2_bucket: String,
    r2_account_id: String,
    r2_access_key_id: String,
    local_bucket: String,
    admin_username: String,
    admin_email: String,
}

impl FieldValues {
    fn blank() -> Self {
        FieldValues {
            name: String::new(),
            driver: "s3",
            s3_bucket: String::new(),
            s3_region: String::new(),
            s3_endpoint_url: String::new(),
            s3_access_key_id: String::new(),
            s3_path_style: false,
            r2_bucket: String::new(),
            r2_account_id: String::new(),
            r2_access_key_id: String::new(),
            local_bucket: String::new(),
            admin_username: String::new(),
            admin_email: String::new(),
        }
    }
}

impl From<&Prefill> for FieldValues {
    fn from(prefill: &Prefill) -> Self {
        let mut v = FieldValues::blank();
        v.name = prefill.name.clone();
        match &prefill.bucket_cfg.backend {
            BackendConfig::S3(s) => {
                v.driver = "s3";
                v.s3_bucket = s.bucket.clone();
                v.s3_region = s.region.clone().unwrap_or_default();
                v.s3_endpoint_url = s.endpoint_url.clone().unwrap_or_default();
                v.s3_access_key_id = s.access_key_id.clone();
                v.s3_path_style = s.path_style;
            }
            BackendConfig::R2(r) => {
                v.driver = "r2";
                v.r2_bucket = r.bucket.clone();
                v.r2_account_id = r.account_id.clone();
                v.r2_access_key_id = r.access_key_id.clone();
            }
            BackendConfig::Local(l) => {
                v.driver = "local";
                v.local_bucket = l.bucket.clone();
            }
            _ => {}
        }
        v
    }
}

impl From<&WizardForm> for FieldValues {
    fn from(form: &WizardForm) -> Self {
        FieldValues {
            name: form.name.clone(),
            driver: match form.driver.as_str() {
                "r2" => "r2",
                "local" => "local",
                _ => "s3",
            },
            s3_bucket: form.s3_bucket.clone(),
            s3_region: form.s3_region.clone(),
            s3_endpoint_url: form.s3_endpoint_url.clone(),
            s3_access_key_id: form.s3_access_key_id.clone(),
            s3_path_style: form.s3_path_style == "1",
            r2_bucket: form.r2_bucket.clone(),
            r2_account_id: form.r2_account_id.clone(),
            r2_access_key_id: form.r2_access_key_id.clone(),
            local_bucket: form.local_bucket.clone(),
            admin_username: form.admin_username.clone(),
            admin_email: form.admin_email.clone(),
        }
    }
}

fn render_form(error: Option<&str>, prefilled: bool, v: &FieldValues, token: &str) -> String {
    let flash = error
        .map(|e| format!("<p class=\"flash flash-err\">{}</p>", esc(e)))
        .unwrap_or_default();
    let intro = if prefilled {
        r#"<p class="muted">This bucket's config already connects fine, but nobody has created an
admin user for the web UI yet — everything below is filled in from <code>gitquarry.toml</code>.
This page never writes to <code>gitquarry.toml</code>: anything you change here is used only until
the server restarts, so change it in the file too. Secrets are never shown: leave them blank to keep the stored ones.
Only the admin user at the bottom is new.</p>"#
    } else {
        r#"<p class="muted">Couldn't find a config. Fill this out once: the entry name, the
storage driver and its credentials, the passphrase that encrypts everything that gets uploaded,
and an admin user for the web UI. It gets saved to <code>gitquarry.toml</code> (local) and to the
bucket itself.</p>"#
    };
    let selected = |driver: &str| if v.driver == driver { "selected" } else { "" };
    let checked = |flag: bool| if flag { "checked" } else { "" };
    let val = esc; // same escaping an attribute value needs as a text node
    // Secrets are never rendered back: this page is served to whoever
    // reaches the port before an admin exists. Blank keeps the stored one.
    let keep_hint = if prefilled {
        r#" placeholder="(stored — leave blank to keep)""#
    } else {
        ""
    };
    let passphrase_attrs = if prefilled { keep_hint } else { " required" };
    // Only the configured driver has a stored secret to keep.
    let secret_hint = |driver: &str| if v.driver == driver { keep_hint } else { "" };
    // Left out when empty so a fresh form has no `value` on the admin fields.
    let typed = |value: &str| {
        if value.is_empty() {
            String::new()
        } else {
            format!(r#" value="{}""#, esc(value))
        }
    };
    let body = format!(
        r#"{intro}
<p class="muted">This page doesn't use JavaScript, so it shows all three drivers' fields together
instead of showing/hiding based on what you pick in "driver" — only the section for the driver you
picked is read, the other two are ignored. Each driver has its own fields below, nothing is
shared between sections.</p>
{flash}
<form method="post" action="{SETUP_PATH}">
<input type="hidden" name="token" value="{token}">
<h4>entry</h4>
<table class="commit-meta">
<tr><td>name</td><td><input name="name" size="40" required autofocus value="{name}" placeholder="how you'll refer to this (--bucket, [buckets.&lt;name&gt;])"></td></tr>
<tr><td>driver</td><td>
<select name="driver">
<option value="s3" {s3_sel}>s3 (AWS S3 or compatible: MinIO, etc.)</option>
<option value="r2" {r2_sel}>r2 (Cloudflare R2)</option>
<option value="local" {local_sel}>local (directory on this filesystem)</option>
</select>
</td></tr>
</table>

<h4>driver: s3</h4>
<table class="commit-meta">
<tr><td>bucket</td><td><input name="s3_bucket" size="40" value="{s3_bucket}"></td></tr>
<tr><td>region</td><td><input name="s3_region" size="40" value="{s3_region}" placeholder="us-east-1"></td></tr>
<tr><td>endpoint url</td><td><input name="s3_endpoint_url" size="40" value="{s3_endpoint_url}" placeholder="(empty = AWS S3; for MinIO/etc)"></td></tr>
<tr><td>access key id</td><td><input name="s3_access_key_id" size="40" value="{s3_access_key_id}"></td></tr>
<tr><td>secret access key</td><td><input type="password" name="s3_secret_access_key" size="40"{s3_hint}></td></tr>
<tr><td>path-style</td><td><label><input type="checkbox" name="s3_path_style" value="1" {s3_path_style_checked}> needed for some S3-compatible providers</label></td></tr>
</table>

<h4>driver: r2</h4>
<table class="commit-meta">
<tr><td>bucket</td><td><input name="r2_bucket" size="40" value="{r2_bucket}"></td></tr>
<tr><td>account id</td><td><input name="r2_account_id" size="40" value="{r2_account_id}"></td></tr>
<tr><td>access key id</td><td><input name="r2_access_key_id" size="40" value="{r2_access_key_id}"></td></tr>
<tr><td>secret access key</td><td><input type="password" name="r2_secret_access_key" size="40"{r2_hint}></td></tr>
</table>

<h4>driver: local</h4>
<table class="commit-meta">
<tr><td>directory</td><td><input name="local_bucket" size="40" value="{local_bucket}" placeholder="/var/lib/gitquarry/my-bucket"></td></tr>
</table>

<h4>encryption</h4>
<table class="commit-meta">
<tr><td>passphrase</td><td><input type="password" name="passphrase" size="40"{passphrase_attrs}></td></tr>
</table>
<h4>admin user (web UI)</h4>
<table class="commit-meta">
<tr><td>username</td><td><input name="admin_username" size="30" required{admin_username}></td></tr>
<tr><td>email</td><td><input type="email" name="admin_email" size="30"{admin_email} placeholder="optional, but only settable here or later via /_users"></td></tr>
<tr><td>password</td><td><input type="password" name="admin_password" size="30" required></td></tr>
<tr><td>confirm password</td><td><input type="password" name="admin_password_confirm" size="30" required></td></tr>
</table>
<p><button type="submit">create and start</button></p>
</form>"#,
        token = val(token),
        name = val(&v.name),
        s3_sel = selected("s3"),
        r2_sel = selected("r2"),
        local_sel = selected("local"),
        s3_hint = secret_hint("s3"),
        r2_hint = secret_hint("r2"),
        s3_bucket = val(&v.s3_bucket),
        s3_region = val(&v.s3_region),
        s3_endpoint_url = val(&v.s3_endpoint_url),
        s3_access_key_id = val(&v.s3_access_key_id),
        s3_path_style_checked = checked(v.s3_path_style),
        r2_bucket = val(&v.r2_bucket),
        r2_account_id = val(&v.r2_account_id),
        r2_access_key_id = val(&v.r2_access_key_id),
        local_bucket = val(&v.local_bucket),
        admin_username = typed(&v.admin_username),
        admin_email = typed(&v.admin_email),
    );
    layout("setup", "", &body, "", "", "", gitquarry_i18n::Locale::DEFAULT)
}
