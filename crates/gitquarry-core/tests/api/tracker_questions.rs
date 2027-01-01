//! Questions on issues from core's client through a real `gitquarry-tracker` and
//! back into core's own accounts and grants, which say who can be asked.

use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::user;
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::domain::repo;
use gitquarry_core::migrations::{self, QUESTION_READER_FLOOR};
use gitquarry_core::tracker_client::{self, TrackerRefusal};
use gitquarry_i18n::Locale;
use gitquarry_test_support::{TrackerFixture, account, tracker_fixture};
use gitquarry_tracker::domain::issue;
use gitquarry_wire::Uid;
use gitquarry_wire::tracker::{
    AnswerQuestionRequest, AskQuestionRequest, CreateIssueRequest, QuestionActor, QuestionDto, QuestionStateDto,
    QuestionsQuery, ReassignQuestionRequest, Viewer, WithdrawQuestionRequest,
};
use reqwest::StatusCode;

fn actor(username: &str, uid: &Uid) -> QuestionActor {
    QuestionActor {
        username: username.to_string(),
        uid: uid.clone(),
        is_moderator: username == "dev",
    }
}

async fn grant(f: &TrackerFixture, name: &str, permission: Option<Permission>) {
    let set = repo::set_permission(&f.ctx, &f.repo.uid, name, permission, Locale::En).await;
    assert_eq!(set.unwrap(), gitquarry_core::storage::Cas::Ok);
}

async fn ask(f: &TrackerFixture, by: &QuestionActor, to: &str) -> anyhow::Result<QuestionDto> {
    let request = AskQuestionRequest {
        actor: by.clone(),
        to: to.to_string(),
        body: "Which one?".to_string(),
    };
    let link = f.ctx.tracker.as_ref().unwrap();
    tracker_client::ask_question(&f.ctx, link, &f.repo.uid, &Viewer::public(), 1, &request).await
}

fn status(result: anyhow::Result<QuestionDto>) -> StatusCode {
    let error = result.expect_err("it was taken");
    error.downcast_ref::<TrackerRefusal>().expect("not a refusal").status
}

/// `alice` filed issue 1 of the public `team/proj` and holds no role there; `dev`
/// and `bob` do.
async fn fixture() -> (TrackerFixture, QuestionActor, Uid) {
    let f = tracker_fixture(&[("README.md", "hi\n")]).await;
    account(&f.ctx, "alice", None).await;
    account(&f.ctx, "stranger", None).await;
    let dev = account(&f.ctx, "dev", None).await.uid;
    let bob = account(&f.ctx, "bob", None).await.uid;
    grant(&f, "dev", Some(Permission::Developer)).await;
    grant(&f, "bob", Some(Permission::Reporter)).await;
    issue::create(&f.tracker, &f.target, "Title", "", "alice")
        .await
        .unwrap();
    (f, actor("dev", &dev), bob)
}

#[tokio::test]
async fn asking_raises_the_reader_floor_and_a_whole_exchange_goes_through() {
    let (f, dev, bob) = fixture().await;
    let (ctx, uid, public) = (&f.ctx, &f.repo.uid, Viewer::public());
    let link = ctx.tracker.as_ref().unwrap();
    let floor = async || {
        let stored = migrations::stored_version(ctx.backend().as_ref(), &ctx.cipher).await;
        stored.unwrap().min_reader
    };
    assert!(floor().await < QUESTION_READER_FLOOR);

    let first = ask(&f, &dev, "bob").await.unwrap();
    assert_eq!(floor().await, QUESTION_READER_FLOOR);
    assert_eq!(first.to.uid, bob);
    ask(&f, &dev, "alice").await.unwrap();
    for name in ["stranger", "nobody"] {
        assert_eq!(status(ask(&f, &dev, name).await), StatusCode::BAD_REQUEST, "{name}");
    }

    let answer = AnswerQuestionRequest {
        actor: actor("bob", &bob),
        body: "This one".to_string(),
    };
    let answered = tracker_client::answer_question(link, uid, &public, (1, &first.id), &answer).await;
    assert!(matches!(answered.unwrap().state, QuestionStateDto::Answered { body, .. } if body == "This one"));

    let second = ask(&f, &dev, "bob").await.unwrap();
    let pass = ReassignQuestionRequest {
        actor: dev.clone(),
        to: "alice".to_string(),
    };
    let passed = tracker_client::reassign_question(link, uid, &public, (1, &second.id), &pass).await;
    assert_eq!(passed.unwrap().to.username, "alice");
    let withdraw = WithdrawQuestionRequest { actor: dev };
    let withdrawn = tracker_client::withdraw_question(link, uid, &public, (1, &second.id), &withdraw).await;
    assert!(matches!(withdrawn.unwrap().state, QuestionStateDto::Withdrawn { .. }));

    let query = QuestionsQuery {
        to: Some(bob),
        ..QuestionsQuery::default()
    };
    let his = tracker_client::repo_questions(link, uid, &public, &query)
        .await
        .unwrap();
    assert_eq!(his.items.len(), 1);
    let missing = tracker_client::issue_questions(link, uid, &public, 9, &query)
        .await
        .unwrap();
    assert!(missing.is_none());
}

