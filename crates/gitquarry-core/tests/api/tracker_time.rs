//! Time on issues from core's client through a real `gitquarry-tracker` and back
//! into core's own accounts, which say who an assignee is.

use gitquarry_core::auth::domain::user;
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::domain::repo;
use gitquarry_core::migrations::{self, TIME_READER_FLOOR};
use gitquarry_core::tracker_client::{self, TrackerRefusal};
use gitquarry_i18n::Locale;
use gitquarry_test_support::{TrackerFixture, account, tracker_fixture};
use gitquarry_tracker::domain::{issue, milestone};
use gitquarry_wire::Uid;
use gitquarry_wire::tracker::{
    DeleteTimeRequest, EditTimeRequest, IssueChangeRequest, IssueFieldChange, LogTimeRequest, QuestionActor,
    TimeEntryDto, TimeQuery, Viewer,
};
use reqwest::StatusCode;

fn actor(username: &str, uid: &Uid) -> QuestionActor {
    QuestionActor {
        username: username.to_string(),
        uid: uid.clone(),
        is_moderator: username == "dev",
    }
}

async fn floor(f: &TrackerFixture) -> u32 {
    let stored = migrations::stored_version(f.ctx.backend().as_ref(), &f.ctx.cipher).await;
    stored.unwrap().min_reader
}

async fn grant(f: &TrackerFixture, name: &str, permission: Permission) {
    let set = repo::set_permission(&f.ctx, &f.repo.uid, name, Some(permission), Locale::En).await;
    assert_eq!(set.unwrap(), gitquarry_core::storage::Cas::Ok);
}

fn spending(by: &QuestionActor, minutes: u32) -> LogTimeRequest {
    LogTimeRequest {
        actor: by.clone(),
        minutes,
        day: "2026-12-30".to_string(),
        note: String::new(),
        dry_run: false,
    }
}

async fn log(f: &TrackerFixture, number: u64, request: &LogTimeRequest) -> anyhow::Result<TimeEntryDto> {
    let link = f.ctx.tracker.as_ref().unwrap();
    tracker_client::log_time(&f.ctx, link, &f.repo.uid, &Viewer::public(), number, request).await
}

async fn change(f: &TrackerFixture, change: IssueFieldChange) -> anyhow::Result<bool> {
    let link = f.ctx.tracker.as_ref().unwrap();
    let request = IssueChangeRequest {
        actor: "dev".to_string(),
        change,
        confirmed_version: None,
    };
    let public = Viewer::public();
    let send = || tracker_client::change_issue(link, &f.repo.uid, &public, 1, &request);
    tracker_client::admitting_confidential(&f.ctx, send).await
}

fn status<T: std::fmt::Debug>(result: anyhow::Result<T>) -> StatusCode {
    let error = result.expect_err("it was taken");
    error.downcast_ref::<TrackerRefusal>().expect("not a refusal").status
}

/// Issue 1 of the public `team/proj`, where `dev` is a developer and `bob`, who it
/// is assigned to, a reporter.
async fn fixture() -> (TrackerFixture, QuestionActor, QuestionActor) {
    let f = tracker_fixture(&[("README.md", "hi\n")]).await;
    let dev = account(&f.ctx, "dev", None).await.uid;
    let bob = account(&f.ctx, "bob", None).await.uid;
    grant(&f, "dev", Permission::Developer).await;
    grant(&f, "bob", Permission::Reporter).await;
    issue::create(&f.tracker, &f.target, "Title", "", "dev").await.unwrap();
    let assign = IssueFieldChange::SetAssignees(vec!["bob".to_string()]);
    assert!(change(&f, assign).await.unwrap());
    (f, actor("dev", &dev), actor("bob", &bob))
}

/// The floor never comes down, and 0.8.0 is under it: time that isn't stored must not
/// cost the way back to it.
#[tokio::test]
async fn only_time_that_is_stored_raises_the_reader_floor() {
    let (f, dev, bob) = fixture().await;
    let before = floor(&f).await;
    assert!(before < TIME_READER_FLOOR);
    let stranger = actor("stranger", &account(&f.ctx, "stranger", None).await.uid);
    for (number, request, refused) in [
        (1, spending(&dev, 0), StatusCode::BAD_REQUEST),
        (1, spending(&stranger, 5), StatusCode::FORBIDDEN),
        (9, spending(&dev, 5), StatusCode::NOT_FOUND),
    ] {
        assert_eq!(status(log(&f, number, &request).await), refused);
        assert_eq!(floor(&f).await, before);
    }
    let dry = LogTimeRequest {
        dry_run: true,
        ..spending(&bob, 5)
    };
    assert_eq!(log(&f, 1, &dry).await.unwrap().id, "");
    let none = change(&f, IssueFieldChange::SetTimeEstimate(Some(0))).await;
    assert_eq!(status(none), StatusCode::BAD_REQUEST);
    assert_eq!(floor(&f).await, before);

    log(&f, 1, &spending(&bob, 5)).await.unwrap();
    assert_eq!(floor(&f).await, TIME_READER_FLOOR);
}

