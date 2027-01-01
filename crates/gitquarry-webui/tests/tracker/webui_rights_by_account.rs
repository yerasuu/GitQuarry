#![cfg(feature = "tracker")]
//! What an author may do belongs to their account: whoever takes the name once it
//! is deleted may do none of it, nor is offered it.

use axum::Router;
use gitquarry_core::auth::domain::user;
use gitquarry_core::domain::merge_request::{self, NewMergeRequest};
use gitquarry_core::storage::merge_requests::MrStatus;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Session, TrackerFixture, created_on, git, tracker_fixture};
use gitquarry_tracker::domain::issue;
use gitquarry_tracker::storage::issues::{IssueStatus, list_issue_comments};
use gitquarry_wire::tracker::Viewer;
use std::sync::Arc;

const MR_COMMENT: &str = "on the merge request";
const ISSUE_COMMENT: &str = "on the issue";

/// The public `team/proj`, where `alice` holds no role.
struct Lab {
    f: TrackerFixture,
    app: Router,
}

async fn lab() -> Lab {
    let f = tracker_fixture(&[("a.txt", "a\n")]).await;
    git(f.work.path(), &["checkout", "--quiet", "-b", "feature"]).await;
    f.work.commit(&[("a.txt", "a\nb\n")], "add b").await;
    f.work.push(&f.repo, "refs/heads/main").await;
    gitquarry_test_support::user(&f.ctx, "root", true).await;
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    Lab { f, app }
}

impl Lab {
    /// Merge request 1, with a comment, as `alice`.
    async fn merge_request(&self) {
        let (ctx, repo) = (&self.f.ctx, &self.f.repo);
        let new = NewMergeRequest {
            source_repo: &repo.uid,
            source_branch: "feature",
            target_branch: "main",
            title: "Add b",
            description: "d",
            author: "alice",
        };
        merge_request::create(ctx, repo, new, Locale::En).await.unwrap();
        merge_request::add_comment(ctx, repo, 1, "alice", MR_COMMENT, Locale::En)
            .await
            .unwrap();
    }

    /// Issue 1, with a comment, filed on the pages by `alice`.
    async fn file_as(&self, alice: &Session) {
        let repo = ("repo", "team/proj");
        alice.post(&self.app, "/_issues", &[repo, ("title", "Bug")]).await;
        let comment = [repo, ("number", "1"), ("body", ISSUE_COMMENT)];
        alice.post(&self.app, "/_issues/comment", &comment).await;
        assert_eq!(self.issue_comments().await, [ISSUE_COMMENT]);
    }

    /// Issue 1, with a comment, as stored when a record only had a name.
    async fn file_by_name(&self) {
        let (tracker, target) = (&self.f.tracker, &self.f.target);
        issue::create(tracker, target, "Bug", "b", "alice").await.unwrap();
        issue::add_comment(
            tracker,
            target,
            &Viewer::public(),
            1,
            "alice",
            ISSUE_COMMENT,
            Locale::En,
        )
        .await
        .unwrap();
    }

    async fn issue_comments(&self) -> Vec<String> {
        let comments = issue::list_comments_unfiltered(&self.f.tracker, &self.f.target, 1).await;
        comments
            .unwrap()
            .into_iter()
            .map(|(_id, comment)| comment.body)
            .collect()
    }

    async fn mr_comments(&self) -> Vec<String> {
        let comments = merge_request::list_comments(&self.f.ctx, &self.f.repo, 1).await;
        comments
            .unwrap()
            .into_iter()
            .map(|(_id, comment)| comment.body)
            .collect()
    }

    /// Tries all that the author of both may do, each of them as its page sends
    /// it, and answers which went through.
    async fn done_by(&self, alice: &Session) -> Vec<&'static str> {
        let (f, app) = (&self.f, &self.app);
        let (issue_comment, _) = issue::list_comments_unfiltered(&f.tracker, &f.target, 1)
            .await
            .unwrap()
            .remove(0);
        let (mr_comment, _) = merge_request::list_comments(&f.ctx, &f.repo, 1)
            .await
            .unwrap()
            .remove(0);
        let (repo, number) = (("repo", "team/proj"), ("number", "1"));
        let uid = ("repo_uid", f.repo.uid.as_str());
        let mut done = Vec::new();

