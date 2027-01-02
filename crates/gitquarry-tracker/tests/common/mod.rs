//! Shared test fixtures: a `TrackerState` backed by a real `LocalBackend`
//! plus a tiny in-memory stand-in for `gitquarry-core`'s own
//! `/_internal/{repos/labels,repos/workflow-states,repos/issue-fields,repos/reader,repos/state,users/exists,users/account,tracker/merge-request,tracker/notices}`, limited
//! to what tracker's domain layer actually calls.

use axum::Router;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::routing::get;
use gitquarry_tracker::core_client::CoreClient;
use gitquarry_tracker::state::{TrackerState, TrackerTarget};
use gitquarry_wire::tracker::{NoticesRequest, NoticesResponse, NotifiedAccount, RepoReader, RepoReaderResponse};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Default, Clone)]
pub struct FakeCore {
    pub labels: Arc<Mutex<HashSet<String>>>,
    pub users: Arc<Mutex<HashSet<String>>>,
    /// Who can read the repo, by username.
    pub readers: Arc<Mutex<HashMap<String, RepoReader>>>,
    /// The account behind each name that has one.
    pub accounts: Arc<Mutex<HashMap<String, gitquarry_wire::tracker::NamedAccount>>>,
    pub merge_requests: Arc<Mutex<HashSet<u64>>>,
    /// The description of each of `merge_requests` that has one.
    pub merge_request_texts: Arc<Mutex<HashMap<u64, String>>>,
    /// Empty answers the default pair, same as core for a repo that never
    /// edited its workflow.
    pub workflow_states: Arc<Mutex<Vec<gitquarry_wire::tracker::WorkflowState>>>,
    /// Empty lists answer the defaults, as core does.
    pub issue_fields: Arc<Mutex<gitquarry_wire::tracker::IssueFieldChoices>>,
    pub archived: Arc<AtomicBool>,
    pub events: Arc<Mutex<Vec<gitquarry_wire::tracker::TrackerEventKind>>>,
    /// Every one asked for; whoever of it is in `accounts` was told.
    pub notices: Arc<Mutex<Vec<NoticesRequest>>>,
    pub refuses_notices: Arc<AtomicBool>,
}

async fn handler_issue_fields(State(fake): State<FakeCore>) -> axum::Json<gitquarry_wire::tracker::IssueFieldChoices> {
    let mut fields = fake.issue_fields.lock().unwrap().clone();
    if fields.priorities.is_empty() {
        fields.priorities = gitquarry_wire::tracker::default_issue_priorities();
    }
    if fields.kinds.is_empty() {
        fields.kinds = gitquarry_wire::tracker::default_issue_kinds();
    }
    axum::Json(fields)
}

async fn handler_workflow_states(State(fake): State<FakeCore>) -> axum::Json<serde_json::Value> {
    let mut states = fake.workflow_states.lock().unwrap().clone();
    if states.is_empty() {
        states = gitquarry_wire::tracker::default_workflow_states();
    }
    axum::Json(serde_json::json!({ "states": states }))
}

async fn handler_labels(
    State(fake): State<FakeCore>,
    Query(_params): Query<HashMap<String, String>>,
) -> axum::Json<serde_json::Value> {
    let labels: Vec<String> = fake.labels.lock().unwrap().iter().cloned().collect();
    axum::Json(serde_json::json!({ "labels": labels }))
}

async fn handler_user_exists(
    State(fake): State<FakeCore>,
    Query(params): Query<HashMap<String, String>>,
) -> axum::Json<serde_json::Value> {
    let username = params.get("username").cloned().unwrap_or_default();
    let exists = fake.users.lock().unwrap().contains(&username);
    axum::Json(serde_json::json!({ "exists": exists }))
}

async fn handler_reader(
    State(fake): State<FakeCore>,
    Query(params): Query<HashMap<String, String>>,
) -> axum::Json<RepoReaderResponse> {
    let reader = fake.readers.lock().unwrap().get(&params["username"]).cloned();
    axum::Json(RepoReaderResponse { reader })
}

