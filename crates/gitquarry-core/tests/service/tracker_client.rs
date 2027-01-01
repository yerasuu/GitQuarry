use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use gitquarry_core::app::TrackerLink;
use gitquarry_core::auth::entities::User;
use gitquarry_core::tracker_client::{self, TrackerRefusal};
use gitquarry_test_support::module_process::free_port;
use gitquarry_wire::Uid;
use gitquarry_wire::ipc::INTERNAL_TOKEN_HEADER;
use gitquarry_wire::tracker::{IssueViewRequest, TimeQuery, VIEWER_PARAM, Viewer};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const TOKEN: &str = "s3cret-internal-token";

struct Hit {
    target: String,
    token: Option<String>,
    body: String,
}

#[derive(Clone)]
struct Fake {
    status: StatusCode,
    body: &'static str,
    seen: Arc<Mutex<Vec<Hit>>>,
}

async fn answer(State(fake): State<Fake>, uri: Uri, headers: HeaderMap, body: String) -> Response {
    let token = headers
        .get(INTERNAL_TOKEN_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    fake.seen.lock().unwrap().push(Hit {
        target: uri.to_string(),
        token,
        body,
    });
    (fake.status, [("content-type", "application/json")], fake.body).into_response()
}

/// A tracker that answers every request with `status` and `body`, recording
/// each request target and the token it carried.
async fn tracker_answering(status: StatusCode, body: &'static str) -> (TrackerLink, Fake) {
    let fake = Fake {
        status,
        body,
        seen: Arc::default(),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(answer).with_state(fake.clone());
    tokio::spawn(async move { axum::serve(listener, app).await });
    (link(format!("http://{addr}")), fake)
}

fn link(base_url: String) -> TrackerLink {
    TrackerLink {
        base_url,
        internal_token: TOKEN.to_string(),
        http: gitquarry_wire::ipc::loopback_client().unwrap(),
    }
}

fn ann() -> User {
    User {
        username: "ann".to_string(),
        ..User::default()
    }
}

fn uid() -> Uid {
    Uid::from("abc123".to_string())
}

fn last_target(fake: &Fake) -> String {
    fake.seen.lock().unwrap().last().unwrap().target.clone()
}

#[tokio::test]
async fn a_request_carries_the_internal_token_and_the_repo_uid() {
    let (tracker, fake) = tracker_answering(StatusCode::OK, "[]").await;
    let ids = tracker_client::issue_state_ids(&tracker, &uid()).await.unwrap();
    assert!(ids.is_empty());
    let seen = fake.seen.lock().unwrap();
    assert_eq!(seen[0].target, "/_internal/issues/state-ids?uid=abc123");
    assert_eq!(seen[0].token.as_deref(), Some(TOKEN));
}

#[tokio::test]
async fn a_base_url_with_a_trailing_slash_does_not_double_it() {
    let (mut tracker, fake) = tracker_answering(StatusCode::OK, "[]").await;
    tracker.base_url.push('/');
    tracker_client::list_milestones(&tracker, &uid(), &Viewer::public())
        .await
        .unwrap();
    assert_eq!(last_target(&fake), "/_internal/milestones?uid=abc123&viewer=%7B%7D");
}

#[tokio::test]
async fn query_values_are_encoded_as_one_value_each() {
    let (tracker, fake) = tracker_answering(StatusCode::OK, "[]").await;
    tracker_client::search_issues(&tracker, &uid(), &Viewer::public(), "a&uid=evil#x y", 10)
        .await
        .unwrap();
    let target = last_target(&fake);
    assert!(
        target.starts_with("/_internal/issues?uid=abc123&viewer=%7B%7D&q="),
        "{target}"
    );
    assert!(!target.contains('#') && !target.contains(' '), "{target}");
    assert_eq!(target.matches("uid=").count(), 1, "{target}");
    assert!(target.contains("q=a%26uid%3Devil%23x+y"), "{target}");
}

#[tokio::test]
async fn a_narrowed_issue_list_asks_tracker_for_only_those_issues() {
    let (tracker, fake) = tracker_answering(StatusCode::OK, "[]").await;
    tracker_client::issues_in_milestone(&tracker, &uid(), &Viewer::public(), 4)
        .await
        .unwrap();
    assert_eq!(
        last_target(&fake),
        "/_internal/issues?uid=abc123&viewer=%7B%7D&milestone=4&brief=1"
    );
    tracker_client::existing_issues(&tracker, &uid(), &Viewer::public(), &[4, 7])
        .await
        .unwrap();
    assert_eq!(
        last_target(&fake),
        "/_internal/issues?uid=abc123&viewer=%7B%7D&numbers=4%2C7&brief=1"
    );
    tracker_client::search_issues(&tracker, &uid(), &Viewer::public(), "a&limit=9", 10)
        .await
        .unwrap();
    assert_eq!(
        last_target(&fake),
        "/_internal/issues?uid=abc123&viewer=%7B%7D&q=a%26limit%3D9&limit=10&brief=1"
    );
}

/// The ids in use decide whether a state or a field may be removed, which has
/// to count the issues that whoever removes it can't see.
#[tokio::test]
async fn every_call_says_who_asks_but_the_ones_that_count_ids_in_use() {
    let (tracker, fake) = tracker_answering(StatusCode::NOT_FOUND, "").await;
    let (t, u) = (&tracker, uid());
    let developer = Viewer::account(Uid::from("dev1".to_string()), true);
    let _ = tracker_client::get_issue(t, &u, &developer, 1).await;
    let _ = tracker_client::issue_relations(t, &u, &developer, 1).await;
    let _ = tracker_client::issue_view(t, &u, &developer, &IssueViewRequest::default()).await;
    let _ = tracker_client::issues_by_number(t, &u, &developer, &[1]).await;
    let _ = tracker_client::search_issues(t, &u, &developer, "x", 5).await;
    let _ = tracker_client::list_milestones(t, &u, &developer).await;
    let _ = tracker_client::get_board(t, &u, &developer).await;
    let _ = tracker_client::close_issue(t, &u, &developer, 1, "ann").await;
    let _ = tracker_client::issue_state_ids(t, &u).await;
    let _ = tracker_client::issue_field_ids(t, &u).await;

    let seen = fake.seen.lock().unwrap();
    assert_eq!(seen.len(), 10);
    let (calls, counts) = seen.split_at(8);
    for hit in calls {
        let url = reqwest::Url::parse(&format!("http://tracker{}", hit.target)).unwrap();
        let sent: Vec<Viewer> = url
            .query_pairs()
            .filter(|(key, _)| key == VIEWER_PARAM)
            .map(|(_, json)| serde_json::from_str(&json).unwrap())
            .collect();
        assert_eq!(sent, std::slice::from_ref(&developer), "{}", hit.target);
    }
    for hit in counts {
        assert!(!hit.target.contains("viewer"), "{}", hit.target);
    }
}

#[tokio::test]
async fn a_uid_with_separators_stays_in_its_query_value() {
    let (tracker, fake) = tracker_answering(StatusCode::OK, "[]").await;
    let hostile = Uid::from("x&uid=other/../y".to_string());
    tracker_client::issue_state_ids(&tracker, &hostile).await.unwrap();
    assert_eq!(
        last_target(&fake),
        "/_internal/issues/state-ids?uid=x%26uid%3Dother%2F..%2Fy"
    );
}

#[tokio::test]
async fn a_comment_id_is_one_percent_encoded_path_segment() {
    let (tracker, fake) = tracker_answering(StatusCode::OK, "").await;
    for (id, encoded) in [
        ("a/b", "a%2Fb"),
        ("100%", "100%25"),
        ("two words", "two%20words"),
        ("ñandú", "%C3%B1and%C3%BA"),
        ("a?b#c", "a%3Fb%23c"),
    ] {
        tracker_client::delete_issue_comment(&tracker, &uid(), &Viewer::public(), 7, id, &ann(), false)
            .await
            .unwrap();
        assert_eq!(
            last_target(&fake),
            format!("/_internal/issues/7/comments/{encoded}/delete?uid=abc123&viewer=%7B%7D")
        );
    }
}

#[tokio::test]
async fn dot_segments_in_a_comment_id_cannot_climb_out_of_the_comments_path() {
    let (tracker, fake) = tracker_answering(StatusCode::OK, "").await;
    for id in [".", "..", "../../board"] {
        tracker_client::delete_issue_comment(&tracker, &uid(), &Viewer::public(), 7, id, &ann(), false)
            .await
            .unwrap();
        let target = last_target(&fake);
        let path = target.split('?').next().unwrap();
        assert!(path.starts_with("/_internal/issues/7/comments/"), "{id}: {target}");
        assert!(path.ends_with("/delete"), "{id}: {target}");
        assert!(!path.contains("/board"), "{id}: {target}");
    }
}

#[tokio::test]
async fn a_404_on_a_lookup_is_none_not_an_error() {
    let (tracker, _) = tracker_answering(StatusCode::NOT_FOUND, "{\"error\":\"no such issue\"}").await;
    assert!(
        tracker_client::get_issue(&tracker, &uid(), &Viewer::public(), 9)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        tracker_client::issue_relations(&tracker, &uid(), &Viewer::public(), 9)
            .await
            .unwrap()
            .is_none()
    );
}

/// A 404 on a listing is a tracker without the route, not a repo without
/// issues (#795).
#[tokio::test]
async fn a_404_on_an_issue_listing_is_an_error_not_an_empty_list() {
    let (tracker, _) = tracker_answering(StatusCode::NOT_FOUND, "").await;
    let err = tracker_client::issue_view(&tracker, &uid(), &Viewer::public(), &IssueViewRequest::default())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("404"), "{err}");
    let err = tracker_client::issues_by_number(&tracker, &uid(), &Viewer::public(), &[1])
        .await
        .unwrap_err();
    assert!(err.to_string().contains("404"), "{err}");
}

#[tokio::test]
async fn a_404_on_a_write_is_a_refusal() {
    let (tracker, _) = tracker_answering(StatusCode::NOT_FOUND, "{\"error\":\"no such issue\"}").await;
    let err = tracker_client::reopen_issue(&tracker, &uid(), &Viewer::public(), 9, "ann")
        .await
        .unwrap_err();
    let refusal = err.downcast_ref::<TrackerRefusal>().unwrap();
    assert_eq!(refusal.status, StatusCode::NOT_FOUND);
    assert_eq!(refusal.message, "no such issue");
}

#[tokio::test]
async fn a_409_with_a_typed_body_is_a_refusal_carrying_its_message() {
    let (tracker, _) = tracker_answering(StatusCode::CONFLICT, "{\"error\":\"edit_conflict\"}").await;
    let err = tracker_client::close_issue(&tracker, &uid(), &Viewer::public(), 3, "ann")
        .await
        .unwrap_err();
    let refusal = err.downcast_ref::<TrackerRefusal>().unwrap();
    assert_eq!(refusal.status, StatusCode::CONFLICT);
    assert_eq!(refusal.to_string(), "edit_conflict");
}

#[tokio::test]
async fn a_4xx_with_an_unparsable_body_is_a_refusal_naming_only_the_status() {
    let (tracker, _) = tracker_answering(StatusCode::FORBIDDEN, "<html>proxy says no</html>").await;
    let err = tracker_client::close_milestone(&tracker, &uid(), &Viewer::public(), 1)
        .await
        .unwrap_err();
    let refusal = err.downcast_ref::<TrackerRefusal>().unwrap();
    assert_eq!(refusal.status, StatusCode::FORBIDDEN);
    assert!(refusal.message.contains("403"), "{}", refusal.message);
    assert!(!refusal.message.contains("proxy"), "{}", refusal.message);
}

#[tokio::test]
async fn a_5xx_is_a_plain_error_not_a_refusal() {
    let (tracker, _) = tracker_answering(StatusCode::INTERNAL_SERVER_ERROR, "{\"error\":\"disk exploded\"}").await;
    let err = tracker_client::get_board(&tracker, &uid(), &Viewer::public())
        .await
        .unwrap_err();
    assert!(err.downcast_ref::<TrackerRefusal>().is_none());
    assert!(err.to_string().contains("500"), "{err}");
}

#[tokio::test]
async fn a_5xx_with_an_unparsable_body_neither_echoes_it_nor_the_token() {
    let (tracker, _) = tracker_answering(StatusCode::BAD_GATEWAY, "<html>upstream leaked stuff</html>").await;
    let err = tracker_client::add_issue_comment(&tracker, &uid(), &Viewer::public(), 1, &ann(), "hi", false)
        .await
        .unwrap_err();
    assert!(err.downcast_ref::<TrackerRefusal>().is_none());
    let text = format!("{err:#}");
    assert!(text.contains("502"), "{text}");
    assert!(!text.contains("leaked") && !text.contains(TOKEN), "{text}");
}

#[tokio::test]
async fn a_success_body_that_is_not_json_is_an_error() {
    let (tracker, _) = tracker_answering(StatusCode::OK, "not json").await;
    let err = tracker_client::get_issue(&tracker, &uid(), &Viewer::public(), 1)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("wasn't valid JSON"), "{err}");
    assert!(!format!("{err:#}").contains(TOKEN));
}

