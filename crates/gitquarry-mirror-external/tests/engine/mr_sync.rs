//! Track B (MR sync) through the sweep that runs it in production,
//! [`engine::sync_repo_mirrors`], against a stateful stand-in for the GitLab
//! v4 API. The stand-in answers the git side with 404s, so the ref sync that
//! runs first fails and is logged — the MR pass runs regardless, which is
//! exactly the order the sweep guarantees.

use axum::body::Bytes;
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use gitquarry_core::app::{AppContext, ResolvedRepo, TrackerLink};
use gitquarry_core::domain::merge_request::{self, NewMergeRequest};
use gitquarry_core::domain::repo;
use gitquarry_core::storage::merge_requests::{self, CommentAnchor, DiffSide, MrComment, MrStatus};
use gitquarry_mirror_external::access::{self, ExternalMirror, ExternalMirrorProvider, ExternalPrLink, SyncDirection};
use gitquarry_mirror_external::{domain, engine};
use gitquarry_test_support::interrupted::{
    Before, Interrupted, archived_meanwhile, changed_meanwhile, deleted_meanwhile,
};
use gitquarry_test_support::{Work, ctx, git, set_archived};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};

const T0: &str = "2024-01-01T00:00:00Z";
const T1: &str = "2024-01-01T00:00:01Z";
const MERGE_SHA: &str = "0123456789abcdef0123456789abcdef01234567";

#[derive(Clone)]
struct FakeMr {
    iid: u64,
    title: String,
    description: String,
    state: &'static str,
    author: String,
    source_branch: String,
    target_branch: String,
    updated_at: String,
    merged_by: Option<String>,
    merge_commit_sha: Option<String>,
}

impl FakeMr {
    fn open(iid: u64, source: &str, title: &str, author: &str, updated_at: &str) -> Self {
        FakeMr {
            iid,
            title: title.to_string(),
            description: String::new(),
            state: "opened",
            author: author.to_string(),
            source_branch: source.to_string(),
            target_branch: "main".to_string(),
            updated_at: updated_at.to_string(),
            merged_by: None,
            merge_commit_sha: None,
        }
    }

    fn json(&self) -> Value {
        json!({
            "iid": self.iid,
            "title": self.title,
            "description": self.description,
            "state": self.state,
            "author": {"username": self.author},
            "source_branch": self.source_branch,
            "target_branch": self.target_branch,
            "created_at": T0,
            "updated_at": self.updated_at,
            "merged_at": self.merged_by.as_ref().map(|_| T1),
            "merged_by": self.merged_by.as_ref().map(|u| json!({"username": u})),
            "merge_commit_sha": self.merge_commit_sha,
        })
    }
}

#[derive(Clone)]
struct FakeNote {
    id: u64,
    author: String,
    body: String,
}

#[derive(Default)]
struct FakeGitLab {
    mrs: Vec<FakeMr>,
    notes: HashMap<u64, Vec<FakeNote>>,
    next_note_id: u64,
    /// Answers every new-MR POST with a 422 and counts them, so a test can
    /// see when the retries stop.
    reject_creates: bool,
    create_attempts: u32,
    requests: u32,
    /// From this request on, counting from 1, every answer is a 429 with an
    /// hour's `retry-after`.
    limited_from: Option<u32>,
    /// Requests for anything but MRs, which is the releases.
    release_requests: u32,
    meanwhile: Mutex<Option<Meanwhile>>,
}

/// What happens before a GET of a path with that ending is answered.
type Meanwhile = (&'static str, futures::future::BoxFuture<'static, ()>);

type Shared = Arc<RwLock<FakeGitLab>>;

async fn handle(State(state): State<Shared>, req: Request) -> Response {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let first_page = req
        .uri()
        .query()
        .is_none_or(|q| !q.split('&').any(|kv| kv.starts_with("page=") && kv != "page=1"));
    let body: Value = axum::body::to_bytes(req.into_body(), usize::MAX)
        .await
        .ok()
        .filter(|b: &Bytes| !b.is_empty())
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or(Value::Null);
    let Some(rest) = path.strip_prefix("/api/v4/projects/acme%2Fdemo/merge_requests") else {
        if path.starts_with("/api/v4/") {
            state.write().unwrap().release_requests += 1;
        }
        return StatusCode::NOT_FOUND.into_response();
    };
    let segments: Vec<&str> = rest.split('/').filter(|s| !s.is_empty()).collect();
    let meanwhile = match method == Method::GET {
        true => {
            let gl = state.read().unwrap();
            gl.meanwhile.lock().unwrap().take_if(|(end, _)| path.ends_with(*end))
        }
        false => None,
    };
    if let Some((_, action)) = meanwhile {
        action.await;
    }
    let mut gl = state.write().unwrap();
    gl.requests += 1;
    if gl.limited_from.is_some_and(|first| gl.requests >= first) {
        return (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "3600")]).into_response();
    }
    let str_field = |name: &str| body.get(name).and_then(Value::as_str).map(str::to_string);
    let reply = match (method, segments.as_slice()) {
        (Method::GET, []) => json!(if first_page {
            gl.mrs.iter().map(FakeMr::json).collect()
        } else {
            Vec::new()
        }),
        (Method::POST, []) if gl.reject_creates => {
            gl.create_attempts += 1;
            return StatusCode::UNPROCESSABLE_ENTITY.into_response();
        }
        (Method::POST, []) => {
            let iid = gl.mrs.iter().map(|m| m.iid).max().unwrap_or(0) + 1;
            let mut mr = FakeMr::open(
                iid,
                &str_field("source_branch").unwrap_or_default(),
                "",
                "faketester",
                T0,
            );
            mr.title = str_field("title").unwrap_or_default();
            mr.description = str_field("description").unwrap_or_default();
            mr.target_branch = str_field("target_branch").unwrap_or_default();
            gl.mrs.push(mr.clone());
            mr.json()
        }
        (method, [n, tail @ ..]) => {
            let Ok(n) = n.parse::<u64>() else {
                return StatusCode::NOT_FOUND.into_response();
            };
            match (method, tail) {
                (Method::GET, ["notes"]) => {
                    let notes = if first_page {
                        gl.notes.get(&n).cloned().unwrap_or_default()
                    } else {
                        Vec::new()
                    };
                    json!(
                        notes
                            .iter()
                            .map(|note| json!({"id": note.id, "author": {"username": note.author},
                        "body": note.body, "created_at": T0, "system": false}))
                            .collect::<Vec<_>>()
                    )
                }
                (Method::POST, ["notes"]) => {
                    gl.next_note_id += 1;
                    let note = FakeNote {
                        id: gl.next_note_id,
                        author: "faketester".to_string(),
                        body: str_field("body").unwrap_or_default(),
                    };
                    gl.notes.entry(n).or_default().push(note.clone());
                    json!({"id": note.id, "author": {"username": note.author}, "body": note.body, "created_at": T0})
                }
                (method, tail) => {
                    let Some(mr) = gl.mrs.iter_mut().find(|m| m.iid == n) else {
                        return StatusCode::NOT_FOUND.into_response();
                    };
                    match (method, tail) {
                        (Method::GET, []) => {}
                        (Method::PUT, []) => {
                            if let Some(title) = str_field("title") {
                                mr.title = title;
                            }
                            if let Some(description) = str_field("description") {
                                mr.description = description;
                            }
                            match str_field("state_event").as_deref() {
                                Some("close") => mr.state = "closed",
                                Some("reopen") => mr.state = "opened",
                                _ => {}
                            }
                            mr.updated_at = T1.to_string();
                        }
                        (Method::PUT, ["merge"]) => merge(mr),
                        _ => return StatusCode::NOT_FOUND.into_response(),
                    }
                    mr.json()
                }
            }
        }
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    axum::Json(reply).into_response()
}