async fn handler_repo_state(State(fake): State<FakeCore>) -> axum::Json<serde_json::Value> {
    axum::Json(serde_json::json!({ "archived": fake.archived.load(Ordering::SeqCst) }))
}

async fn handler_user_account(
    State(fake): State<FakeCore>,
    Query(params): Query<HashMap<String, String>>,
) -> axum::Json<serde_json::Value> {
    let username = params.get("username").cloned().unwrap_or_default();
    let account = fake.accounts.lock().unwrap().get(&username).cloned();
    axum::Json(serde_json::json!({ "account": account }))
}

async fn handler_merge_request(
    State(fake): State<FakeCore>,
    Query(params): Query<HashMap<String, String>>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let number: u64 = params.get("number").and_then(|s| s.parse().ok()).unwrap_or(0);
    if fake.merge_requests.lock().unwrap().contains(&number) {
        axum::Json(gitquarry_wire::MergeRequestMeta {
            number,
            description: fake
                .merge_request_texts
                .lock()
                .unwrap()
                .get(&number)
                .cloned()
                .unwrap_or_default(),
            ..Default::default()
        })
        .into_response()
    } else {
        StatusCode::NOT_FOUND.into_response()
    }
}

async fn handler_event(
    State(fake): State<FakeCore>,
    axum::Json(event): axum::Json<gitquarry_wire::tracker::TrackerEvent>,
) -> StatusCode {
    fake.events.lock().unwrap().push(event.kind);
    StatusCode::OK
}

async fn handler_notices(
    State(fake): State<FakeCore>,
    axum::Json(request): axum::Json<NoticesRequest>,
) -> Result<axum::Json<NoticesResponse>, StatusCode> {
    if fake.refuses_notices.load(Ordering::SeqCst) {
        return Err(StatusCode::INTERNAL_SERVER_ERROR);
    }
    let accounts = fake.accounts.lock().unwrap();
    let notified = request
        .recipients
        .iter()
        .filter_map(|recipient| {
            Some(NotifiedAccount {
                username: recipient.username.clone(),
                uid: accounts.get(&recipient.username)?.uid.clone(),
            })
        })
        .collect();
    fake.notices.lock().unwrap().push(request);
    Ok(axum::Json(NoticesResponse { notified }))
}

pub async fn fake_core() -> (CoreClient, FakeCore) {
    let fake = FakeCore::default();
    let app = Router::new()
        .route("/repos/labels", get(handler_labels))
        .route("/repos/workflow-states", get(handler_workflow_states))
        .route("/repos/issue-fields", get(handler_issue_fields))
        .route("/repos/reader", get(handler_reader))
        .route("/repos/state", get(handler_repo_state))
        .route("/users/exists", get(handler_user_exists))
        .route("/users/account", get(handler_user_account))
        .route("/tracker/merge-request", get(handler_merge_request))
        .route("/tracker/event", axum::routing::post(handler_event))
        .route("/tracker/notices", axum::routing::post(handler_notices))
        .with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (
        CoreClient::new(format!("http://{addr}"), "unused".to_string()).unwrap(),
        fake,
    )
}

pub fn test_backend_and_cipher(root: &std::path::Path) -> (Arc<dyn s3db::Backend>, Arc<s3db_crypto::Cipher>) {
    let backend = s3db::LocalBackend::new(&s3db::LocalParams::new(root.to_string_lossy(), s3db::LocalEngine::Redb));
    let cipher = s3db_crypto::Cipher::derive("test passphrase", &[13u8; s3db_crypto::SALT_LEN]).unwrap();
    (Arc::new(backend), Arc::new(cipher))
}

pub async fn test_state(root: &std::path::Path) -> (Arc<TrackerState>, FakeCore) {
    let (backend, cipher) = test_backend_and_cipher(root);
    let (core, fake) = fake_core().await;
    (
        Arc::new(TrackerState {
            backend,
            cipher,
            core,
            background: Default::default(),
        }),
        fake,
    )
}

pub fn test_target() -> TrackerTarget {
    TrackerTarget {
        uid: gitquarry_wire::Uid::new(),
    }
}