/// Its account deleted and the name taken by somebody with the same role.
#[tokio::test]
async fn the_second_account_of_a_name_has_no_part_in_what_the_first_was_asked() {
    let (f, dev, _) = fixture().await;
    let (uid, public) = (&f.repo.uid, Viewer::public());
    let link = f.ctx.tracker.as_ref().unwrap();
    let question = ask(&f, &dev, "bob").await.unwrap();
    let access = async || {
        let query = QuestionsQuery {
            is_moderator: true,
            ..QuestionsQuery::default()
        };
        let listed = tracker_client::issue_questions(link, uid, &public, 1, &query).await;
        listed.unwrap().unwrap().items[0].recipient_has_access
    };
    assert_eq!(access().await, Some(true));

    user::delete(&f.ctx, "bob").await.unwrap();
    assert_eq!(access().await, Some(false));
    let second = account(&f.ctx, "bob", None).await.uid;
    grant(&f, "bob", Some(Permission::Reporter)).await;
    assert_eq!(access().await, Some(false));

    let answer = AnswerQuestionRequest {
        actor: actor("bob", &second),
        body: "Me".to_string(),
    };
    let answered = tracker_client::answer_question(link, uid, &public, (1, &question.id), &answer).await;
    assert_eq!(status(answered), StatusCode::FORBIDDEN);
}

/// `alice` and `carol`, author and assignee with no role, may ask and, `alice`, be
/// asked; the next accounts of those names may not.
#[tokio::test]
async fn whoever_takes_the_name_of_an_author_or_an_assignee_neither_asks_nor_is_asked() {
    let (f, dev, _) = fixture().await;
    let carol = account(&f.ctx, "carol", None).await.uid;
    grant(&f, "carol", Some(Permission::Reporter)).await;
    let (alice, _etag) = access::get_user(f.ctx.backend().as_ref(), &f.ctx.cipher, "alice")
        .await
        .unwrap();
    let alice = alice.unwrap().uid;
    let link = f.ctx.tracker.as_ref().unwrap();
    let filed = CreateIssueRequest {
        title: "Filed over the route".to_string(),
        actor: "alice".to_string(),
        assignees: vec!["carol".to_string()],
        ..serde_json::from_value(serde_json::json!({ "title": "", "body": "", "actor": "", "actor_uid": alice }))
            .unwrap()
    };
    let public = Viewer::public();
    let number = tracker_client::create_issue(link, &f.repo.uid, &public, &filed)
        .await
        .unwrap()
        .number;
    let ask = async |by: &QuestionActor, to: &str| {
        let request = AskQuestionRequest {
            actor: by.clone(),
            to: to.to_string(),
            body: "Which one?".to_string(),
        };
        tracker_client::ask_question(&f.ctx, link, &f.repo.uid, &public, number, &request).await
    };
    for by in [actor("alice", &alice), actor("carol", &carol)] {
        ask(&by, "bob").await.unwrap();
    }
    ask(&dev, "alice").await.unwrap();

    for name in ["alice", "carol"] {
        user::delete(&f.ctx, name).await.unwrap();
        let second = account(&f.ctx, name, None).await.uid;
        let asked = ask(&actor(name, &second), "bob").await;
        assert_eq!(status(asked), StatusCode::FORBIDDEN, "{name}");
        assert_eq!(status(ask(&dev, name).await), StatusCode::BAD_REQUEST, "{name}");
    }
}
