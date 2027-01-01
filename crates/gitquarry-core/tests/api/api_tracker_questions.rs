//! `/_api/v1/repos/{uid}/…/questions` with a real `gitquarry-tracker` behind it:
//! a reader answers what they were asked and writes nothing else, and a question on
//! an issue the token doesn't see is one that was never asked.

use crate::api_tracker_confidential::{Fixture, HIDDEN, MISSING, fixture, json};

use axum::http::{Method, StatusCode};
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::user as accounts;
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::auth::token_permissions::{Level, Subject};
use gitquarry_core::domain::repo;
use gitquarry_core::storage::audit::{self, AuditEntry};
use gitquarry_core::storage::settings;
use gitquarry_i18n::Locale;
use gitquarry_test_support::Page;
use s3db::Cas;
use serde_json::{Value, json};

const WRITES: &[(Subject, Level)] = &[(Subject::Issues, Level::Write)];
const READS: &[(Subject, Level)] = &[(Subject::Issues, Level::Read)];
const FULL: &[(Subject, Level)] = &[
    (Subject::Issues, Level::Write),
    (Subject::ConfidentialIssues, Level::Write),
];

async fn post(fx: &Fixture, bearer: &str, path: &str, body: Value) -> Page {
    fx.call_as(bearer, Method::POST, path, Some(&body)).await
}

async fn get(fx: &Fixture, bearer: &str, path: &str) -> Value {
    let page = fx.call_as(bearer, Method::GET, path, None).await;
    assert_eq!(page.status, StatusCode::OK, "{path}: {}", page.body);
    json(&page)
}

fn assert_error(page: &Page, status: StatusCode, code: &str, what: &str) {
    assert_eq!(page.status, status, "{what}: {}", page.body);
    assert_eq!(json(page)["code"], code, "{what}");
}

/// The id of a question on `issue`, put to `to` by `bearer`.
async fn ask(fx: &Fixture, bearer: &str, issue: u64, to: &str) -> String {
    let body = json!({ "to": to, "body": "Which one?" });
    let page = post(fx, bearer, &format!("/issues/{issue}/questions"), body).await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    json(&page)["id"].as_str().unwrap().to_string()
}

/// A reporter's token, whose ceiling can be no higher.
async fn reporter(fx: &Fixture, name: &str, levels: &[(Subject, Level)]) -> String {
    fx.token(name, Permission::Reporter, levels).await.1
}

/// Leaves `name` a reporter on the repo: filing an issue through the API takes more.
async fn lower(fx: &Fixture, name: &str) {
    let set = repo::set_permission(&fx.ctx, &fx.repo, name, Some(Permission::Reporter), Locale::En).await;
    assert_eq!(set.unwrap(), Cas::Ok);
}

/// The entries of the questions, newest first.
async fn trail(fx: &Fixture) -> Vec<AuditEntry> {
    let mut entries = audit::list_recent(&fx.ctx.backend(), &fx.ctx.cipher).await.unwrap();
    entries.retain(|entry| entry.action.starts_with("issue.question."));
    entries
}

fn ids(listed: &Value) -> Vec<String> {
    let items = listed["items"].as_array().unwrap().iter();
    items.map(|item| item["id"].as_str().unwrap().to_string()).collect()
}

