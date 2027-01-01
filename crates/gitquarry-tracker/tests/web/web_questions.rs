//! The questions of a confidential issue on the loopback routes: for a viewer who
//! may not see it, every answer is the one of a repo that never had it.

use crate::web_confidential::{HIDDEN, Repos, call, developer, repos};
use axum::http::StatusCode;
use gitquarry_tracker::state::TrackerTarget;
use gitquarry_wire::Uid;
use gitquarry_wire::tracker::{MAX_QUESTION_BYTES, QUESTIONS_PARAM, QuestionDto, QuestionStateDto, RepoReader, Viewer};
use serde_json::{Value, json};

const SECRET: &str = "zanahoria question";

fn actor(username: &str, uid: &Uid, is_moderator: bool) -> Value {
    json!({ "username": username, "uid": uid, "is_moderator": is_moderator })
}

fn listing(route: &str, query: &Value) -> String {
    let mut url = reqwest::Url::parse("http://tracker/").unwrap();
    url.query_pairs_mut().append_pair(QUESTIONS_PARAM, &query.to_string());
    format!("{route}?{}", url.query().unwrap())
}

/// `issue`'s first question, put to `bob` by a developer who sees it.
async fn asked(r: &Repos, target: &TrackerTarget, issue: u64, bob: &Uid) -> QuestionDto {
    let reader = RepoReader {
        viewer: Viewer::account(bob.clone(), true),
        holds_role: true,
    };
    r.fake.readers.lock().unwrap().insert("bob".to_string(), reader);
    let body = json!({ "actor": actor("dev", &Uid::new(), true), "to": "bob", "body": SECRET });
    let route = format!("issues/{issue}/questions");
    let answer = call(&r.state, target, &route, Some(&developer()), Some(&body)).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    serde_json::from_value(answer.json()).unwrap()
}

#[tokio::test]
async fn a_question_on_a_hidden_issue_is_as_unreachable_as_one_never_asked() {
    let r = repos().await;
    let bob = Uid::new();
    let question = asked(&r, &r.with, HIDDEN, &bob).await;
    let id = &question.id;
    let reads = [
        format!("issues/{HIDDEN}/questions"),
        listing(&format!("issues/{HIDDEN}/questions"), &json!({ "is_moderator": true })),
        "questions".to_string(),
        listing("questions", &json!({ "to": bob, "state": "open" })),
        listing("questions", &json!({ "is_moderator": true })),
    ];
    let mut writes = Vec::new();
    // Bob was asked and is a moderator as far as core said: the viewer decides.
    for (who, is_moderator) in [(&bob, false), (&bob, true), (&Uid::new(), true)] {
        let by = actor("bob", who, is_moderator);
        for (route, body) in [
            (
                "questions".to_string(),
                json!({ "actor": by, "to": "bob", "body": "hi" }),
            ),
            (
                "questions".to_string(),
                json!({ "actor": by, "to": "nobody", "body": "hi" }),
            ),
            ("questions".to_string(), json!({ "actor": by, "to": "bob", "body": "" })),
            (format!("questions/{id}/answer"), json!({ "actor": by, "body": "hi" })),
            (format!("questions/{id}/withdraw"), json!({ "actor": by })),
            (format!("questions/{id}/reassign"), json!({ "actor": by, "to": "bob" })),
            (
                "questions/made-up/answer".to_string(),
                json!({ "actor": by, "body": "hi" }),
            ),
        ] {
            writes.push((format!("issues/{HIDDEN}/{route}"), body));
        }
    }

    // The last one is bob, who was asked and has lost access since.
    let lost = Viewer::account(bob.clone(), false);
    for viewer in [None, Some(&Viewer::public()), Some(&lost)] {
        for route in &reads {
            let with = call(&r.state, &r.with, route, viewer, None).await;
            let without = call(&r.state, &r.without, route, viewer, None).await;
            assert_eq!(with.comparable(), without.comparable(), "{route} for {viewer:?}");
            assert!(!with.body.contains(SECRET), "{route}: {}", with.body);
        }
        for (route, body) in &writes {
            let with = call(&r.state, &r.with, route, viewer, Some(body)).await;
            let without = call(&r.state, &r.without, route, viewer, Some(body)).await;
            assert_eq!(with.comparable(), without.comparable(), "{route} {body} for {viewer:?}");
            let expected = if body["body"] == "" {
                StatusCode::BAD_REQUEST
            } else {
                StatusCode::NOT_FOUND
            };
            assert_eq!(with.status, expected, "{route} {body}: {}", with.body);
        }
    }

    let after = call(&r.state, &r.with, &reads[0], Some(&r.reader), None).await;
    let after: Vec<QuestionDto> = serde_json::from_value(after.json()).unwrap();
    assert_eq!(after, [question]);
}

