//! Taking the mark off an issue publishes what whoever did it had been shown, and
//! nothing that came in between, however the writes fall.

use crate::web_confidential::{Answer, HIDDEN, Repos, call, developer, repos};
use axum::http::StatusCode;
use futures::future::join_all;
use gitquarry_tracker::state::TrackerState;
use gitquarry_tracker::storage::issues::{get_issue_unfiltered, issues_collection};
use gitquarry_wire::Uid;
use gitquarry_wire::tracker::{QUESTIONS_PARAM, RepoReader, Viewer};
use s3db::{Backend, Cas};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

const OLD: &str = "what was confirmed";
const NEW: &str = "what nobody confirmed";

/// One write of a key, stopped before it reaches the store.
#[derive(Debug, Default, Clone)]
struct Hold {
    reached: Arc<Notify>,
    go: Arc<Notify>,
}

/// Stops the next writes of `key`, one for each of `holds`.
#[derive(Debug)]
struct Holding {
    inner: Arc<dyn Backend>,
    key: String,
    holds: Mutex<Vec<Hold>>,
}

impl Holding {
    fn hold(&self) -> Hold {
        let hold = Hold::default();
        self.holds.lock().unwrap().push(hold.clone());
        hold
    }
}

#[async_trait::async_trait]
impl Backend for Holding {
    async fn get(&self, key: &str) -> anyhow::Result<(Vec<u8>, Option<String>)> {
        self.inner.get(key).await
    }
    async fn put_cas(&self, key: &str, body: Vec<u8>, expected_etag: Option<&str>) -> anyhow::Result<Cas> {
        let hold = if key == self.key {
            self.holds.lock().unwrap().pop()
        } else {
            None
        };
        if let Some(hold) = hold {
            hold.reached.notify_one();
            hold.go.notified().await;
        }
        self.inner.put_cas(key, body, expected_etag).await
    }
    async fn delete(&self, key: &str) -> anyhow::Result<s3db::DeleteOutcome> {
        self.inner.delete(key).await
    }
    async fn delete_cas(&self, key: &str, expected_etag: &str) -> anyhow::Result<Cas> {
        self.inner.delete_cas(key, expected_etag).await
    }
    async fn delete_many(&self, keys: &[String]) -> anyhow::Result<s3db::DeleteOutcome> {
        self.inner.delete_many(keys).await
    }
    async fn list_prefix(&self, prefix: &str) -> anyhow::Result<Vec<(String, u64)>> {
        self.inner.list_prefix(prefix).await
    }
    async fn put_stream(&self, key: &str, source: &Path) -> anyhow::Result<()> {
        self.inner.put_stream(key, source).await
    }
    async fn get_stream(&self, key: &str, dest: &Path) -> anyhow::Result<()> {
        self.inner.get_stream(key, dest).await
    }
    async fn get_range(&self, key: &str, offset: u64, len: u64) -> anyhow::Result<Vec<u8>> {
        self.inner.get_range(key, offset, len).await
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

struct Setup {
    r: Repos,
    held: Arc<Holding>,
    /// Over `held`.
    state: Arc<TrackerState>,
    dev: Viewer,
    bob: Uid,
}

impl Setup {
    /// [`HIDDEN`] with a comment of `dev`'s and a question to `bob`, both [`OLD`].
    async fn new() -> Self {
        let r = repos().await;
        let held = Arc::new(Holding {
            inner: Arc::clone(&r.state.backend),
            key: issues_collection(&r.with.uid).key(&HIDDEN.to_string()).unwrap(),
            holds: Mutex::default(),
        });
        let state = Arc::new(TrackerState {
            backend: Arc::clone(&held) as Arc<dyn Backend>,
            ..r.state.as_ref().clone()
        });
        let bob = Uid::new();
        let reader = RepoReader {
            viewer: Viewer::account(bob.clone(), true),
            holds_role: true,
        };
        r.fake.readers.lock().unwrap().insert("bob".to_string(), reader);
        let setup = Setup {
            r,
            held,
            state,
            dev: developer(),
            bob,
        };
        for write in [setup.comment(OLD), setup.question(OLD)] {
            let answer = setup.post(&write).await;
            assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
        }
        setup
    }

    async fn post(&self, (route, body): &(String, Value)) -> Answer {
        let route = format!("issues/{HIDDEN}/{route}");
        call(&self.state, &self.r.with, &route, Some(&self.dev), Some(body)).await
    }

    async fn get(&self, route: &str, viewer: &Viewer) -> Answer {
        let route = format!("issues/{HIDDEN}{route}");
        call(&self.state, &self.r.with, &route, Some(viewer), None).await
    }

    fn actor(&self, username: &str) -> Value {
        let uid = if username == "bob" {
            &self.bob
        } else {
            self.dev.uid().unwrap()
        };
        json!({ "username": username, "uid": uid, "is_moderator": true })
    }

    fn says(&self, text: &str) -> Value {
        json!({ "actor": "dev", "actor_uid": self.dev.uid(), "body": text, "is_moderator": true })
    }

    fn comment(&self, text: &str) -> (String, Value) {
        ("comments".to_string(), self.says(text))
    }

    fn question(&self, text: &str) -> (String, Value) {
        let body = json!({ "actor": self.actor("dev"), "to": "bob", "body": text });
        ("questions".to_string(), body)
    }

    /// Every write that puts [`NEW`] in the thread.
    async fn writes(&self) -> Vec<(String, Value)> {
        let id = async |route: &str| {
            let listed = self.get(route, &self.dev).await.json();
            let of = |item: &&Value| item["body"] == OLD;
            let item = listed.as_array().unwrap().iter().find(of).unwrap().clone();
            item["id"].as_str().unwrap().to_string()
        };
        let (comment, question) = (id("/comments").await, id(&questions()).await);
        let answer = json!({ "actor": self.actor("bob"), "body": NEW });
        vec![
            self.comment(NEW),
            (format!("comments/{comment}/edit"), self.says(NEW)),
            self.question(NEW),
            (format!("questions/{question}/answer"), answer),
        ]
    }

    async fn version(&self) -> String {
        let issue = self.get("", &self.dev).await.json();
        issue["version"].as_str().unwrap().to_string()
    }

    async fn publish(&self, confirmed: Option<&str>) -> Answer {
        let body = json!({
            "actor": "dev", "change": { "op": "set_confidential", "value": false }, "confirmed_version": confirmed,
        });
        self.post(&("change".to_string(), body)).await
    }

    /// The same by an edit of the whole issue.
    async fn publish_by_edit(&self, confirmed: Option<&str>) -> Answer {
        let edit = self.edit("renamed", confirmed, Some(false)).await;
        self.post(&("edit".to_string(), edit)).await
    }

    async fn edit(&self, title: &str, version: Option<&str>, confidential: Option<bool>) -> Value {
        let of = self.get("", &self.dev).await.json();
        json!({
            "actor": "dev", "title": title, "body": of["body"], "labels_csv": "", "assignees_csv": "",
            "milestone": null, "expected_version": version, "confidential": confidential,
        })
    }

    async fn is_confidential(&self) -> bool {
        let (issue, _etag) = get_issue_unfiltered(
            self.state.backend.as_ref(),
            &self.state.cipher,
            &self.r.with.uid,
            HIDDEN,
        )
        .await
        .unwrap();
        issue.unwrap().confidential
    }

    /// The comments and questions as `viewer` reads them.
    async fn thread(&self, viewer: &Viewer) -> String {
        let (comments, questions) = (
            self.get("/comments", viewer).await,
            self.get(&questions(), viewer).await,
        );
        assert_eq!(comments.status, StatusCode::OK, "{}", comments.body);
        assert_eq!(questions.status, StatusCode::OK, "{}", questions.body);
        let of_repo = call(&self.state, &self.r.with, &questions()[1..], Some(viewer), None).await;
        assert_eq!(of_repo.status, StatusCode::OK, "{}", of_repo.body);
        assert_eq!(of_repo.body.contains(NEW), questions.body.contains(NEW));
        format!("{}{}", comments.body, questions.body)
    }
}

fn questions() -> String {
    let mut url = reqwest::Url::parse("http://tracker/questions").unwrap();
    url.query_pairs_mut().append_pair(QUESTIONS_PARAM, "{}");
    format!("/questions?{}", url.query().unwrap())
}

fn assert_conflict(answer: &Answer, what: &str) {
    assert_eq!(answer.status, StatusCode::CONFLICT, "{what}: {}", answer.body);
    assert_eq!(answer.json()["code"], "edit_conflict", "{what}: {}", answer.body);
}

const WRITES: usize = 4;

#[tokio::test]
async fn what_comes_after_the_confirmation_was_shown_is_not_published() {
    for case in 0..=WRITES {
        let s = Setup::new().await;
        let shown = s.version().await;
        let write = match s.writes().await.into_iter().nth(case) {
            Some(write) => write,
            None => ("edit".to_string(), s.edit(NEW, Some(&shown), None).await),
        };
        let written = s.post(&write).await;
        assert_eq!(written.status, StatusCode::OK, "{}: {}", write.0, written.body);

        assert_conflict(&s.publish(Some(&shown)).await, &write.0);
        assert_conflict(&s.publish_by_edit(Some(&shown)).await, &write.0);
        assert!(s.is_confidential().await, "{}", write.0);
        let now = s.version().await;
        let published = s.publish(Some(&now)).await;
        assert_eq!(published.body, "true", "{}", write.0);
        if case < WRITES {
            assert!(s.thread(&Viewer::public()).await.contains(NEW), "{}", write.0);
        }
    }
}

#[tokio::test]
async fn nothing_is_published_that_nobody_says_to_have_seen() {
    let s = Setup::new().await;
    for answer in [s.publish(None).await, s.publish_by_edit(None).await] {
        assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{}", answer.body);
    }
    // What an assignee is given covers no thread, and they publish nothing anyway.
    let theirs = s.get("", &s.r.reader).await.json()["version"].clone();
    assert_conflict(&s.publish(theirs.as_str()).await, "the version of a reader");
    assert!(s.is_confidential().await);
    let shown = s.version().await;
    assert_eq!(s.publish_by_edit(Some(&shown)).await.body, "true");
    assert!(!s.is_confidential().await);
}

#[tokio::test]
async fn a_comment_does_not_refuse_an_edit_that_publishes_nothing() {
    let s = Setup::new().await;
    let shown = s.version().await;
    assert_eq!(s.post(&s.comment(NEW)).await.status, StatusCode::OK);
    let edit = s.edit("renamed", Some(&shown), None).await;
    let edited = s.post(&("edit".to_string(), edit.clone())).await;
    assert_eq!(edited.body, "true");
    assert_conflict(&s.post(&("edit".to_string(), edit)).await, "a stale edit");
}

/// The publication has read the thread and not yet written the issue.
#[tokio::test]
async fn a_write_in_the_thread_stops_a_publication_already_decided() {
    for case in 0..WRITES {
        let s = Setup::new().await;
        let write = s.writes().await.remove(case);
        let shown = s.version().await;
        let publication = s.held.hold();
        let (published, ()) = tokio::join!(s.publish(Some(&shown)), async {
            publication.reached.notified().await;
            let written = s.post(&write).await;
            assert_eq!(written.status, StatusCode::OK, "{}: {}", write.0, written.body);
            publication.go.notify_one();
        });
        assert_eq!(published.body, "false", "{}", write.0);
        assert!(s.is_confidential().await, "{}", write.0);
        assert!(s.thread(&s.dev).await.contains(NEW), "{}", write.0);
    }
}

/// As above, but the publication ends before the writer gets any further than
/// storing its entry.
#[tokio::test]
async fn an_entry_that_a_publication_missed_is_told_to_nobody_and_taken_back() {
    for case in 0..WRITES {
        let s = Setup::new().await;
        let write = s.writes().await.remove(case);
        let shown = s.version().await;
        let publication = s.held.hold();
        let (published, written) = tokio::join!(s.publish(Some(&shown)), async {
            publication.reached.notified().await;
            let writer = s.held.hold();
            let (written, ()) = tokio::join!(s.post(&write), async {
                writer.reached.notified().await;
                publication.go.notify_one();
                while s.is_confidential().await {
                    tokio::task::yield_now().await;
                }
                let public = s.thread(&Viewer::public()).await;
                assert!(!public.contains(NEW), "{}: {public}", write.0);
                writer.go.notify_one();
            });
            written
        });
        assert_eq!(published.body, "true", "{}", write.0);
        assert_conflict(&written, &write.0);
        for viewer in [&Viewer::public(), &s.dev] {
            let thread = s.thread(viewer).await;
            assert!(!thread.contains(NEW), "{}: {thread}", write.0);
            assert_eq!(thread.matches(OLD).count(), 2, "{}: {thread}", write.0);
        }
        let again = s.post(&write).await;
        assert_eq!(again.status, StatusCode::OK, "{}: {}", write.0, again.body);
        assert!(s.thread(&Viewer::public()).await.contains(NEW), "{}", write.0);
    }
}

#[tokio::test]
async fn what_a_dead_writer_left_waits_for_somebody_to_confirm_it() {
    let s = Setup::new().await;
    let shown = s.version().await;
    let publication = s.held.hold();
    let (published, ()) = tokio::join!(s.publish(Some(&shown)), async {
        publication.reached.notified().await;
        let writer = s.held.hold();
        let comment = s.comment(NEW);
        tokio::select! {
            written = s.post(&comment) => panic!("it got through: {}", written.body),
            () = writer.reached.notified() => {}
        }
        publication.go.notify_one();
    });
    assert_eq!(published.body, "true");
    assert!(!s.thread(&Viewer::public()).await.contains(NEW));
    assert!(s.thread(&s.dev).await.contains(NEW));

    let mark = json!({ "actor": "dev", "change": { "op": "set_confidential", "value": true } });
    assert_eq!(s.post(&("change".to_string(), mark)).await.body, "true");
    let shown = s.version().await;
    assert_eq!(s.publish(Some(&shown)).await.body, "true");
    assert!(s.thread(&Viewer::public()).await.contains(NEW));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn writers_and_a_publisher_at_once_keep_exactly_what_they_are_told_was_kept() {
    for round in 0..4 {
        let s = Setup::new().await;
        let texts: Vec<String> = (0..8).map(|n| format!("text {n}.")).collect();
        let writes: Vec<_> = texts.iter().map(|text| s.comment(text)).collect();
        let (written, ()) = tokio::join!(join_all(writes.iter().map(|write| s.post(write))), async {
            loop {
                let shown = s.version().await;
                if s.publish(Some(&shown)).await.body == "true" {
                    break;
                }
            }
        });
        let public = s.thread(&Viewer::public()).await;
        for (text, answer) in texts.iter().zip(&written) {
            if answer.status != StatusCode::OK {
                assert_conflict(answer, text);
            }
            let kept = usize::from(answer.status == StatusCode::OK);
            assert_eq!(public.matches(text.as_str()).count(), kept, "round {round}: {text}");
        }
    }
}