#[tokio::test]
async fn a_reader_answers_what_they_were_asked_and_writes_nothing_else() {
    let fx = fixture().await;
    let to_bob = ask(&fx, &fx.bearer, 1, "bob").await;
    let to_carol = ask(&fx, &fx.bearer, 1, "carol").await;
    let bob = reporter(&fx, "bob", WRITES).await;
    let reads_only = reporter(&fx, "bob", READS).await;
    let own = format!("/issues/1/questions/{to_bob}");
    let other = format!("/issues/1/questions/{to_carol}");
    let hi = json!({ "body": "hi" });

    let denied = [
        (Method::POST, format!("{other}/answer"), hi.clone()),
        (Method::POST, format!("{own}/withdraw"), json!({})),
        (Method::POST, format!("{other}/withdraw"), json!({})),
        (Method::POST, format!("{own}/reassign"), json!({ "to": "carol" })),
        (
            Method::POST,
            "/issues/1/questions".to_string(),
            json!({ "to": "alice", "body": "hi" }),
        ),
        (Method::POST, "/issues".to_string(), json!({ "title": "x" })),
        (Method::PATCH, "/issues/1".to_string(), json!({ "title": "x" })),
        (Method::POST, "/issues/1/close".to_string(), json!({})),
        (Method::POST, "/issues/1/comments".to_string(), hi.clone()),
        (Method::POST, "/issues/1/related".to_string(), json!({ "add": [3] })),
        (Method::POST, "/milestones".to_string(), json!({ "title": "x" })),
    ];
    for (method, path, body) in &denied {
        for dry_run in ["?dry_run=true", ""] {
            let page = fx
                .call_as(&bob, method.clone(), &format!("{path}{dry_run}"), Some(body))
                .await;
            assert_error(
                &page,
                StatusCode::FORBIDDEN,
                "forbidden",
                &format!("{method} {path}{dry_run}"),
            );
        }
    }
    let page = post(&fx, &reads_only, &format!("{own}/answer"), hi.clone()).await;
    assert_error(&page, StatusCode::FORBIDDEN, "forbidden", "a token that only reads");
    // Whoever asked is a developer, and was not asked.
    let page = post(&fx, &fx.bearer, &format!("{own}/answer"), hi.clone()).await;
    assert_error(&page, StatusCode::FORBIDDEN, "forbidden", "a developer");

    let dry = post(&fx, &bob, &format!("{own}/answer?dry_run=true"), hi.clone()).await;
    assert_eq!(json(&dry)["state"], "answered", "{}", dry.body);
    let listed = get(&fx, &bob, "/issues/1/questions?to=me").await;
    assert_eq!(listed["items"][0]["state"], "open", "the dry run wrote");
    assert_eq!(trail(&fx).await.len(), 2, "only the two questions asked");

    let page = post(&fx, &bob, &format!("{own}/answer"), json!({ "body": "This one\n" })).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let answered = json(&page);
    assert_eq!(
        (&answered["state"], &answered["to"]),
        (&json!("answered"), &json!("bob"))
    );
    assert_eq!(answered["answer"]["body"], "This one");
    let page = post(&fx, &bob, &format!("{own}/answer"), hi).await;
    assert_error(&page, StatusCode::CONFLICT, "edit_conflict", "a second answer");

    let newest = trail(&fx).await.remove(0);
    assert_eq!(
        (newest.actor.as_str(), newest.action.as_str(), newest.target.as_str()),
        ("bob", "issue.question.answer", "alice/proj#1")
    );
    let detail = newest.detail.unwrap();
    assert!(detail.contains(&to_bob) && !detail.contains("This one"), "{detail}");
}