#[tokio::test]
async fn a_question_goes_from_asked_to_answered_over_the_routes() {
    let r = repos().await;
    let (bob, carol) = (Uid::new(), Uid::new());
    let question = asked(&r, &r.with, 1, &bob).await;
    assert_eq!(question.state, QuestionStateDto::Open);
    let reader = RepoReader {
        viewer: Viewer::account(carol.clone(), false),
        holds_role: true,
    };
    r.fake.readers.lock().unwrap().insert("carol".to_string(), reader);
    let at = format!("issues/1/questions/{}", question.id);
    let post =
        async |route: &str, body: Value| call(&r.state, &r.with, &format!("{at}/{route}"), None, Some(&body)).await;

    let dev = actor("dev", &Uid::new(), true);
    let dry = post("reassign", json!({ "actor": dev, "to": "carol", "dry_run": true })).await;
    assert_eq!(dry.json()["to"]["uid"], json!(carol), "{}", dry.body);
    let passed = post("reassign", json!({ "actor": dev, "to": "carol" })).await;
    assert_eq!(passed.json()["to"]["uid"], json!(carol), "{}", passed.body);
    // The dry run left it with bob.
    assert_eq!(passed.json()["reassigned_from"]["uid"], json!(bob), "{}", passed.body);
    let refused = post("answer", json!({ "actor": actor("bob", &bob, false), "body": "me" })).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
    let by_carol = json!({ "actor": actor("carol", &carol, false), "body": "me" });
    let answered = post("answer", by_carol.clone()).await;
    assert_eq!(answered.json()["state"]["body"], "me", "{}", answered.body);
    let again = post("answer", by_carol).await;
    assert_eq!(again.status, StatusCode::CONFLICT, "{}", again.body);

    let hers = listing("questions", &json!({ "to": carol, "state": "answered" }));
    let hers = call(&r.state, &r.with, &hers, None, None).await;
    assert_eq!(hers.json()["items"][0]["id"], question.id.as_str(), "{}", hers.body);
}

#[tokio::test]
async fn what_does_not_name_anybody_well_is_refused() {
    let r = repos().await;
    let uid = Uid::new();
    let ask = |username: &str, uid: &str, to: &str| json!({ "actor": { "username": username, "uid": uid, "is_moderator": true }, "to": to, "body": "hi" });
    let long = "x".repeat(MAX_QUESTION_BYTES);
    for body in [
        ask("dev", "", "bob"),
        ask("dev", "../x", "bob"),
        ask("", uid.as_str(), "bob"),
        ask("dev", uid.as_str(), ""),
        ask("dev", uid.as_str(), "a/b"),
        ask("dev", uid.as_str(), &long),
    ] {
        let answer = call(&r.state, &r.with, "issues/1/questions", Some(&developer()), Some(&body)).await;
        assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{body}: {}", answer.body);
        assert!(answer.body.len() < 500, "it repeats what it was sent");
    }
    for query in [
        json!("x"),
        json!({ "to": "me" }),
        json!({ "state": "closed" }),
        json!({ "limit": -1 }),
    ] {
        for route in ["questions", "issues/1/questions"] {
            let answer = call(&r.state, &r.with, &listing(route, &query), None, None).await;
            assert_eq!(
                answer.status,
                StatusCode::BAD_REQUEST,
                "{route} {query}: {}",
                answer.body
            );
        }
    }
}