fn merge(mr: &mut FakeMr) {
    mr.state = "merged";
    mr.merge_commit_sha = Some(MERGE_SHA.to_string());
    mr.merged_by = Some("faketester".to_string());
    mr.updated_at = T1.to_string();
}

async fn fake_gitlab(initial: FakeGitLab) -> (String, Shared) {
    let state = Arc::new(RwLock::new(initial));
    let app = axum::Router::new().fallback(handle).with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, state)
}

/// Real `main` and `feature` (one commit ahead) in the bucket: importing an
/// MR writes its branches into the repo's git mirror, so they have to name
/// objects that exist.
async fn push_main_and_feature(repo: &ResolvedRepo) {
    let work = Work::new().await;
    work.commit(&[("f.txt", "main\n")], "main\n").await;
    git(work.path(), &["checkout", "-q", "-b", "feature"]).await;
    work.commit(&[("f.txt", "feature\n")], "feature\n").await;
    work.push(repo, "refs/heads/main").await;
}

struct World {
    _dir: tempfile::TempDir,
    ctx: AppContext,
    repo: ResolvedRepo,
    mirror: ExternalMirror,
    gitlab: Shared,
}

/// A repo with `main` and `feature` already mirrored, plus one stored GitLab mirror of it pointed at the stand-in.
async fn world(direction: SyncDirection, gitlab: FakeGitLab) -> World {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let repo = gitquarry_test_support::repo(&ctx, "team/proj").await;
    push_main_and_feature(&repo).await;

    let (mut settings, etag) = gitquarry_core::storage::settings::get_settings(ctx.backend().as_ref(), &ctx.cipher)
        .await
        .unwrap();
    settings.mirror_extra_hosts.push("http://127.0.0.1".to_string());
    let _ = gitquarry_core::storage::settings::put_settings(
        ctx.backend().as_ref(),
        &settings,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await
    .unwrap();

    let (base, gitlab) = fake_gitlab(gitlab).await;
    let mirror = domain::create(
        &ctx,
        &repo.uid,
        ExternalMirror {
            remote_url: format!("{base}/acme/demo"),
            token: gitquarry_mirror_external::publish::MirrorToken::new("glpat-secret".to_string()),
            provider: ExternalMirrorProvider::GitLab,
            direction,
            enabled: true,
            sync_merge_requests: true,
            label: "backup".to_string(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    World {
        _dir: dir,
        ctx,
        repo,
        mirror,
        gitlab,
    }
}

impl World {
    async fn sweep(&self) {
        engine::sync_repo_mirrors(&self.ctx, &self.repo, engine::SyncTrigger::Sweep)
            .await
            .unwrap();
    }

    async fn change_token(&self) {
        let (mut mirror, etag) = domain::get(&self.ctx, &self.repo.uid, &self.mirror.id)
            .await
            .unwrap()
            .unwrap();
        mirror.token = gitquarry_mirror_external::publish::MirrorToken::new("glpat-other".to_string());
        let _ = domain::update(&self.ctx, &self.repo.uid, &mirror, &etag).await.unwrap();
    }

    /// Points the mirror at another project, or back, as the edit form does.
    async fn point_at(&self, remote_url: &str) {
        repoint(&self.ctx, &self.repo, &self.mirror.id, remote_url).await;
    }

    /// The repo as another server on the same bucket has it.
    fn elsewhere(&self) -> (AppContext, ResolvedRepo) {
        let ctx = AppContext {
            backend: Arc::clone(&self.ctx.backend),
            cipher: Arc::clone(&self.ctx.cipher),
            ..ctx(&self._dir.path().join("elsewhere"))
        };
        let repo = ResolvedRepo {
            remote: ctx.remote_for_uid(&self.repo.uid),
            uid: self.repo.uid.clone(),
        };
        (ctx, repo)
    }

    /// Runs `action` right before the next GET of a path ending in `path`.
    fn meanwhile(&self, path: &'static str, action: impl Future<Output = ()> + Send + 'static) {
        let gl = self.gitlab.read().unwrap();
        *gl.meanwhile.lock().unwrap() = Some((path, Box::pin(action)));
    }

    async fn stored(&self) -> ExternalMirror {
        let stored = domain::get(&self.ctx, &self.repo.uid, &self.mirror.id).await;
        stored.unwrap().unwrap().0
    }

    fn requests(&self) -> u32 {
        self.gitlab.read().unwrap().requests
    }

    async fn local_mr(&self, title: &str, author: &str) -> u64 {
        merge_request::create(
            &self.ctx,
            &self.repo,
            NewMergeRequest {
                source_repo: &self.repo.uid,
                source_branch: "feature",
                target_branch: "main",
                title,
                description: "d",
                author,
            },
            gitquarry_i18n::Locale::En,
        )
        .await
        .unwrap()
        .number
    }

    async fn link(&self, local_number: u64, external_number: u64) {
        let link = ExternalPrLink {
            local_number,
            external_number,
            remote_updated_cursor: T0.to_string(),
            ..Default::default()
        };
        let _ = access::put_mr_link(
            self.ctx.backend().as_ref(),
            &self.ctx.cipher,
            &self.repo.uid,
            &self.mirror.id,
            &link,
            None,
        )
        .await
        .unwrap();
    }

    async fn links(&self) -> Vec<ExternalPrLink> {
        access::list_mr_links(
            self.ctx.backend().as_ref(),
            &self.ctx.cipher,
            &self.repo.uid,
            &self.mirror.id,
        )
        .await
        .unwrap()
    }

    async fn local_mrs(&self) -> Vec<merge_requests::MergeRequestMeta> {
        merge_requests::list_merge_requests(&self.ctx.backend(), &self.ctx.cipher, &self.repo.uid)
            .await
            .unwrap()
    }

    async fn add_local_comment(&self, number: u64, comment: MrComment) {
        merge_requests::add_mr_comment(
            self.ctx.backend().as_ref(),
            &self.ctx.cipher,
            &self.repo.uid,
            number,
            &comment,
        )
        .await
        .unwrap();
    }

    fn remote_note_bodies(&self, number: u64) -> Vec<String> {
        let gl = self.gitlab.read().unwrap();
        gl.notes
            .get(&number)
            .map(|n| n.iter().map(|n| n.body.clone()).collect())
            .unwrap_or_default()
    }
}

/// With a token of its own, as another host and port ask for.
async fn repoint(ctx: &AppContext, repo: &ResolvedRepo, mirror_id: &str, remote_url: &str) {
    let (mut mirror, etag) = domain::get(ctx, &repo.uid, mirror_id).await.unwrap().unwrap();
    mirror.remote_url = remote_url.to_string();
    mirror.token = gitquarry_mirror_external::publish::MirrorToken::new(format!("{}-next", mirror.token.expose()));
    let saved = domain::update(ctx, &repo.uid, &mirror, &etag).await.unwrap();
    assert_eq!(saved, gitquarry_core::storage::Cas::Ok);
}

fn with_mr(mr: FakeMr) -> FakeGitLab {
    FakeGitLab {
        mrs: vec![mr],
        ..Default::default()
    }
}

#[tokio::test]
async fn discovers_a_new_remote_mr_and_links_it() {
    let w = world(
        SyncDirection::Bidirectional,
        with_mr(FakeMr::open(7, "feature", "external title", "alice", T0)),
    )
    .await;
    w.sweep().await;

    let local = w.local_mrs().await;
    assert_eq!(local.len(), 1);
    assert_eq!(local[0].title, "external title");
    // Never plain "alice": that would hand a local alice this MR.
    assert_eq!(local[0].author, "127.0.0.1/alice");
    let links = w.links().await;
    assert_eq!(links.len(), 1);
    assert_eq!((links[0].external_number, links[0].local_number), (7, local[0].number));
}

/// `#N` in an imported text is the other forge's issue N, which has nothing
/// to do with the local one.
#[tokio::test]
async fn an_imported_mr_tells_the_tracker_of_no_mention() {
    let calls = Arc::new(RwLock::new(Vec::<String>::new()));
    let seen = Arc::clone(&calls);
    let tracker = axum::Router::new().fallback(move |req: Request| {
        seen.write().unwrap().push(req.uri().path().to_string());
        std::future::ready(StatusCode::OK)
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, tracker).await.unwrap() });

    let mut w = world(
        SyncDirection::Bidirectional,
        with_mr(FakeMr::open(7, "feature", "fixes #1", "alice", T0)),
    )
    .await;
    w.ctx.tracker = Some(TrackerLink {
        base_url,
        internal_token: "unused".to_string(),
        http: gitquarry_wire::ipc::loopback_client().unwrap(),
    });
    w.sweep().await;
    assert_eq!(w.local_mrs().await.len(), 1);
    w.local_mr("for #2", "bob").await;
    w.ctx.shutdown.begin_drain();
    w.ctx.shutdown.wait_idle().await;

    // Only the local one's.
    assert_eq!(*calls.read().unwrap(), ["/_internal/tracker/merge-request-referenced"]);
}

#[tokio::test]
async fn a_host_taken_off_the_allowlist_gets_no_mr_sync_either() {
    let w = world(
        SyncDirection::Bidirectional,
        with_mr(FakeMr::open(7, "feature", "external title", "alice", T0)),
    )
    .await;
    w.local_mr("local title", "bob").await;
    let (mut settings, etag) = gitquarry_core::storage::settings::get_settings(w.ctx.backend().as_ref(), &w.ctx.cipher)
        .await
        .unwrap();
    settings.mirror_extra_hosts.clear();
    let _ = gitquarry_core::storage::settings::put_settings(
        w.ctx.backend().as_ref(),
        &settings,
        etag.as_deref(),
        &w.ctx.cipher,
    )
    .await
    .unwrap();
    w.sweep().await;

    // Nothing imported, nothing exported: the forge was never asked.
    assert_eq!(w.local_mrs().await.len(), 1);
    assert_eq!(w.gitlab.read().unwrap().mrs.len(), 1);
    assert!(w.links().await.is_empty());
}

#[tokio::test]
async fn creates_a_linked_remote_mr_for_an_unlinked_local_one() {
    let w = world(SyncDirection::Bidirectional, FakeGitLab::default()).await;
    w.local_mr("local title", "bob").await;
    w.sweep().await;

    let titles: Vec<String> = w.gitlab.read().unwrap().mrs.iter().map(|m| m.title.clone()).collect();
    assert_eq!(titles, ["local title"]);
    assert_eq!(w.links().await.len(), 1);
}

#[tokio::test]
async fn comment_anti_loop_exports_once_and_imports_once() {
    let mut gitlab = with_mr(FakeMr::open(7, "feature", "t", "bob", T0));
    gitlab.next_note_id = 99;
    gitlab.notes.insert(
        7,
        vec![FakeNote {
            id: 99,
            author: "dave".to_string(),
            body: "from gitlab".to_string(),
        }],
    );
    let w = world(SyncDirection::Bidirectional, gitlab).await;
    let mr = w.local_mr("t", "bob").await;
    w.link(mr, 7).await;

    // One genuinely-local comment, and one already imported from this very
    // mirror (which must never be re-exported).
    merge_request::add_comment(&w.ctx, &w.repo, mr, "alice", "local reply", gitquarry_i18n::Locale::En)
        .await
        .unwrap();
    w.add_local_comment(
        mr,
        MrComment {
            author: "carol".to_string(),
            body: "already from gitlab".to_string(),
            created_at: T0.to_string(),
            origin: Some(w.mirror.id.clone()),
            ..Default::default()
        },
    )
    .await;

    w.sweep().await;
    let exported = w.remote_note_bodies(7);
    assert_eq!(exported.iter().filter(|b| *b == "local reply").count(), 1);
    assert!(!exported.iter().any(|b| b == "already from gitlab"));
    let imported = merge_requests::list_mr_comments(&w.ctx.backend(), &w.ctx.cipher, &w.repo.uid, mr)
        .await
        .unwrap();
    assert_eq!(imported.iter().filter(|c| c.body == "from gitlab").count(), 1);
    assert!(
        imported
            .iter()
            .any(|c| c.body == "from gitlab" && c.author == "127.0.0.1/dave")
    );

    w.sweep().await;
    assert_eq!(
        w.remote_note_bodies(7).len(),
        exported.len(),
        "no duplicate export on a second tick"
    );
    let imported_again = merge_requests::list_mr_comments(&w.ctx.backend(), &w.ctx.cipher, &w.repo.uid, mr)
        .await
        .unwrap();
    assert_eq!(
        imported_again.len(),
        imported.len(),
        "no duplicate import on a second tick"
    );
}

#[tokio::test]
async fn a_line_comment_carries_its_position_into_the_exported_body() {
    let w = world(SyncDirection::Bidirectional, FakeGitLab::default()).await;
    let mr = w.local_mr("t", "bob").await;
    w.add_local_comment(
        mr,
        MrComment {
            author: "alice".to_string(),
            body: "looks good".to_string(),
            created_at: T0.to_string(),
            ..Default::default()
        },
    )
    .await;
    w.add_local_comment(
        mr,
        MrComment {
            author: "alice".to_string(),
            body: "why this?".to_string(),
            created_at: T0.to_string(),
            anchor: Some(CommentAnchor {
                path: "src/main.rs".to_string(),
                side: DiffSide::New,
                line: 42,
            }),
            ..Default::default()
        },
    )
    .await;
    w.sweep().await;

    let external = w.links().await[0].external_number;
    let mut bodies = w.remote_note_bodies(external);
    bodies.sort();
    assert_eq!(bodies, ["`src/main.rs:42`\n\nwhy this?", "looks good"]);
}

#[tokio::test]
async fn merge_on_the_external_side_marks_the_local_mr_merged() {
    let mut remote = FakeMr::open(7, "feature", "t", "bob", T0);
    merge(&mut remote);
    let w = world(SyncDirection::Bidirectional, with_mr(remote)).await;
    let mr = w.local_mr("t", "bob").await;
    w.link(mr, 7).await;
    w.sweep().await;

    let local = merge_request::get(&w.ctx, &w.repo, mr).await.unwrap().unwrap();
    assert_eq!(local.status, MrStatus::Merged);
    assert_eq!(local.merge_commit_sha.as_deref(), Some(MERGE_SHA));
    // Never a bare login: a local user of that name didn't merge it.
    assert_eq!(local.merged_by.as_deref(), Some("127.0.0.1/faketester"));
}

#[tokio::test]
async fn a_merge_whose_sha_isnt_an_object_id_is_not_recorded() {
    let mut remote = FakeMr::open(7, "feature", "t", "bob", T0);
    merge(&mut remote);
    remote.merge_commit_sha = Some("<img src=x>".to_string());
    let w = world(SyncDirection::Bidirectional, with_mr(remote)).await;
    let mr = w.local_mr("t", "bob").await;
    w.link(mr, 7).await;
    w.sweep().await;

    let local = merge_request::get(&w.ctx, &w.repo, mr).await.unwrap().unwrap();
    assert_eq!(local.status, MrStatus::Open);
    assert_eq!(local.merge_commit_sha, None);
}

#[tokio::test]
async fn remote_title_change_wins_when_newer_than_the_cursor() {
    let w = world(
        SyncDirection::Bidirectional,
        with_mr(FakeMr::open(
            7,
            "feature",
            "new title from gitlab",
            "bob",
            "2024-01-02T00:00:00Z",
        )),
    )
    .await;
    let mr = w.local_mr("old title", "bob").await;
    w.link(mr, 7).await;
    w.sweep().await;

    let local = merge_request::get(&w.ctx, &w.repo, mr).await.unwrap().unwrap();
    assert_eq!(local.title, "new title from gitlab");
}

#[tokio::test]
async fn a_pull_only_mirror_never_creates_a_mr_on_the_external_side() {
    let w = world(SyncDirection::PullOnly, FakeGitLab::default()).await;
    w.local_mr("local only", "alice").await;
    w.sweep().await;

    assert!(
        w.gitlab.read().unwrap().mrs.is_empty(),
        "a pull-only mirror pushed an MR"
    );
    assert!(w.links().await.is_empty());
}

#[tokio::test]
async fn a_push_only_mirror_never_imports_a_remote_mr() {
    let w = world(
        SyncDirection::PushOnly,
        with_mr(FakeMr::open(9, "feature", "external title", "bob", T0)),
    )
    .await;
    w.sweep().await;

    assert!(
        w.local_mrs().await.is_empty(),
        "a push-only mirror imported a remote MR"
    );
}

/// The anti-loop bookkeeping has to survive a lost CAS race on the link:
/// dropping it (what unwrapping the `Cas` away used to do) means every
/// comment gets exported a second time on the next pass.
#[tokio::test]
async fn a_concurrent_link_write_doesnt_cost_the_comment_dedup_state() {
    let w = world(SyncDirection::Bidirectional, FakeGitLab::default()).await;
    let mr = w.local_mr("local", "alice").await;
    w.add_local_comment(
        mr,
        MrComment {
            author: "alice".to_string(),
            body: "mine to export".to_string(),
            created_at: T0.to_string(),
            ..Default::default()
        },
    )
    .await;
    w.sweep().await;
    let external = w.links().await[0].external_number;
    assert_eq!(w.remote_note_bodies(external).len(), 1);

    // Someone else writes the link between the two passes, invalidating the
    // etag the next pass would have used.
    let (stored, etag) = access::get_mr_link(w.ctx.backend().as_ref(), &w.ctx.cipher, &w.repo.uid, &w.mirror.id, mr)
        .await
        .unwrap();
    let mut stored = stored.unwrap();
    stored.remote_updated_cursor = "2024-01-02T00:00:00Z".to_string();
    let _ = access::put_mr_link(
        w.ctx.backend().as_ref(),
        &w.ctx.cipher,
        &w.repo.uid,
        &w.mirror.id,
        &stored,
        etag.as_deref(),
    )
    .await
    .unwrap();

    w.sweep().await;
    assert_eq!(
        w.remote_note_bodies(external).len(),
        1,
        "the comment was exported twice"
    );
}

#[tokio::test]
async fn only_open_same_repo_mrs_are_exported() {
    let w = world(SyncDirection::Bidirectional, FakeGitLab::default()).await;
    let closed = w.local_mr("closed one", "bob").await;
    let _ = merge_request::close(&w.ctx, &w.repo, closed, None, gitquarry_i18n::Locale::En)
        .await
        .unwrap();
    let fork = w.local_mr("from a fork", "bob").await;
    let (mr, etag) = merge_requests::get_merge_request(w.ctx.backend().as_ref(), &w.ctx.cipher, &w.repo.uid, fork)
        .await
        .unwrap();
    let mut mr = mr.unwrap();
    mr.source_repo = gitquarry_core::storage::uid::Uid::from("bob/proj".to_string());
    let _ = merge_requests::put_merge_request(
        w.ctx.backend().as_ref(),
        &w.ctx.cipher,
        &w.repo.uid,
        &mr,
        etag.as_deref(),
    )
    .await
    .unwrap();
    w.sweep().await;

    assert!(w.gitlab.read().unwrap().mrs.is_empty());
    assert!(w.links().await.is_empty());
}

#[tokio::test]
async fn a_rejected_export_stops_being_retried() {
    let w = world(
        SyncDirection::Bidirectional,
        FakeGitLab {
            reject_creates: true,
            ..Default::default()
        },
    )
    .await;
    w.local_mr("rejected", "bob").await;
    for _ in 0..access::MAX_MR_EXPORT_ATTEMPTS + 2 {
        w.sweep().await;
    }
    assert_eq!(w.gitlab.read().unwrap().create_attempts, access::MAX_MR_EXPORT_ATTEMPTS);
}

/// Every request sent into a limit that is still on can make it longer, so
/// the time the forge named holds back the ticks after the one it stopped.
#[tokio::test]
async fn a_rate_limited_mr_sync_asks_nothing_until_the_limit_ends_or_the_token_changes() {
    let w = world(
        SyncDirection::Bidirectional,
        FakeGitLab {
            limited_from: Some(1),
            ..Default::default()
        },
    )
    .await;
    w.sweep().await;
    assert_eq!(w.requests(), 1);

    w.sweep().await;
    assert_eq!(w.requests(), 1, "the limited forge was asked again");

    // The limit was the old token's.
    w.gitlab.write().unwrap().limited_from = None;
    w.change_token().await;
    w.sweep().await;
    assert!(w.requests() > 1);
}

#[tokio::test]
async fn a_rate_limit_ends_the_mr_pass_without_counting_as_a_rejected_export() {
    let w = world(
        SyncDirection::Bidirectional,
        FakeGitLab {
            // The listing is answered, the first export is not.
            limited_from: Some(2),
            ..Default::default()
        },
    )
    .await;
    w.local_mr("one", "bob").await;
    w.local_mr("two", "bob").await;
    w.sweep().await;

    assert_eq!(w.requests(), 2, "the pass went on into the limit");
    let (stored, _etag) = domain::get(&w.ctx, &w.repo.uid, &w.mirror.id).await.unwrap().unwrap();
    assert!(stored.mr_export_failures.is_empty(), "{:?}", stored.mr_export_failures);

    w.gitlab.write().unwrap().limited_from = None;
    w.change_token().await;
    w.sweep().await;
    assert_eq!(w.links().await.len(), 2);
}

/// The second import fails (its link slot is already taken), the first
/// succeeds with a newer `updated_at`. A cursor taken from the links alone
/// would jump past the failed one and never list it again.
#[tokio::test]
async fn an_mr_whose_import_failed_is_listed_again_next_tick() {
    let w = world(
        SyncDirection::Bidirectional,
        FakeGitLab {
            mrs: vec![
                FakeMr::open(2, "feature", "newer", "alice", T1),
                FakeMr::open(1, "feature", "older", "alice", T0),
            ],
            ..Default::default()
        },
    )
    .await;
    w.link(2, 999).await;
    w.sweep().await;
    assert!(!w.links().await.iter().any(|l| l.external_number == 1));

    w.sweep().await;
    assert!(w.links().await.iter().any(|l| l.external_number == 1));
}

/// An MR opened from a fork carries a head branch that lives in that fork,
/// which Track A never mirrors — so it can never be imported, and must be
/// skipped instead of failing `create` again on every tick.
#[tokio::test]
async fn an_external_mr_whose_branches_arent_mirrored_is_skipped_not_retried() {
    let w = world(
        SyncDirection::Bidirectional,
        with_mr(FakeMr::open(11, "contributor-patch", "from a fork", "carol", T0)),
    )
    .await;
    w.sweep().await;

    assert!(w.local_mrs().await.is_empty());
    assert!(
        w.links().await.is_empty(),
        "an MR that can't be imported shouldn't get a link"
    );
}

/// "Sync now" of a mirror whose ref sync fails, as the git side here does.
async fn sync_now_with_releases(w: &World) -> String {
    let (mut mirror, etag) = domain::get(&w.ctx, &w.repo.uid, &w.mirror.id).await.unwrap().unwrap();
    mirror.sync_releases = true;
    let _ = domain::update(&w.ctx, &w.repo.uid, &mirror, &etag).await.unwrap();
    let error = engine::sync_one_mirror_now(&w.ctx, &w.repo, &mirror).await.unwrap_err();
    let (stored, _etag) = domain::get(&w.ctx, &w.repo.uid, &w.mirror.id).await.unwrap().unwrap();
    assert_eq!(stored.last_error, Some(error.to_string()));
    error.to_string()
}

#[tokio::test]
async fn sync_now_goes_on_to_mrs_and_releases_after_the_refs_fail() {
    let w = world(SyncDirection::Bidirectional, FakeGitLab::default()).await;

    let error = sync_now_with_releases(&w).await;

    assert!(error.contains("ls-remote"), "{error}");
    assert!(w.requests() > 0, "the MRs were skipped");
    assert!(
        w.gitlab.read().unwrap().release_requests > 0,
        "the releases were skipped"
    );
}

#[tokio::test]
async fn sync_now_asks_for_no_releases_once_the_mr_pass_was_rate_limited() {
    let w = world(
        SyncDirection::Bidirectional,
        FakeGitLab {
            limited_from: Some(1),
            ..Default::default()
        },
    )
    .await;

    sync_now_with_releases(&w).await;

    assert_eq!(w.requests(), 1);
    assert_eq!(
        w.gitlab.read().unwrap().release_requests,
        0,
        "the limited forge was asked again"
    );
}

/// An archived repo takes no merge request change, from a mirror either
/// (#1167): both ways wait, and carry on once it is unarchived.
#[tokio::test]
async fn an_archived_repo_syncs_no_merge_request_until_it_is_unarchived() {
    let mut external = FakeMr::open(7, "feature", "external title", "alice", T0);
    let w = world(SyncDirection::Bidirectional, with_mr(external.clone())).await;
    w.sweep().await;
    let number = w.local_mrs().await[0].number;
    let comment = MrComment {
        author: "bob".to_string(),
        body: "said here".to_string(),
        created_at: T0.to_string(),
        ..Default::default()
    };
    w.add_local_comment(number, comment).await;
    external.state = "closed";
    external.updated_at = T1.to_string();
    {
        let mut gl = w.gitlab.write().unwrap();
        gl.mrs = vec![external, FakeMr::open(8, "feature", "second", "alice", T1)];
        gl.notes.entry(7).or_default().push(FakeNote {
            id: 90,
            author: "alice".to_string(),
            body: "said there".to_string(),
        });
    }
    gitquarry_test_support::set_archived(&w.ctx, &w.repo, true).await;
    w.sweep().await;

    let local = w.local_mrs().await;
    assert_eq!(local.len(), 1, "a merge request was imported");
    assert_eq!(local[0].status, MrStatus::Open);
    let comments = async || {
        merge_request::list_comments(&w.ctx, &w.repo, number)
            .await
            .unwrap()
            .into_iter()
            .map(|(_, c)| c.body)
            .collect::<Vec<_>>()
    };
    assert_eq!(comments().await, ["said here"]);
    assert_eq!(w.remote_note_bodies(7), ["said there"]);

    gitquarry_test_support::set_archived(&w.ctx, &w.repo, false).await;
    w.sweep().await;
    let local = w.local_mrs().await;
    assert_eq!(local.len(), 2);
    let first = local.iter().find(|mr| mr.number == number).unwrap();
    assert_eq!(first.status, MrStatus::Closed);
    assert_eq!(comments().await.len(), 2);
}

/// One sweep of `w` on a server that finds the repo archived once `when` holds
/// of the forge.
async fn swept_while_archived(w: &World, when: impl Fn(&FakeGitLab) -> bool + Send + Sync + 'static) {
    let scratch = tempfile::tempdir().unwrap();
    let gitlab = Arc::clone(&w.gitlab);
    let (server, repo, archiving) = archived_meanwhile(&w.ctx, &w.repo.uid, scratch.path(), move || {
        when(&gitlab.read().unwrap())
    });
    engine::sync_repo_mirrors(&server, &repo, engine::SyncTrigger::Sweep)
        .await
        .unwrap();
    assert!(archiving.happened().await);
}

/// Refused before the forge was asked, so it is no failed export either: those
/// are only tried a few times.
#[tokio::test]
async fn a_repo_archived_during_the_sweep_exports_no_merge_request() {
    let w = world(SyncDirection::Bidirectional, FakeGitLab::default()).await;
    w.local_mr("local title", "bob").await;

    swept_while_archived(&w, |gl| gl.requests > 0).await;

    assert!(w.gitlab.read().unwrap().mrs.is_empty());
    let (stored, _etag) = domain::get(&w.ctx, &w.repo.uid, &w.mirror.id).await.unwrap().unwrap();
    assert!(stored.mr_export_failures.is_empty(), "{:?}", stored.mr_export_failures);

    set_archived(&w.ctx, &w.repo, false).await;
    w.sweep().await;
    assert_eq!(w.gitlab.read().unwrap().mrs.len(), 1);
}

#[tokio::test]
async fn a_repo_archived_during_the_sweep_exports_no_comment() {
    let w = world(SyncDirection::Bidirectional, FakeGitLab::default()).await;
    let number = w.local_mr("local title", "bob").await;
    let comment = MrComment {
        author: "bob".to_string(),
        body: "said here".to_string(),
        created_at: T0.to_string(),
        ..Default::default()
    };
    w.add_local_comment(number, comment).await;

    swept_while_archived(&w, |gl| !gl.mrs.is_empty()).await;

    let external = w.links().await[0].external_number;
    assert_eq!(w.remote_note_bodies(external), Vec::<String>::new());

    set_archived(&w.ctx, &w.repo, false).await;
    w.sweep().await;
    assert_eq!(w.gitlab.read().unwrap().mrs.len(), 1);
    assert_eq!(w.remote_note_bodies(external), ["said here"]);
}

#[tokio::test]
async fn a_repo_deleted_during_the_sweep_exports_neither_a_merge_request_nor_a_comment() {
    type When = fn(&FakeGitLab) -> bool;
    let moments: [(When, usize); 2] = [(|gl| gl.requests > 0, 0), (|gl| !gl.mrs.is_empty(), 1)];
    for (when, exported) in moments {
        let w = world(SyncDirection::Bidirectional, FakeGitLab::default()).await;
        let number = w.local_mr("local title", "bob").await;
        let comment = MrComment {
            author: "bob".to_string(),
            body: "said here".to_string(),
            created_at: T0.to_string(),
            ..Default::default()
        };
        w.add_local_comment(number, comment).await;
        let scratch = tempfile::tempdir().unwrap();
        let gitlab = Arc::clone(&w.gitlab);
        let (server, repo, deleting) = deleted_meanwhile(&w.ctx, &w.repo.uid, scratch.path(), move || {
            when(&gitlab.read().unwrap())
        });

        engine::sync_repo_mirrors(&server, &repo, engine::SyncTrigger::Sweep)
            .await
            .unwrap();

        assert!(deleting.happened().await);
        assert_eq!(w.gitlab.read().unwrap().mrs.len(), exported);
        for link in w.links().await {
            assert_eq!(w.remote_note_bodies(link.external_number), Vec::<String>::new());
        }
        let (stored, _etag) = domain::get(&w.ctx, &w.repo.uid, &w.mirror.id).await.unwrap().unwrap();
        assert!(stored.mr_export_failures.is_empty(), "{:?}", stored.mr_export_failures);

        gitquarry_core::domain::repo::restore(&w.ctx, &w.repo).await.unwrap();
        w.sweep().await;
        assert_eq!(w.gitlab.read().unwrap().mrs.len(), 1);
        let external = w.links().await[0].external_number;
        assert_eq!(w.remote_note_bodies(external), ["said here"]);
    }
}

/// One sweep of `w` on a server that finds the mirror changed by `edit` after
/// its first request to the forge.
async fn swept_while_edited(w: &World, edit: fn(&mut ExternalMirror)) {
    let scratch = tempfile::tempdir().unwrap();
    let gitlab = Arc::clone(&w.gitlab);
    let asked = move || gitlab.read().unwrap().requests > 0;
    let id = w.mirror.id.clone();
    let (server, repo, editing) =
        changed_meanwhile(&w.ctx, &w.repo.uid, scratch.path(), asked, |ctx, repo| async move {
            let (mut mirror, _etag) = domain::get(&ctx, &repo.uid, &id).await.unwrap().unwrap();
            edit(&mut mirror);
            crate::store(&ctx, &repo, &mirror).await;
        });
    engine::sync_repo_mirrors(&server, &repo, engine::SyncTrigger::Sweep)
        .await
        .unwrap();
    assert!(editing.happened().await);
}

#[tokio::test]
async fn a_mirror_changed_during_the_sweep_exports_no_merge_request() {
    let edits: [fn(&mut ExternalMirror); 3] = [
        |m| m.enabled = false,
        |m| m.sync_merge_requests = false,
        |m| m.direction = SyncDirection::PullOnly,
    ];
    for edit in edits {
        let w = world(SyncDirection::Bidirectional, FakeGitLab::default()).await;
        w.local_mr("local title", "bob").await;

        swept_while_edited(&w, edit).await;

        assert!(w.gitlab.read().unwrap().mrs.is_empty());
        let (stored, _etag) = domain::get(&w.ctx, &w.repo.uid, &w.mirror.id).await.unwrap().unwrap();
        assert!(stored.mr_export_failures.is_empty(), "{:?}", stored.mr_export_failures);
    }
}

/// A sweep of `w` during which another process deletes the repo while the forge
/// answers the GET of a path that ends in `end`.
async fn swept_while_deleted(w: &World, end: &'static str) {
    let elsewhere = AppContext {
        backend: w.ctx.backend(),
        cipher: Arc::clone(&w.ctx.cipher),
        ..ctx(&w._dir.path().join("elsewhere"))
    };
    let deleting = async move {
        let repo = elsewhere.resolve_repo("team/proj").await.unwrap().unwrap();
        repo::delete(&elsewhere, &repo, "team/proj").await.unwrap();
    };
    *w.gitlab.write().unwrap().meanwhile.lock().unwrap() = Some((end, Box::pin(deleting)));
    w.sweep().await;
    assert!(w.gitlab.read().unwrap().meanwhile.lock().unwrap().is_none());
}

#[tokio::test]
async fn a_repo_deleted_during_the_sweep_imports_no_merge_request() {
    let mut gitlab = with_mr(FakeMr::open(7, "feature", "first", "alice", T0));
    gitlab.mrs.push(FakeMr::open(8, "feature", "second", "alice", T1));
    let w = world(SyncDirection::Bidirectional, gitlab).await;

    swept_while_deleted(&w, "/merge_requests").await;

    assert!(w.local_mrs().await.is_empty());
    assert!(w.links().await.is_empty());

    repo::restore(&w.ctx, &w.repo).await.unwrap();
    w.sweep().await;
    w.sweep().await;
    assert_eq!(w.local_mrs().await.len(), 2);
}

#[tokio::test]
async fn a_repo_deleted_during_the_sweep_takes_no_change_of_a_merge_request() {
    for merged in [false, true] {
        let mut remote = FakeMr::open(7, "feature", "t", "bob", T0);
        match merged {
            true => merge(&mut remote),
            false => {
                remote.title = "renamed there".to_string();
                remote.updated_at = T1.to_string();
            }
        }
        let w = world(SyncDirection::Bidirectional, with_mr(remote)).await;
        let number = w.local_mr("t", "bob").await;
        w.link(number, 7).await;

        swept_while_deleted(&w, "/merge_requests/7").await;

        let local = &w.local_mrs().await[0];
        assert_eq!((local.title.as_str(), local.status), ("t", MrStatus::Open));

        repo::restore(&w.ctx, &w.repo).await.unwrap();
        w.sweep().await;
        let local = &w.local_mrs().await[0];
        match merged {
            true => assert_eq!(local.status, MrStatus::Merged),
            false => assert_eq!(local.title, "renamed there"),
        }
    }
}

#[tokio::test]
async fn a_repo_deleted_during_the_sweep_imports_no_comment() {
    let mut gitlab = with_mr(FakeMr::open(7, "feature", "t", "bob", T0));
    gitlab.notes.entry(7).or_default().push(FakeNote {
        id: 90,
        author: "alice".to_string(),
        body: "said there".to_string(),
    });
    let w = world(SyncDirection::Bidirectional, gitlab).await;
    let number = w.local_mr("t", "bob").await;
    w.link(number, 7).await;
    let comments = async || {
        merge_request::list_comments(&w.ctx, &w.repo, number)
            .await
            .unwrap()
            .len()
    };

    swept_while_deleted(&w, "/notes").await;

    assert_eq!(comments().await, 0);

    repo::restore(&w.ctx, &w.repo).await.unwrap();
    w.sweep().await;
    w.sweep().await;
    assert_eq!(comments().await, 1);
}

/// Without its link the next pass would import the same merge request again.
#[tokio::test]
async fn a_repo_archived_while_a_closed_mr_is_imported_gets_it_only_once() {
    let mut closed = FakeMr::open(7, "feature", "external title", "alice", T0);
    closed.state = "closed";
    let w = world(SyncDirection::Bidirectional, with_mr(closed)).await;
    let scratch = tempfile::tempdir().unwrap();
    let stored = Arc::new(AtomicBool::new(false));
    let mark = Arc::clone(&stored);
    let marking = Interrupted::new(
        Arc::clone(&w.ctx.backend),
        Before::PutUnder,
        format!("repos/{}/merges/", w.repo.uid),
        async move { mark.store(true, Ordering::SeqCst) },
    );
    let marked = AppContext {
        backend: Arc::new(marking),
        cipher: Arc::clone(&w.ctx.cipher),
        ..ctx(&scratch.path().join("marked"))
    };
    let (server, repo, archiving) = archived_meanwhile(&marked, &w.repo.uid, scratch.path(), move || {
        stored.load(Ordering::SeqCst)
    });

    engine::sync_repo_mirrors(&server, &repo, engine::SyncTrigger::Sweep)
        .await
        .unwrap();
    assert!(archiving.happened().await);
    assert_eq!(w.links().await.len(), 1);

    set_archived(&w.ctx, &w.repo, false).await;
    w.sweep().await;

    let local = w.local_mrs().await;
    assert_eq!(local.len(), 1);
    assert_eq!(local[0].status, MrStatus::Closed);
    assert_eq!(w.gitlab.read().unwrap().mrs[0].state, "closed");
}

/// Somebody else's merge request, under the number of one synced before. Its
/// branch isn't one of this repo's, so nothing links to it.
fn unrelated() -> FakeMr {
    FakeMr::open(7, "their-work", "somebody else's", "eve", T0)
}

impl World {
    /// Merge request 7 of the forge imported here, then edited and commented on.
    async fn imported_and_edited(&self) {
        self.sweep().await;
        let number = self.local_mrs().await[0].number;
        let (stored, etag) =
            merge_requests::get_merge_request(self.ctx.backend().as_ref(), &self.ctx.cipher, &self.repo.uid, number)
                .await
                .unwrap();
        let mut edited = stored.unwrap();
        edited.title = "edited here".to_string();
        edited.updated_at = "2030-01-01T00:00:00Z".to_string();
        let _ = merge_requests::put_merge_request(
            self.ctx.backend().as_ref(),
            &self.ctx.cipher,
            &self.repo.uid,
            &edited,
            etag.as_deref(),
        )
        .await
        .unwrap();
        self.add_local_comment(
            number,
            MrComment {
                author: "bob".to_string(),
                body: "said here".to_string(),
                created_at: T0.to_string(),
                ..Default::default()
            },
        )
        .await;
    }
}

fn assert_untouched(gitlab: &Shared) {
    let gl = gitlab.read().unwrap();
    let theirs = gl.mrs.iter().find(|mr| mr.iid == 7).unwrap();
    assert_eq!((theirs.title.as_str(), theirs.state), ("somebody else's", "opened"));
    assert!(
        !gl.notes.contains_key(&7),
        "somebody else's merge request was commented on"
    );
}

#[tokio::test]
async fn a_mirror_pointed_elsewhere_leaves_the_merge_request_of_that_number_alone() {
    let w = world(
        SyncDirection::Bidirectional,
        with_mr(FakeMr::open(7, "feature", "ours", "alice", T0)),
    )
    .await;
    w.imported_and_edited().await;
    let (other, theirs) = fake_gitlab(with_mr(unrelated())).await;

    w.point_at(&format!("{other}/acme/demo")).await;
    w.sweep().await;

    assert_untouched(&theirs);
    {
        // Open here and unknown there, so it is offered as a new one.
        let gl = theirs.read().unwrap();
        assert_eq!(gl.mrs.len(), 2);
        assert_eq!(gl.mrs[1].title, "edited here");
        assert_eq!(gl.notes[&8][0].body, "said here");
    }
    w.sweep().await;
    assert_eq!(theirs.read().unwrap().mrs.len(), 2, "offered twice");
    assert_eq!(w.remote_note_bodies(7), [""; 0], "the old remote was written to");
}

/// The first remote's project was deleted and made anew by then: its numbers
/// start over.
#[tokio::test]
async fn a_mirror_pointed_back_trusts_no_number_from_before() {
    let w = world(
        SyncDirection::Bidirectional,
        with_mr(FakeMr::open(7, "feature", "ours", "alice", T0)),
    )
    .await;
    w.imported_and_edited().await;
    let (other, _theirs) = fake_gitlab(FakeGitLab::default()).await;
    w.point_at(&format!("{other}/acme/demo")).await;
    w.gitlab.write().unwrap().mrs = vec![unrelated()];

    w.point_at(&w.mirror.remote_url).await;
    w.sweep().await;

    assert_untouched(&w.gitlab);
}

/// Both edits land while the first pass waits for the listing: what it was told
/// is of a remote the mirror left, although the URL reads the same.
#[tokio::test]
async fn a_pass_stops_when_the_mirror_was_pointed_elsewhere_and_back() {
    let w = world(
        SyncDirection::Bidirectional,
        with_mr(FakeMr::open(7, "feature", "ours", "alice", T0)),
    )
    .await;
    let ((ctx, repo), mirror) = (w.elsewhere(), w.mirror.clone());
    w.meanwhile("/merge_requests", async move {
        repoint(&ctx, &repo, &mirror.id, "http://127.0.0.1:1/acme/demo").await;
        let (mut back, etag) = domain::get(&ctx, &repo.uid, &mirror.id).await.unwrap().unwrap();
        back.remote_url = mirror.remote_url;
        back.token = mirror.token;
        let _ = domain::update(&ctx, &repo.uid, &back, &etag).await.unwrap();
    });

    w.sweep().await;
    assert!(w.local_mrs().await.is_empty(), "imported from a remote it had left");

    w.sweep().await;
    assert_eq!(w.local_mrs().await.len(), 1);
}

/// The pass has nothing to import, so only its bookkeeping is left to write.
#[tokio::test]
async fn a_pass_at_the_old_remote_leaves_no_cursor_nor_outcome_on_the_new_one() {
    let w = world(
        SyncDirection::Bidirectional,
        with_mr(FakeMr::open(7, "not-mirrored", "theirs", "alice", T1)),
    )
    .await;
    let ((ctx, repo), id) = (w.elsewhere(), w.mirror.id.clone());
    w.meanwhile("/merge_requests", async move {
        repoint(&ctx, &repo, &id, "http://127.0.0.1:1/acme/demo").await;
    });

    w.sweep().await;

    let stored = w.stored().await;
    assert_eq!(stored.mr_discovery_cursor, "");
    assert_eq!(
        stored.last_error, None,
        "the old remote's failure is shown on the new one"
    );
}

/// The link is there, the pass is about to add to it, and the next pass must not
/// find it.
#[tokio::test]
async fn a_link_written_late_for_the_old_remote_is_never_followed_on_the_new_one() {
    let mut old = with_mr(FakeMr::open(7, "feature", "ours", "alice", T0));
    old.notes.insert(
        7,
        vec![FakeNote {
            id: 1,
            author: "alice".to_string(),
            body: "said there".to_string(),
        }],
    );
    let w = world(SyncDirection::Bidirectional, old).await;
    let (other, theirs) = fake_gitlab(with_mr(unrelated())).await;
    let ((ctx, repo), id) = (w.elsewhere(), w.mirror.id.clone());
    w.meanwhile("/merge_requests/7", async move {
        repoint(&ctx, &repo, &id, &format!("{other}/acme/demo")).await;
    });

    w.imported_and_edited().await;
    w.sweep().await;

    assert_untouched(&theirs);
    assert_eq!(theirs.read().unwrap().mrs.len(), 2);
}