/// As on the web, and by the account: somebody who takes the name of one that is
/// gone asks and withdraws nothing of theirs.
#[tokio::test]
async fn an_author_and_an_assignee_ask_and_withdraw_what_they_asked() {
    let fx = fixture().await;
    let (_, filer) = fx.token("dave", Permission::Developer, WRITES).await;
    let page = post(&fx, &filer, "/issues", json!({ "title": "four" })).await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    lower(&fx, "dave").await;
    let assign = json!({ "assignees": ["carol"] });
    let page = fx.call_as(&fx.bearer, Method::PATCH, "/issues/1", Some(&assign)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);

    let hi = json!({ "to": "alice", "body": "hi" });
    for (name, own, other) in [("dave", 4, 1), ("carol", 1, 4)] {
        let bearer = reporter(&fx, name, WRITES).await;
        let asked = trail(&fx).await.len();
        let dry = post(
            &fx,
            &bearer,
            &format!("/issues/{own}/questions?dry_run=true"),
            hi.clone(),
        )
        .await;
        assert_eq!(dry.status, StatusCode::OK, "{name}: {}", dry.body);
        assert_eq!(trail(&fx).await.len(), asked, "the dry run of {name} wrote");
        let reads_only = reporter(&fx, name, READS).await;
        for (bearer, issue) in [(&reads_only, own), (&bearer, other)] {
            let page = post(&fx, bearer, &format!("/issues/{issue}/questions"), hi.clone()).await;
            assert_error(&page, StatusCode::FORBIDDEN, "forbidden", name);
        }

        let theirs = ask(&fx, &bearer, own, "alice").await;
        let newest = trail(&fx).await.remove(0);
        assert_eq!(
            (newest.actor.as_str(), newest.action.as_str()),
            (name, "issue.question.ask")
        );
        let alices = ask(&fx, &fx.bearer, own, "bob").await;
        for (bearer, id, action, body) in [
            (&bearer, &alices, "withdraw", json!({})),
            (&bearer, &theirs, "reassign", json!({ "to": "bob" })),
            (&reads_only, &theirs, "withdraw", json!({})),
        ] {
            let page = post(&fx, bearer, &format!("/issues/{own}/questions/{id}/{action}"), body).await;
            assert_error(&page, StatusCode::FORBIDDEN, "forbidden", &format!("{name} {action}"));
        }
        for dry_run in ["?dry_run=true", ""] {
            let path = format!("/issues/{own}/questions/{theirs}/withdraw{dry_run}");
            let page = post(&fx, &bearer, &path, json!({})).await;
            assert_eq!(page.status, StatusCode::OK, "{name}: {}", page.body);
            assert_eq!(json(&page)["withdrawn"]["by"], name);
        }

        fx.store(own, |issue| issue.locked = true).await;
        let page = post(&fx, &bearer, &format!("/issues/{own}/questions"), hi.clone()).await;
        assert_error(&page, StatusCode::FORBIDDEN, "forbidden", "a locked issue");
        fx.store(own, |issue| issue.locked = false).await;
    }

    let first = reporter(&fx, "dave", WRITES).await;
    let left = ask(&fx, &first, 4, "alice").await;
    accounts::delete(&fx.ctx, "dave").await.unwrap();
    let _ = gitquarry_test_support::account(&fx.ctx, "dave", None).await;
    lower(&fx, "dave").await;
    let second = reporter(&fx, "dave", WRITES).await;
    let before = trail(&fx).await.len();
    for (path, body) in [
        ("/issues/4/questions".to_string(), hi),
        (format!("/issues/4/questions/{left}/withdraw"), json!({})),
    ] {
        let page = post(&fx, &second, &path, body).await;
        assert_error(&page, StatusCode::FORBIDDEN, "forbidden", &path);
    }
    assert_eq!(trail(&fx).await.len(), before);
}

#[tokio::test]
async fn an_assignee_asks_on_a_hidden_issue_only_with_a_token_that_writes_to_it() {
    let fx = fixture().await;
    let (_, full) = fx.token("alice", Permission::Owner, FULL).await;
    let assign = json!({ "assignees": ["bob"] });
    let path = format!("/issues/{HIDDEN}");
    let page = fx.call_as(&full, Method::PATCH, &path, Some(&assign)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);

    let bob = reporter(&fx, "bob", FULL).await;
    let id = ask(&fx, &bob, HIDDEN, "alice").await;
    let only_reads = &[
        (Subject::Issues, Level::Write),
        (Subject::ConfidentialIssues, Level::Read),
    ];
    for bearer in [
        reporter(&fx, "bob", WRITES).await,
        reporter(&fx, "bob", only_reads).await,
    ] {
        for (path, body) in [
            ("questions".to_string(), json!({ "to": "alice", "body": "hi" })),
            (format!("questions/{id}/withdraw"), json!({})),
        ] {
            for dry_run in ["?dry_run=true", ""] {
                let send = async |number: u64| {
                    let path = format!("/issues/{number}/{path}{dry_run}");
                    let page = post(&fx, &bearer, &path, body.clone()).await;
                    (page.status, page.body.replace(&number.to_string(), "N"))
                };
                let hidden = send(HIDDEN).await;
                assert_eq!(hidden.0, StatusCode::NOT_FOUND, "{path}: {}", hidden.1);
                assert_eq!(hidden, send(MISSING).await, "{path}");
            }
        }
    }
    let path = format!("/issues/{HIDDEN}/questions/{id}/withdraw");
    let page = post(&fx, &bob, &path, json!({})).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
}