#[tokio::test]
async fn a_boolean_write_returns_what_tracker_answers() {
    let (tracker, fake) = tracker_answering(StatusCode::OK, "false").await;
    assert!(
        !tracker_client::transition_issue(&tracker, &uid(), &Viewer::public(), 4, "ann", "done")
            .await
            .unwrap()
    );
    assert_eq!(
        last_target(&fake),
        "/_internal/issues/4/transition?uid=abc123&viewer=%7B%7D"
    );
    let sent: serde_json::Value = serde_json::from_str(&fake.seen.lock().unwrap().last().unwrap().body).unwrap();
    assert_eq!(sent, serde_json::json!({"actor": "ann", "state": "done"}));
}

#[tokio::test]
async fn a_connection_refused_error_does_not_carry_the_token() {
    let tracker = link(format!("http://127.0.0.1:{}", free_port()));
    let err = tracker_client::list_milestones(&tracker, &uid(), &Viewer::public())
        .await
        .unwrap_err();
    assert!(err.downcast_ref::<TrackerRefusal>().is_none());
    assert!(err.to_string().contains("couldn't reach gitquarry-tracker"), "{err}");
    assert!(!format!("{err:#}").contains(TOKEN));
}

#[tokio::test]
async fn a_tracker_that_never_answers_times_out() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(|| async {
        tokio::time::sleep(Duration::from_secs(30)).await;
        StatusCode::OK
    });
    tokio::spawn(async move { axum::serve(listener, app).await });
    let mut tracker = link(format!("http://{addr}"));
    tracker.http = reqwest::Client::builder()
        .timeout(Duration::from_millis(200))
        .build()
        .unwrap();
    let err = tracker_client::get_board(&tracker, &uid(), &Viewer::public())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("couldn't reach gitquarry-tracker"), "{err}");
    assert!(err.chain().any(|c| c.to_string().contains("timed out")), "{err:#}");
}