        let page = alice.get(app, "/team/proj?view=issue&number=1").await.body;
        for (action, offer) in [
            ("/_issues/close", "closing the issue is offered"),
            ("/_issues/comment/edit", "editing the issue comment is offered"),
            ("/_issues/comment/delete", "deleting the issue comment is offered"),
        ] {
            if page.contains(&format!(r#"action="{action}""#)) {
                done.push(offer);
            }
        }
        let page = alice.get(app, "/team/proj?view=merge&number=1").await.body;
        for (action, offer) in [
            ("close", "closing the merge request is offered"),
            ("comment_edit", "editing the merge request comment is offered"),
            ("comment_delete", "deleting the merge request comment is offered"),
        ] {
            if page.contains(&format!(r#"action="/_merges/{action}/team/proj""#)) {
                done.push(offer);
            }
        }

        let edit = [repo, number, ("comment_id", &issue_comment), ("body", "changed")];
        alice.post(app, "/_issues/comment/edit", &edit).await;
        if self.issue_comments().await == ["changed"] {
            done.push("edit the issue comment");
        }
        alice.post(app, "/_issues/comment/delete", &edit[..3]).await;
        if self.issue_comments().await.is_empty() {
            done.push("delete the issue comment");
        }
        alice.post(app, "/_issues/close", &[repo, number]).await;
        let closed = issue::get_unfiltered(&f.tracker, &f.target, 1).await.unwrap().unwrap();
        if closed.status == IssueStatus::Closed {
            done.push("close the issue");
        }

        let edit = [uid, number, ("comment_id", &mr_comment), ("body", "changed")];
        alice.post(app, "/_merges/comment_edit/team/proj", &edit).await;
        if self.mr_comments().await == ["changed"] {
            done.push("edit the merge request comment");
        }
        alice.post(app, "/_merges/comment_delete/team/proj", &edit[..3]).await;
        if self.mr_comments().await.is_empty() {
            done.push("delete the merge request comment");
        }
        alice.post(app, "/_merges/close/team/proj", &[uid, number]).await;
        let closed = merge_request::get(&f.ctx, &f.repo, 1).await.unwrap().unwrap();
        if closed.status == MrStatus::Closed {
            done.push("close the merge request");
        }
        done
    }
}

const ALL: [&str; 12] = [
    "closing the issue is offered",
    "editing the issue comment is offered",
    "deleting the issue comment is offered",
    "closing the merge request is offered",
    "editing the merge request comment is offered",
    "deleting the merge request comment is offered",
    "edit the issue comment",
    "delete the issue comment",
    "close the issue",
    "edit the merge request comment",
    "delete the merge request comment",
    "close the merge request",
];

/// Under the date of the first one too, which is what would tell them apart in
/// a record with no account.
#[tokio::test]
async fn whoever_takes_the_name_of_an_author_has_none_of_their_rights() {
    for taken in [false, true] {
        let lab = lab().await;
        gitquarry_test_support::user(&lab.f.ctx, "alice", false).await;
        let mut alice = Session::login(&lab.app, "alice").await;
        lab.file_as(&alice).await;
        lab.merge_request().await;
        if taken {
            user::delete(&lab.f.ctx, "alice").await.unwrap();
            gitquarry_test_support::user(&lab.f.ctx, "alice", false).await;
            alice = Session::login(&lab.app, "alice").await;
        }
        let done = lab.done_by(&alice).await;
        assert_eq!(done, if taken { &[][..] } else { &ALL[..] }, "taken: {taken}");
    }
}

/// Only an account known to be older than such a record has to be its author's.
#[tokio::test]
async fn a_record_with_only_a_name_is_of_an_account_that_was_there_before_it() {
    for (created_at, theirs) in [
        (Some("2020-01-01T00:00:00Z"), true),
        (Some("2999-01-01T00:00:00Z"), false),
        (None, false),
    ] {
        let lab = lab().await;
        lab.file_by_name().await;
        lab.merge_request().await;
        gitquarry_test_support::user(&lab.f.ctx, "alice", false).await;
        created_on(&lab.f.ctx, "alice", created_at).await;
        let alice = Session::login(&lab.app, "alice").await;
        let done = lab.done_by(&alice).await;
        assert_eq!(done, if theirs { &ALL[..] } else { &[][..] }, "created: {created_at:?}");
    }
}

/// An assignee has no rights on a public issue besides asking, which
/// `tracker_questions` covers: this is that the account is recorded.
#[tokio::test]
async fn an_issue_and_its_comments_record_the_account_behind_each_name() {
    let lab = lab().await;
    gitquarry_test_support::user(&lab.f.ctx, "alice", false).await;
    let alice = Session::login(&lab.app, "alice").await;
    lab.file_as(&alice).await;
    let ctx = &lab.f.ctx;
    let (account, _etag) = gitquarry_core::auth::access::get_user(ctx.backend().as_ref(), &ctx.cipher, "alice")
        .await
        .unwrap();
    let uid = account.unwrap().uid;
    let stored = issue::get_unfiltered(&lab.f.tracker, &lab.f.target, 1).await.unwrap();
    assert_eq!(stored.unwrap().author_uid.as_ref(), Some(&uid));
    let comments = list_issue_comments(&lab.f.tracker.backend, &lab.f.tracker.cipher, &lab.f.repo.uid, 1).await;
    assert_eq!(comments.unwrap()[0].1.author_uid.as_ref(), Some(&uid));
}