#[tokio::test]
async fn a_question_on_a_hidden_issue_is_one_that_was_never_asked() {
    let fx = fixture().await;
    let (_, full) = fx.token("alice", Permission::Owner, FULL).await;
    let id = ask(&fx, &full, HIDDEN, "bob").await;
    let at = format!("/issues/N/questions/{id}");
    for (path, body) in [
        ("/issues/N/questions".to_string(), r#"{"to":"bob","body":"hi"}"#),
        ("/issues/N/questions".to_string(), r#"{"to":"nobody","body":"hi"}"#),
        (format!("{at}/answer"), r#"{"body":"hi"}"#),
        (format!("{at}/withdraw"), "{}"),
        (format!("{at}/reassign"), r#"{"to":"carol"}"#),
        ("/issues/N/questions/made-up/withdraw".to_string(), "{}"),
    ] {
        for dry_run in ["", "?dry_run=true"] {
            let page = fx
                .hidden_as_missing(Method::POST, &format!("{path}{dry_run}"), Some(body))
                .await;
            assert_error(&page, StatusCode::NOT_FOUND, "not_found", &path);
        }
    }
    for query in ["", "?to=me&state=open", "?limit=1"] {
        let page = fx
            .hidden_as_missing(Method::GET, &format!("/issues/N/questions{query}"), None)
            .await;
        assert_error(&page, StatusCode::NOT_FOUND, "not_found", query);
    }

    // To its own recipient too, unless the token may write to confidential issues.
    let plain = reporter(&fx, "bob", WRITES).await;
    let answer = json!({ "body": "hi" });
    for number in [HIDDEN, MISSING] {
        let path = format!("/issues/{number}/questions/{id}/answer");
        let page = post(&fx, &plain, &path, answer.clone()).await;
        assert_error(&page, StatusCode::NOT_FOUND, "not_found", &path);
    }
    for bearer in [&fx.bearer, &plain] {
        for query in ["", "?to=me", "?limit=1", "?state=open"] {
            let listed = get(&fx, bearer, &format!("/questions{query}")).await;
            assert_eq!(
                listed,
                json!({ "items": [], "next_cursor": null, "unreadable": 0 }),
                "{query}"
            );
        }
    }
    let bob = reporter(&fx, "bob", FULL).await;
    assert_eq!(ids(&get(&fx, &bob, "/questions?to=me").await), [id.as_str()]);
    let page = post(&fx, &bob, &format!("/issues/{HIDDEN}/questions/{id}/answer"), answer).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
}

#[tokio::test]
async fn only_somebody_who_sees_the_issue_can_be_asked_and_the_answer_does_not_say_why() {
    let fx = fixture().await;
    let (_, full) = fx.token("alice", Permission::Owner, FULL).await;
    let _ = gitquarry_test_support::account(&fx.ctx, "eve", None).await;
    for (issue, to) in [(1, "eve"), (1, "zoe"), (HIDDEN, "carol")] {
        let body = json!({ "to": to, "body": "hi" });
        let page = post(&fx, &full, &format!("/issues/{issue}/questions"), body).await;
        assert_error(&page, StatusCode::BAD_REQUEST, "invalid_parameter", to);
    }
    let asked = async |to: &str| {
        let body = json!({ "to": to, "body": "hi" });
        post(&fx, &full, "/issues/1/questions", body)
            .await
            .body
            .replace(to, "NAME")
    };
    assert_eq!(asked("eve").await, asked("zoe").await);
    for body in [
        json!({ "to": "bob", "body": " \n" }),
        json!({ "to": "bob", "body": "x".repeat(8 * 1024 + 1) }),
        json!({ "to": "bob", "body": "a\u{0}b" }),
        json!({ "to": "bob" }),
        json!({ "to": "a/b", "body": "hi" }),
        json!({ "to": "bob", "body": "hi", "asked_by": "dave" }),
    ] {
        let page = post(&fx, &full, "/issues/1/questions", body).await;
        assert_error(&page, StatusCode::BAD_REQUEST, "invalid_parameter", "a bad body");
    }
    assert!(trail(&fx).await.is_empty());
}

#[tokio::test]
async fn a_developer_withdraws_and_passes_on_and_the_audit_log_keeps_whose_it_was() {
    let fx = fixture().await;
    let (_, dave) = fx.token("dave", Permission::Developer, WRITES).await;
    let id = ask(&fx, &fx.bearer, 1, "bob").await;
    let at = format!("/issues/1/questions/{id}");
    for path in [format!("{at}/reassign?dry_run=true"), format!("{at}/reassign")] {
        let page = post(&fx, &dave, &path, json!({ "to": "carol" })).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        assert_eq!(json(&page)["to"], "carol");
    }
    // To whoever has it already, which changes nothing.
    let page = post(&fx, &dave, &format!("{at}/reassign"), json!({ "to": "carol" })).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let page = post(&fx, &dave, &format!("{at}/withdraw"), json!({})).await;
    assert_eq!(json(&page)["withdrawn"]["by"], "dave", "{}", page.body);
    let page = post(&fx, &dave, &format!("{at}/reassign"), json!({ "to": "bob" })).await;
    assert_error(&page, StatusCode::CONFLICT, "edit_conflict", "a closed question");

    let trail = trail(&fx).await;
    let actions: Vec<&str> = trail.iter().map(|entry| entry.action.as_str()).collect();
    assert_eq!(
        actions,
        [
            "issue.question.withdraw",
            "issue.question.reassign",
            "issue.question.ask"
        ]
    );
    let bob = access::get_user(fx.ctx.backend().as_ref(), &fx.ctx.cipher, "bob").await;
    let bob = bob.unwrap().0.unwrap().uid;
    let passed = trail[1].detail.as_deref().unwrap();
    assert!(
        passed.ends_with(&format!("question {id} from bob ({bob}) to carol")),
        "{passed}"
    );
}

#[tokio::test]
async fn the_lists_are_narrowed_and_paged() {
    let fx = fixture().await;
    let first = ask(&fx, &fx.bearer, 1, "bob").await;
    let second = ask(&fx, &fx.bearer, 3, "bob").await;
    let third = ask(&fx, &fx.bearer, 1, "carol").await;
    let bob = reporter(&fx, "bob", WRITES).await;
    let page = post(
        &fx,
        &bob,
        &format!("/issues/1/questions/{first}/answer"),
        json!({ "body": "hi" }),
    )
    .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);

    for (path, expected) in [
        ("/questions", vec![&third, &second, &first]),
        ("/questions?state=all", vec![&third, &second, &first]),
        ("/questions?state=open", vec![&third, &second]),
        ("/questions?to=me&state=open", vec![&second]),
        ("/questions?to=me", vec![&second, &first]),
        ("/questions?state=withdrawn", vec![]),
        ("/issues/1/questions", vec![&first, &third]),
        ("/issues/1/questions?state=answered", vec![&first]),
    ] {
        let expected: Vec<String> = expected.into_iter().cloned().collect();
        assert_eq!(ids(&get(&fx, &bob, path).await), expected, "{path}");
        let sep = if path.contains('?') { '&' } else { '?' };
        let (mut paged, mut cursor) = (Vec::new(), String::new());
        for _ in 0..5 {
            let listed = get(&fx, &bob, &format!("{path}{sep}limit=1&cursor={cursor}")).await;
            paged.extend(ids(&listed));
            match listed["next_cursor"].as_str() {
                Some(next) => cursor = next.to_string(),
                None => break,
            }
        }
        assert_eq!(paged, expected, "{path} by one");
    }

    let cursor = get(&fx, &bob, "/questions?limit=1").await["next_cursor"]
        .as_str()
        .unwrap()
        .to_string();
    for path in [
        "/questions?to=me&cursor=",
        "/issues/1/questions?cursor=",
        "/questions?state=open&cursor=",
    ] {
        let page = fx.call_as(&bob, Method::GET, &format!("{path}{cursor}"), None).await;
        assert_error(&page, StatusCode::BAD_REQUEST, "invalid_cursor", path);
    }
    for query in ["state=closed", "state=", "to=bob", "to=", "limit=0"] {
        for path in ["/questions", "/issues/1/questions"] {
            let page = fx.call_as(&bob, Method::GET, &format!("{path}?{query}"), None).await;
            assert_error(&page, StatusCode::BAD_REQUEST, "invalid_parameter", query);
        }
    }

    // Only a developer is told who can still see the issue.
    let access = async |bearer: &str, path: &str| {
        let listed = get(&fx, bearer, path).await;
        listed["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["recipient_has_access"].clone())
            .collect::<Vec<_>>()
    };
    let none = Value::Null;
    for path in ["/questions?state=open", "/issues/1/questions?state=open"] {
        assert!(access(&bob, path).await.iter().all(|told| *told == none), "{path}");
        assert!(
            access(&fx.bearer, path).await.iter().all(|told| *told == json!(true)),
            "{path}"
        );
    }
}

#[tokio::test]
async fn an_issue_with_all_the_open_questions_it_may_have_says_so() {
    let fx = fixture().await;
    for _ in 0..20 {
        ask(&fx, &fx.bearer, 1, "bob").await;
    }
    for path in ["/issues/1/questions?dry_run=true", "/issues/1/questions"] {
        let page = post(&fx, &fx.bearer, path, json!({ "to": "bob", "body": "hi" })).await;
        assert_error(&page, StatusCode::CONFLICT, "limit_reached", path);
    }
}

#[tokio::test]
async fn an_archived_repo_shows_its_questions_and_takes_no_change_to_them() {
    let fx = fixture().await;
    let id = ask(&fx, &fx.bearer, 1, "bob").await;
    let bob = reporter(&fx, "bob", WRITES).await;
    let backend = fx.ctx.backend();
    let found = settings::find_repo_config(backend.as_ref(), fx.repo.as_str(), &fx.ctx.cipher).await;
    let (mut config, etag) = found.unwrap().unwrap();
    config.archived = true;
    let _ = settings::put_repo_config(backend.as_ref(), fx.repo.as_str(), &config, Some(&etag), &fx.ctx.cipher)
        .await
        .unwrap();
    let at = format!("/issues/1/questions/{id}");
    for (bearer, path, body) in [
        (&bob, format!("{at}/answer"), json!({ "body": "hi" })),
        (&fx.bearer, format!("{at}/withdraw"), json!({})),
        (&fx.bearer, format!("{at}/reassign"), json!({ "to": "carol" })),
        (
            &fx.bearer,
            "/issues/1/questions".to_string(),
            json!({ "to": "bob", "body": "hi" }),
        ),
    ] {
        for dry_run in ["?dry_run=true", ""] {
            let page = post(&fx, bearer, &format!("{path}{dry_run}"), body.clone()).await;
            assert_error(&page, StatusCode::FORBIDDEN, "forbidden", &path);
            assert!(page.body.contains("archived"), "{path}: {}", page.body);
        }
    }
    let listed = get(&fx, &bob, "/questions").await;
    assert_eq!((ids(&listed), &listed["items"][0]["state"]), (vec![id], &json!("open")));
}