#[tokio::test]
async fn a_time_estimate_raises_the_reader_floor() {
    let (f, _, _) = fixture().await;
    assert!(floor(&f).await < TIME_READER_FLOOR);
    assert!(change(&f, IssueFieldChange::SetTimeEstimate(Some(60))).await.unwrap());
    assert_eq!(floor(&f).await, TIME_READER_FLOOR);
}

#[tokio::test]
async fn time_goes_from_logged_to_deleted_and_adds_up_in_its_milestone() {
    let (f, dev, bob) = fixture().await;
    let (uid, public) = (&f.repo.uid, Viewer::public());
    let link = f.ctx.tracker.as_ref().unwrap();
    milestone::create(&f.tracker, &f.target, "v1", "", "", "")
        .await
        .unwrap();
    assert!(change(&f, IssueFieldChange::SetMilestone(Some(1))).await.unwrap());
    assert!(change(&f, IssueFieldChange::SetTimeEstimate(Some(60))).await.unwrap());
    let devs = log(&f, 1, &spending(&dev, 10)).await.unwrap();
    let bobs = log(&f, 1, &spending(&bob, 20)).await.unwrap();

    let his = TimeQuery {
        uid: Some(bob.uid.clone()),
        is_moderator: false,
    };
    let read = async |number: u64| {
        tracker_client::issue_time(link, uid, &public, number, &his)
            .await
            .unwrap()
    };
    let time = read(1).await.unwrap();
    assert_eq!((time.spent, time.estimate), (30, Some(60)));
    assert_eq!(time.entries, std::slice::from_ref(&bobs));
    assert!(read(9).await.is_none());

    let edit = EditTimeRequest {
        actor: bob.clone(),
        minutes: Some(25),
        day: None,
        note: None,
        dry_run: false,
    };
    let edited = tracker_client::edit_time(link, uid, &public, (1, &bobs.id), &edit).await;
    assert_eq!(edited.unwrap().minutes, 25);
    let delete = |by: &QuestionActor| DeleteTimeRequest {
        actor: by.clone(),
        dry_run: false,
    };
    let refused = tracker_client::delete_time(link, uid, &public, (1, &devs.id), &delete(&bob)).await;
    assert_eq!(status(refused), StatusCode::NOT_FOUND);
    let all = tracker_client::list_milestones_with_time(link, uid, &public)
        .await
        .unwrap();
    let total = all.items[0].time.unwrap();
    assert_eq!((total.spent, total.estimated, total.without_estimate), (35, 60, 0));
    let gone = tracker_client::delete_time(link, uid, &public, (1, &bobs.id), &delete(&dev)).await;
    assert_eq!(gone.unwrap().person.uid, bob.uid);
    let one = tracker_client::get_milestone_with_time(link, uid, &public, 1).await;
    let one = one.unwrap().unwrap();
    assert_eq!((one.time.unwrap().spent, one.open_issues), (10, 1));
}

/// The account of an assignee is deleted and the name taken by somebody else.
#[tokio::test]
async fn whoever_takes_the_name_of_an_assignee_neither_logs_nor_reads_their_time() {
    let (f, _, bob) = fixture().await;
    let (uid, public) = (&f.repo.uid, Viewer::public());
    let link = f.ctx.tracker.as_ref().unwrap();
    let entry = log(&f, 1, &spending(&bob, 20)).await.unwrap();
    user::delete(&f.ctx, "bob").await.unwrap();
    let second = actor("bob", &account(&f.ctx, "bob", None).await.uid);
    grant(&f, "bob", Permission::Reporter).await;

    let logged = log(&f, 1, &spending(&second, 5)).await;
    assert_eq!(status(logged), StatusCode::FORBIDDEN);
    let delete = DeleteTimeRequest {
        actor: second.clone(),
        dry_run: false,
    };
    let deleted = tracker_client::delete_time(link, uid, &public, (1, &entry.id), &delete).await;
    assert_eq!(status(deleted), StatusCode::NOT_FOUND);
    let mine = TimeQuery {
        uid: Some(second.uid),
        is_moderator: false,
    };
    let time = tracker_client::issue_time(link, uid, &public, 1, &mine).await;
    let time = time.unwrap().unwrap();
    assert_eq!((time.spent, time.entries.len()), (20, 0));
}