#[tokio::test]
async fn an_unusable_base_url_fails_before_any_request() {
    let tracker = link("not a url".to_string());
    let err = tracker_client::issue_state_ids(&tracker, &uid()).await.unwrap_err();
    assert!(err.to_string().contains("isn't a valid URL"), "{err}");
    let tracker = link("mailto:ops@example.com".to_string());
    let err = tracker_client::issue_state_ids(&tracker, &uid()).await.unwrap_err();
    assert!(err.to_string().contains("can't carry a path"), "{err}");
}

#[tokio::test]
async fn a_404_on_an_issues_thread_is_an_issue_that_is_not_there() {
    let (tracker, _) = tracker_answering(StatusCode::NOT_FOUND, "").await;
    let (t, u, viewer) = (&tracker, uid(), Viewer::public());
    assert!(
        tracker_client::list_issue_comments(t, &u, &viewer, 1)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        tracker_client::list_issue_events(t, &u, &viewer, 1, &TimeQuery::default())
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn a_404_on_any_other_listing_is_an_error_too() {
    let (tracker, _) = tracker_answering(StatusCode::NOT_FOUND, "").await;
    let (t, u) = (&tracker, uid());
    for (listing, err) in [
        (
            "milestone issues",
            tracker_client::issues_in_milestone(t, &u, &Viewer::public(), 1)
                .await
                .err(),
        ),
        (
            "search",
            tracker_client::search_issues(t, &u, &Viewer::public(), "q", 5)
                .await
                .err(),
        ),
        ("state ids", tracker_client::issue_state_ids(t, &u).await.err()),
        ("field ids", tracker_client::issue_field_ids(t, &u).await.err()),
        (
            "mentions",
            tracker_client::merge_request_mentions(t, &u, &Viewer::public(), 1)
                .await
                .err(),
        ),
        ("board", tracker_client::get_board(t, &u, &Viewer::public()).await.err()),
        (
            "milestones",
            tracker_client::list_milestones(t, &u, &Viewer::public()).await.err(),
        ),
        (
            "reconciled",
            tracker_client::list_milestones_reconciled(t, &u, &Viewer::public())
                .await
                .err(),
        ),
    ] {
        let err = err.unwrap_or_else(|| panic!("{listing}: a 404 read as empty"));
        assert!(err.to_string().contains("404"), "{listing}: {err}");
    }
}
