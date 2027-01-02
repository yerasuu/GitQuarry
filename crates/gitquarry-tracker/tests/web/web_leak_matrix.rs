//! Every loopback route around a confidential issue, for whoever may not see it:
//! two repos that differ in that issue alone answer the same, whatever is asked.
//! The routes come from the source, so a new one fails here until [`classified`]
//! says what it tells of a hidden issue and how to ask it.

use crate::web_confidential::{CANARY, HIDDEN, Repos, STAMP, call, developer, repos, view};

use gitquarry_test_support::registered_routes;
use gitquarry_tracker::state::TrackerTarget;
use gitquarry_tracker::storage::board::{Board, BoardCard, BoardColumn, CardRef, put_board};
use gitquarry_wire::Uid;
use gitquarry_wire::tracker::{
    ACCOUNT_PARAM, IssueFieldChange, QUESTIONS_PARAM, RepoReader, TIME_PARAM, TrackerEventKind, Viewer,
};
use s3db::Cas;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::Path;

/// The merge request that [`HIDDEN`] is linked to.
const MR: u64 = 41;
/// The card of [`HIDDEN`], between those of #1 and #3.
const HIDDEN_CARD: u64 = 5;

enum Told {
    /// Whoever isn't shown the issue is answered as in a repo without it, and a
    /// developer otherwise.
    ByViewer,
    /// The same to everybody, as only what the public issues have is in it.
    ToNobody,
    /// It takes no viewer: the reason is why its caller may be told.
    ToCore(&'static str),
}

struct Route {
    /// As [`registered_routes`] gives it.
    name: &'static str,
    told: Told,
    /// Each a path under `/_internal/` and, for a write, its body.
    requests: Vec<(String, Option<Value>)>,
}

/// Ids in [`Repos::with`] of what hangs from [`HIDDEN`].
struct Hanging {
    comment: String,
    question: String,
    time: String,
}

fn actor(uid: &Uid) -> Value {
    json!({ "username": "mallory", "uid": uid, "is_moderator": true })
}

fn with_query(path: &str, name: &str, value: &Value) -> String {
    let mut url = reqwest::Url::parse("http://tracker/").unwrap();
    url.query_pairs_mut().append_pair(name, &value.to_string());
    format!("{path}?{}", url.query().unwrap())
}

/// Every route, and requests to it that name [`HIDDEN`] in each way it takes and,
/// where it takes another one, #1. What changes the public issues comes after what
/// only reads them.
fn classified(target: &TrackerTarget, hanging: &Hanging, me: &Uid) -> Vec<Route> {
    use Told::{ByViewer, ToCore, ToNobody};
    let read = |name, told, paths: &[&str]| Route {
        name,
        told,
        requests: paths.iter().map(|path| ((*path).to_string(), None)).collect(),
    };
    let write = |name, told, requests: Vec<(String, Value)>| Route {
        name,
        told,
        requests: requests.into_iter().map(|(path, body)| (path, Some(body))).collect(),
    };
    // On the hidden issue and then on a public one.
    let both = |name, suffix: &str, body: Value| {
        let paths = [HIDDEN, 1].map(|number| (format!("issues/{number}/{suffix}"), body.clone()));
        write(name, ByViewer, paths.to_vec())
    };
    let hidden =
        |name, suffix: String, body: Value| write(name, ByViewer, vec![(format!("issues/{HIDDEN}/{suffix}"), body)]);
    let Hanging {
        comment,
        question,
        time,
    } = hanging;
    let moderator = json!({ "uid": me, "is_moderator": true });
    let edit = json!({ "actor": "mallory", "title": "t", "body": "b", "labels_csv": "", "assignees_csv": "" });
    let said = json!({ "actor": "mallory", "body": "hi", "is_moderator": true });
    let milestone = json!({ "title": "v1", "description": "", "due_date": "", "start_date": "" });
    let card = |number: u64| json!({ "actor": "mallory", "card": { "Issue": number } });
    let moved = |column: usize| json!({ "actor": "mallory", "to_column_index": column });
    let column = json!({ "name": "later" });
    let change = |change: IssueFieldChange| json!({ "actor": "mallory", "change": change });

    let mut routes = vec![
        read("GET /_internal/health", ToNobody, &["health"]),
        read(
            "GET /_internal/issues",
            ByViewer,
            &[
                "issues",
                "issues?status=open",
                "issues?status=closed",
                "issues?limit=1",
                "issues?brief=1",
                "issues?numbers=1,2,3",
                "issues?q=zanahoria",
                "issues?q=2",
            ],
        ),
        read(
            "GET /_internal/issues/view",
            ByViewer,
            &[
                &view(json!({ "page_size": 10 })),
                &view(json!({ "page_size": 1, "page": 9 })),
                &view(json!({ "page_size": 10, "confidential": true })),
                &view(json!({ "page_size": 10, "text": [CANARY] })),
                &view(json!({ "page_size": 10, "milestone": { "is": [1] } })),
            ],
        ),
        read(
            "GET /_internal/issues/state-ids",
            ToCore("the repo's settings ask it, and core only for whoever is shown every issue"),
            &[],
        ),
        read("GET /_internal/issues/field-ids", ToCore("as `state-ids`"), &[]),
        read("GET /_internal/issues/{number}", ByViewer, &["issues/2", "issues/1"]),
        read(
            "GET /_internal/issues/{number}/comments",
            ByViewer,
            &["issues/2/comments", "issues/1/comments"],
        ),
        read(
            "GET /_internal/issues/{number}/events",
            ByViewer,
            &["issues/2/events", "issues/1/events", "issues/3/events"],
        ),
        read(
            "GET /_internal/issues/{number}/relations",
            ByViewer,
            &["issues/2/relations", "issues/1/relations", "issues/3/relations"],
        ),
        read(
            "GET /_internal/issues/{number}/related",
            ByViewer,
            &["issues/2/related", "issues/1/related"],
        ),
        read(
            "GET /_internal/issues/{number}/merge-requests",
            ByViewer,
            &["issues/2/merge-requests", "issues/1/merge-requests"],
        ),
        read(
            "GET /_internal/issues/{number}/questions",
            ByViewer,
            &[
                "issues/2/questions",
                &with_query("issues/2/questions", QUESTIONS_PARAM, &moderator),
                "issues/1/questions",
            ],
        ),
        read(
            "GET /_internal/issues/{number}/time",
            ByViewer,
            &[
                "issues/2/time",
                &with_query("issues/2/time", TIME_PARAM, &moderator),
                "issues/1/time",
            ],
        ),
        read(
            "GET /_internal/issues/{number}/subscription",
            ByViewer,
            &[
                &format!("issues/2/subscription?{ACCOUNT_PARAM}={me}"),
                &format!("issues/1/subscription?{ACCOUNT_PARAM}={me}"),
            ],
        ),
        read(
            "GET /_internal/questions",
            ByViewer,
            &[
                "questions",
                "questions?limit=1",
                &with_query(
                    "questions",
                    QUESTIONS_PARAM,
                    &json!({ "is_moderator": true, "limit": 1 }),
                ),
            ],
        ),
        read(
            "GET /_internal/merge-requests/{number}/issues",
            ByViewer,
            &["merge-requests/41/issues"],
        ),
        read(
            "GET /_internal/merge-requests/{number}/mentions",
            ByViewer,
            &["merge-requests/41/mentions"],
        ),
        read(
            "GET /_internal/milestones",
            ByViewer,
            &["milestones", "milestones?time_totals=1"],
        ),
        read(
            "GET /_internal/milestones/{number}",
            ByViewer,
            &["milestones/1", "milestones/1?time_totals=1"],
        ),
        read("GET /_internal/board", ByViewer, &["board"]),
        write(
            "POST /_internal/issues/{number}/questions",
            ByViewer,
            vec![
                (
                    format!("issues/{HIDDEN}/questions"),
                    json!({ "actor": actor(me), "to": "ana", "body": "?" }),
                ),
                (
                    format!("issues/{HIDDEN}/questions"),
                    json!({ "actor": actor(me), "to": "ana", "body": "?", "dry_run": true }),
                ),
            ],
        ),
        hidden(
            "POST /_internal/issues/{number}/questions/{id}/answer",
            format!("questions/{question}/answer"),
            json!({ "actor": actor(me), "body": "yes", "dry_run": true }),
        ),
        hidden(
            "POST /_internal/issues/{number}/questions/{id}/reassign",
            format!("questions/{question}/reassign"),
            json!({ "actor": actor(me), "to": "ana", "dry_run": true }),
        ),
        hidden(
            "POST /_internal/issues/{number}/questions/{id}/withdraw",
            format!("questions/{question}/withdraw"),
            json!({ "actor": actor(me) }),
        ),
        both(
            "POST /_internal/issues/{number}/time",
            "time",
            json!({ "actor": actor(me), "minutes": 5, "day": "2026-12-30", "dry_run": true }),
        ),
        both(
            "POST /_internal/issues/{number}/subscription",
            "subscription",
            json!({ "username": "mallory", "uid": me, "state": "muted" }),
        ),
        hidden(
            "POST /_internal/issues/{number}/time/{id}/edit",
            format!("time/{time}/edit"),
            json!({ "actor": actor(me), "minutes": 5 }),
        ),
        hidden(
            "POST /_internal/issues/{number}/time/{id}/delete",
            format!("time/{time}/delete"),
            json!({ "actor": actor(me) }),
        ),
        hidden(
            "POST /_internal/issues/{number}/comments/{comment_id}/edit",
            format!("comments/{comment}/edit"),
            said.clone(),
        ),
        hidden(
            "POST /_internal/issues/{number}/comments/{comment_id}/delete",
            format!("comments/{comment}/delete"),
            json!({ "actor": "mallory", "is_moderator": true }),
        ),
        write(
            "POST /_internal/issues/{number}/related",
            ByViewer,
            vec![
                (
                    format!("issues/{HIDDEN}/related"),
                    json!({ "actor": "mallory", "add": [3], "is_moderator": true }),
                ),
                (
                    "issues/1/related".to_string(),
                    json!({ "actor": "mallory", "add": [HIDDEN], "is_moderator": true }),
                ),
                (
                    "issues/1/related".to_string(),
                    json!({ "actor": "mallory", "remove": [HIDDEN], "is_moderator": true }),
                ),
                (
                    "issues/1/related".to_string(),
                    json!({ "actor": "mallory", "add": [3], "is_moderator": true }),
                ),
            ],
        ),
        write(
            "POST /_internal/issues/{number}/relations",
            ByViewer,
            vec![
                (
                    format!("issues/{HIDDEN}/relations"),
                    json!({ "actor": "mallory", "parent": 1, "is_moderator": true }),
                ),
                (
                    "issues/1/relations".to_string(),
                    json!({ "actor": "mallory", "blocks": [HIDDEN], "is_moderator": true }),
                ),
                (
                    "issues/1/relations".to_string(),
                    json!({ "actor": "mallory", "parent": HIDDEN, "is_moderator": true }),
                ),
                // What it is blocked by, hidden ones included, would make a loop.
                (
                    "issues/1/relations".to_string(),
                    json!({ "actor": "mallory", "blocks": [3], "is_moderator": true }),
                ),
            ],
        ),
        write(
            "POST /_internal/merge-requests/{number}/issues",
            ByViewer,
            vec![
                (
                    format!("merge-requests/{MR}/issues"),
                    json!({ "actor": "mallory", "add": [{ "number": HIDDEN }] }),
                ),
                (
                    format!("merge-requests/{MR}/issues"),
                    json!({ "actor": "mallory", "remove": [HIDDEN] }),
                ),
                (
                    format!("merge-requests/{MR}/issues"),
                    json!({ "actor": "mallory", "add": [{ "number": 1 }] }),
                ),
            ],
        ),
        write(
            "POST /_internal/board/columns/{column_index}/cards",
            ByViewer,
            vec![
                ("board/columns/0/cards".to_string(), card(HIDDEN)),
                ("board/columns/0/cards".to_string(), card(9)),
            ],
        ),
        write(
            "POST /_internal/board/cards/{card_id}/move",
            ByViewer,
            vec![
                (format!("board/cards/{HIDDEN_CARD}/move"), moved(1)),
                ("board/cards/3/move".to_string(), moved(1)),
            ],
        ),
        write(
            "POST /_internal/board/cards/{card_id}/reorder",
            ByViewer,
            [HIDDEN_CARD, 6]
                .map(|id| (format!("board/cards/{id}/reorder"), json!("Up")))
                .to_vec(),
        ),
        write(
            "POST /_internal/board/cards/{card_id}/remove",
            ByViewer,
            [HIDDEN_CARD, 6]
                .map(|id| (format!("board/cards/{id}/remove"), json!({})))
                .to_vec(),
        ),
        write(
            "POST /_internal/board/columns/{column_index}/remove",
            ByViewer,
            [2, 0]
                .map(|at| (format!("board/columns/{at}/remove"), json!({})))
                .to_vec(),
        ),
        write(
            "POST /_internal/board/columns",
            ToNobody,
            vec![("board/columns".to_string(), column.clone())],
        ),
        write(
            "POST /_internal/board/columns/{column_index}/rename",
            ToNobody,
            vec![("board/columns/0/rename".to_string(), column)],
        ),
        write(
            "POST /_internal/board/columns/{column_index}/reorder",
            ToNobody,
            vec![("board/columns/1/reorder".to_string(), json!("Up"))],
        ),
        write(
            "POST /_internal/board/columns/{column_index}/settings",
            ToNobody,
            vec![(
                "board/columns/0/settings".to_string(),
                json!({ "bound_state": null, "wip_limit": 1 }),
            )],
        ),
        write(
            "POST /_internal/board/columns/replace",
            ToNobody,
            vec![(
                "board/columns/replace".to_string(),
                json!({ "expected": [], "columns": [] }),
            )],
        ),
        both(
            "POST /_internal/issues/{number}/flag",
            "flag",
            json!({ "actor": "mallory", "is_moderator": true, "flag": "pinned", "enabled": true }),
        ),
        both("POST /_internal/issues/{number}/comments", "comments", said),
        write(
            "POST /_internal/issues/{number}/change",
            ByViewer,
            vec![
                (
                    format!("issues/{HIDDEN}/change"),
                    change(IssueFieldChange::SetEstimate(Some(5))),
                ),
                (
                    "issues/1/change".to_string(),
                    change(IssueFieldChange::SetParent(Some(HIDDEN))),
                ),
                ("issues/1/change".to_string(), change(IssueFieldChange::SetParent(None))),
                (
                    "issues/3/change".to_string(),
                    change(IssueFieldChange::SetMilestone(Some(1))),
                ),
                (
                    "issues/1/change".to_string(),
                    change(IssueFieldChange::SetKind(Some("epic".to_string()))),
                ),
            ],
        ),
        both("POST /_internal/issues/{number}/edit", "edit", edit),
        both(
            "POST /_internal/issues/{number}/transition",
            "transition",
            json!({ "actor": "mallory", "state": "closed" }),
        ),
        both(
            "POST /_internal/issues/{number}/reopen",
            "reopen",
            json!({ "actor": "mallory" }),
        ),
        both(
            "POST /_internal/issues/{number}/close",
            "close",
            json!({ "actor": "mallory" }),
        ),
        write(
            "POST /_internal/issues",
            ByViewer,
            vec![(
                "issues".to_string(),
                json!({ "title": "t", "body": "b", "actor": "mallory", "parent": HIDDEN }),
            )],
        ),
        write(
            "POST /_internal/milestones/{number}/edit",
            ToNobody,
            vec![("milestones/1/edit".to_string(), milestone.clone())],
        ),
        write(
            "POST /_internal/milestones/{number}/close",
            ToNobody,
            vec![("milestones/1/close".to_string(), json!({}))],
        ),
        write(
            "POST /_internal/milestones/{number}/reopen",
            ToNobody,
            vec![("milestones/1/reopen".to_string(), json!({}))],
        ),
        write(
            "POST /_internal/milestones",
            ToNobody,
            vec![("milestones".to_string(), milestone)],
        ),
    ];
    let push = |name, body: Value| {
        let path = name_of(name).to_string();
        write(name, ToNobody, vec![(path, body)])
    };
    routes.push(push(
        "POST /_internal/tracker/merge-request-referenced",
        json!({ "repo_uid": target.uid, "mr_number": MR, "actor": "mallory", "issues": [HIDDEN] }),
    ));
    routes.push(push(
        "POST /_internal/tracker/merge-request-merged",
        json!({
            "repo_uid": target.uid, "mr_number": MR, "actor": "mallory", "title": "",
            "description": format!("closes #{HIDDEN}"),
        }),
    ));
    routes
}

/// The path of a route without captures, as [`call`] takes it.
fn name_of(route: &str) -> &str {
    route.split_once(" /_internal/").unwrap().1
}

/// [`repos`] with a milestone, a board and links in both. In the one with
/// [`HIDDEN`] it is in all of them, and has a question and time of its own.
async fn surrounded(me: &Uid) -> (Repos, Hanging) {
    let r = repos().await;
    r.fake.merge_requests.lock().unwrap().insert(MR);
    let ana = RepoReader {
        viewer: developer(),
        holds_role: true,
    };
    r.fake.readers.lock().unwrap().insert("ana".to_string(), ana);
    let sees = developer();
    let post = async |target: &TrackerTarget, route: &str, body: Value| {
        let answer = call(&r.state, target, route, Some(&sees), Some(&body)).await;
        assert!(answer.status.is_success(), "{route}: {} {}", answer.status, answer.body);
        answer
    };
    for (target, hidden) in [(&r.without, false), (&r.with, true)] {
        post(
            target,
            "milestones",
            json!({ "title": "v1", "description": "", "due_date": "", "start_date": "" }),
        )
        .await;
        let card = |id: u64, number: u64| BoardCard {
            id,
            card: CardRef::Issue(number),
        };
        let mut cards = vec![card(3, 1), card(HIDDEN_CARD, HIDDEN), card(6, 3)];
        cards.retain(|card| hidden || card.id != HIDDEN_CARD);
        // A column that is only empty to whoever isn't shown the issue.
        let alone = if hidden { vec![card(7, HIDDEN)] } else { Vec::new() };
        let board = Board {
            columns: vec![
                BoardColumn {
                    name: "to do".to_string(),
                    cards,
                    ..BoardColumn::default()
                },
                BoardColumn {
                    name: "doing".to_string(),
                    ..BoardColumn::default()
                },
                BoardColumn {
                    name: "later".to_string(),
                    cards: alone,
                    ..BoardColumn::default()
                },
            ],
            next_card_id: 10,
        };
        let stored = put_board(r.state.backend.as_ref(), &r.state.cipher, &target.uid, &board, None).await;
        assert_eq!(stored.unwrap(), Cas::Ok);
    }
    let of_hidden = |suffix: &str| format!("issues/{HIDDEN}/{suffix}");
    post(
        &r.with,
        &of_hidden("relations"),
        json!({ "actor": "alice", "parent": 1, "blocks": [3], "blocked_by": [], "is_moderator": true }),
    )
    .await;
    post(
        &r.with,
        &of_hidden("related"),
        json!({ "actor": "alice", "add": [1], "is_moderator": true }),
    )
    .await;
    post(
        &r.with,
        &format!("merge-requests/{MR}/issues"),
        json!({ "actor": "alice", "add": [{ "number": HIDDEN, "closes": true }] }),
    )
    .await;
    post(
        &r.with,
        &of_hidden("change"),
        json!({ "actor": "alice", "change": { "op": "set_milestone", "value": 1 } }),
    )
    .await;
    let edited = json!({
        "actor": "alice", "title": format!("{CANARY} title"), "labels_csv": "", "assignees_csv": "", "milestone": 1,
        "body": format!("{CANARY} body, see #1 and !{MR}"),
    });
    post(&r.with, &of_hidden("edit"), edited).await;
    let question = post(
        &r.with,
        &of_hidden("questions"),
        json!({ "actor": actor(me), "to": "ana", "body": format!("{CANARY}?") }),
    )
    .await;
    let time = post(
        &r.with,
        &of_hidden("time"),
        json!({ "actor": actor(me), "minutes": 30, "day": "2026-12-30", "note": CANARY }),
    )
    .await;
    let id = |answer: &Value| answer["id"].as_str().unwrap().to_string();
    let hanging = Hanging {
        comment: r.comment.clone(),
        question: id(&question.json()),
        time: id(&time.json()),
    };
    r.fake.events.lock().unwrap().clear();
    (r, hanging)
}

/// `value` without what each write makes anew: when it was and the id it got.
fn without_stamps(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            for (name, value) in fields.iter_mut() {
                let stamp = name == "at" || name.ends_with("_at");
                // One kept from before the matrix has to be the same in both.
                if (stamp && value.as_str().is_some_and(|at| at != STAMP)) || (name == "id" && value.is_string()) {
                    *value = Value::Null;
                }
                without_stamps(value);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(without_stamps),
        _ => {}
    }
}

/// The routes that answered `viewer` otherwise in the repo with the hidden issue.
async fn telling(r: &Repos, hanging: &Hanging, me: &Uid, viewer: Option<&Viewer>) -> BTreeSet<&'static str> {
    let mut telling = BTreeSet::new();
    let (with, without) = (classified(&r.with, hanging, me), classified(&r.without, hanging, me));
    for (ours, theirs) in with.into_iter().zip(without) {
        for ((route, body), (_, other)) in ours.requests.iter().zip(&theirs.requests) {
            let shown = call(&r.state, &r.with, route, viewer, body.as_ref()).await;
            let plain = call(&r.state, &r.without, route, viewer, other.as_ref()).await;
            for answer in [&shown, &plain] {
                let status = answer.status.as_u16();
                assert!(
                    status < 500 && ![405, 415, 422].contains(&status),
                    "{route} {body:?}: {status} {}",
                    answer.body
                );
            }
            let (mut shown, mut plain) = (shown.comparable(), plain.comparable());
            without_stamps(&mut shown.2);
            without_stamps(&mut plain.2);
            if shown != plain {
                telling.insert(ours.name);
                eprintln!(
                    "{} for {viewer:?}: {route} {body:?}\n  {shown:?}\n  {plain:?}",
                    ours.name
                );
            }
        }
    }
    telling
}

#[test]
fn every_route_is_classified() {
    let hanging = Hanging {
        comment: String::new(),
        question: String::new(),
        time: String::new(),
    };
    let target = TrackerTarget { uid: Uid::new() };
    let routes = classified(&target, &hanging, &Uid::new());
    let classified: BTreeSet<String> = routes.iter().map(|route| route.name.to_string()).collect();
    assert_eq!(classified.len(), routes.len(), "one is classified twice");
    let registered = registered_routes(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"));
    assert_eq!(
        registered, classified,
        "say in `classified` what a new route tells of an issue that its viewer may not see"
    );
    for route in &routes {
        match route.told {
            Told::ToCore(reason) => assert!(!reason.is_empty() && route.requests.is_empty(), "{}", route.name),
            Told::ByViewer | Told::ToNobody => assert!(!route.requests.is_empty(), "{}", route.name),
        }
    }
}

#[tokio::test]
async fn no_route_tells_of_it_to_whoever_may_not_see_it() {
    let me = Uid::new();
    let mallory = Viewer::account(me.clone(), false);
    for viewer in [None, Some(&Viewer::public()), Some(&mallory)] {
        let (r, hanging) = surrounded(&me).await;
        assert_eq!(telling(&r, &hanging, &me, viewer).await, BTreeSet::new(), "{viewer:?}");
        // The merge closed it, which goes to the webhooks of the repo.
        let of_hidden = |event: &TrackerEventKind| format!("{event:?}").contains(&format!("number: {HIDDEN}"));
        let events = r.fake.events.lock().unwrap();
        assert!(!events.iter().any(of_hidden), "{events:?}");
    }
}

/// Otherwise the requests above would prove nothing.
#[tokio::test]
async fn a_developer_is_told_of_it_by_every_route_that_goes_by_viewer() {
    let me = Uid::new();
    let (r, hanging) = surrounded(&me).await;
    let routes = classified(&r.with, &hanging, &me);
    let by_viewer: BTreeSet<&str> = routes
        .iter()
        .filter(|route| matches!(route.told, Told::ByViewer))
        .map(|route| route.name)
        .collect();
    let sees = Viewer::account(me.clone(), true);
    assert_eq!(telling(&r, &hanging, &me, Some(&sees)).await, by_viewer);
}
