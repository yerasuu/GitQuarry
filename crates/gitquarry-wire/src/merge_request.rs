use crate::ipc::json_response;
use crate::uid::Uid;
use crate::{next_before_in, omitted_in, unreadable_in, with_next_before, with_omitted, with_unreadable};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub enum MrStatus {
    #[default]
    Open,
    Closed,
    Merged,
}

/// How an MR's commits land on its target branch. `Squash`/`Rebase` both
/// still run the same conflict check ([`Squash`] via a normal 3-way merge
/// tree, [`Rebase`] per source commit) — a conflict aborts the same way
/// regardless of strategy, nothing is written until the whole thing is
/// clean.
///
/// [`Squash`]: MergeStrategy::Squash
/// [`Rebase`]: MergeStrategy::Rebase
#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
pub enum MergeStrategy {
    #[default]
    Merge,
    Squash,
    Rebase,
    /// Move the target branch to the source's tip, creating nothing — the
    /// only strategy that produces no new commit at all, so what lands is
    /// the author's own commits with the author's own signatures, since
    /// every other strategy has the server build a commit object and a
    /// server can only sign with a key of its own, never the author's
    /// private half. Only possible while the target branch is an ancestor
    /// of the source; once they diverge there is no pointer move that
    /// expresses the merge, so one of the other three has to build a commit.
    FastForward,
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct MergeRequestMeta {
    #[serde(default)]
    pub number: u64,
    #[serde(default)]
    pub title: String,
    /// Markdown, rendered the same way a release's notes / a repo's README
    /// are.
    #[serde(default)]
    pub description: String,
    /// Equal to the owning repo's own uid for a same-repo MR; a different
    /// uid (a fork's) for a cross-fork one.
    #[serde(default)]
    pub source_repo: Uid,
    #[serde(default)]
    pub source_branch: String,
    #[serde(default)]
    pub target_branch: String,
    #[serde(default)]
    pub status: MrStatus,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default)]
    pub merged_at: Option<String>,
    #[serde(default)]
    pub merged_by: Option<String>,
    #[serde(default)]
    pub merge_commit_sha: Option<String>,
    /// A draft MR can't be merged (`domain::merge_request::merge` in
    /// `gitquarry-core` bails) until `domain::merge_request::mark_ready`
    /// flips this back — same "opened but not ready to land" signal
    /// GitHub's own draft MRs give, scoped down to just the merge-blocking
    /// bit, no CI-status integration.
    #[serde(default)]
    pub is_draft: bool,
    /// Label names, same free-text-then-validate-against-`RepoConfig.labels`
    /// convention an issue's own labels field already uses — same repo-wide
    /// vocabulary, shared between issues and MRs rather than each having
    /// its own.
    #[serde(default)]
    pub labels: Vec<String>,
    /// Usernames, validated against `access::get_user` at edit time, same
    /// free-text-then-validate convention every other username field in
    /// this codebase follows.
    #[serde(default)]
    pub assignees: Vec<String>,
    /// Usernames asked to review this MR — distinct from [`MrReview`],
    /// which is a review someone actually submitted. Purely a to-do-list
    /// signal: nothing here gates who's *allowed* to submit a review.
    #[serde(default)]
    pub requested_reviewers: Vec<String>,
    /// Milestone number, same repo-wide vocabulary an issue's own
    /// `milestone` field already points into
    /// (`crate::storage::milestones` in `gitquarry-core` — this crate has
    /// no milestone type of its own, just the number). `None` back-compats
    /// PRs created before this field existed.
    #[serde(default)]
    pub milestone: Option<u64>,
    /// The account behind `author`, whose name another can take once it is
    /// deleted. `None` for one stored before this field existed, for an author on
    /// another forge, and in whatever a peer is sent. See
    /// [`crate::authorship::Signature`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author_uid: Option<Uid>,
}

/// Which side of a diff a [`CommentAnchor`]'s line number counts on: a
/// removed line only exists on the old side, an added one only on the new.
/// A context line exists on both — those anchor to [`DiffSide::New`], so a
/// comment stays put as long as the line survives.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub enum DiffSide {
    Old,
    #[default]
    New,
}

/// Where in a diff a comment hangs. Deliberately positional (path + side +
/// line), not content-addressed: it points at the diff as rendered for the
/// MR's *current* head, so a comment whose line no longer appears in that
/// diff falls back to the flat thread rather than pretending to still mark
/// a spot that moved.
#[derive(Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct CommentAnchor {
    /// Repo-relative path as the diff names it, no `a/`/`b/` prefix.
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub side: DiffSide,
    /// 1-based line number within `path` on `side`.
    #[serde(default)]
    pub line: u32,
}

#[derive(Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct MrComment {
    #[serde(default)]
    pub author: String,
    /// Markdown, rendered the same way a release's notes / a repo's README
    /// are.
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub created_at: String,
    /// `None` for a genuinely local comment; `Some(mirror_id)` for one
    /// pulled in from that external mirror — `docs/external-mirror-concept.md`
    /// Track B's anti-loop bookkeeping: the export filter ("which local
    /// comments are mine to push out") is exactly `origin.is_none()`, so an
    /// imported comment never gets echoed back to where it came from.
    /// `#[serde(default)]` so every pre-existing stored comment
    /// deserializes as `None`, same "genuinely local" meaning it always
    /// had.
    #[serde(default)]
    pub origin: Option<String>,
    /// `None` for a plain thread comment; `Some(_)` for one left on a
    /// specific diff line. `#[serde(default)]` so every comment stored
    /// before line comments existed (and every federation peer, which may
    /// not send this) reads back as a plain thread comment.
    #[serde(default)]
    pub anchor: Option<CommentAnchor>,
    /// As [`MergeRequestMeta::author_uid`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author_uid: Option<Uid>,
}

/// A reviewer's verdict on an MR. `Comment` is the neutral one — a review
/// body without a position either way, the same escape hatch GitHub's own
/// review form offers when a reviewer wants to weigh in without blocking or
/// blessing the change.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub enum ReviewVerdict {
    Approved,
    ChangesRequested,
    #[default]
    Commented,
}

/// One submitted review. Distinct from a [`MrComment`]: a comment is just
/// thread chatter, a review carries a [`ReviewVerdict`] that counts toward
/// the MR's review state. A reviewer can submit several over an MR's life —
/// only their latest one counts (see `domain::merge_request::review_summary`).
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct MrReview {
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub verdict: ReviewVerdict,
    /// Markdown, rendered the same way a [`MrComment`]'s body is. May be
    /// empty: a bare approval with nothing to say is a normal review.
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub created_at: String,
    /// The source branch's head commit the reviewer was shown, so an
    /// approval stops counting once the branch moves: otherwise a force-push
    /// lands code nobody reviewed under an approval given to other code.
    ///
    /// `None` for a review stored before this field existed, sent by a peer
    /// that predates it, or submitted while the source branch was gone.
    /// Such a review stays in the thread as history but is never current:
    /// nothing says which head it saw, so it approves nothing. A
    /// `ChangesRequested` verdict blocks regardless of this field.
    #[serde(default)]
    pub head_sha: Option<String>,
    /// The account behind `author`, whose name a new account can take once it
    /// is deleted. `None` for a review stored before this field existed, which
    /// is then only known by name, and never sent to a peer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author_uid: Option<Uid>,
}

/// One MR plus its comments, bundled — the wire shape both core's own
/// `/_api/pulls/detail` and (after the binary split) federation's
/// `/_internal/merge-requests` proxy serialize, since both sides of the
/// same cross-instance call need the identical shape.
#[derive(Debug, Serialize, Deserialize)]
pub struct MrDetail {
    #[serde(default)]
    pub mr: MergeRequestMeta,
    #[serde(default)]
    pub comments: Vec<MrComment>,
    /// `#[serde(default)]` so a peer running a build from before reviews
    /// existed still deserializes — it just reports none.
    #[serde(default)]
    pub reviews: Vec<MrReview>,
    /// The source branch's current head, which [`MrReview::head_sha`] is
    /// compared against. `None` from a peer that predates this field or
    /// when the branch is gone; a reader then counts no approval as current.
    #[serde(default)]
    pub head_sha: Option<String>,
    /// Comments and reviews the instance couldn't read and left out.
    #[serde(default)]
    pub unreadable: usize,
    /// Comments the instance left out because the thread is too large to
    /// send whole: `comments` holds the newest ones that fit. 0 from a peer
    /// that predates this field, which sends them all.
    #[serde(default)]
    pub comments_omitted: usize,
    /// As `comments_omitted`, for `reviews`. The latest review of someone may
    /// be among those left out.
    #[serde(default)]
    pub reviews_omitted: usize,
}

impl MrDetail {
    /// Most entries sent, and read from a peer, of each of the two threads.
    pub const MAX_THREAD_ENTRIES: usize = 500;
    /// Most bytes of JSON sent of each of the two threads.
    pub const MAX_THREAD_BYTES: usize = 1024 * 1024;
}

/// A repo's merge requests as another instance is given them, newest first.
/// They travel as a bare array, the rest in [`crate::UNREADABLE_HEADER`],
/// [`crate::OMITTED_HEADER`] and [`crate::NEXT_BEFORE_HEADER`].
#[derive(Debug, Default)]
pub struct MrList {
    pub items: Vec<MergeRequestMeta>,
    /// Merge requests the instance couldn't read, among those it tried.
    pub unreadable: usize,
    /// Merge requests left out for [`Self::MAX_ENTRIES`] or
    /// [`Self::MAX_BYTES`], damaged or not.
    pub omitted: usize,
    /// With some omitted, the `before` that lists the next of them.
    pub next_before: Option<u64>,
}

impl MrList {
    /// Most merge requests sent, and kept of a peer's answer.
    pub const MAX_ENTRIES: usize = 500;
    /// Most bytes of JSON sent.
    pub const MAX_BYTES: usize = 2 * 1024 * 1024;

    /// The list back from the body and headers its [`IntoResponse`] sends.
    pub fn from_parts(items: Vec<MergeRequestMeta>, headers: &HeaderMap) -> Self {
        Self {
            items,
            unreadable: unreadable_in(headers),
            omitted: omitted_in(headers),
            next_before: next_before_in(headers),
        }
    }
}

impl IntoResponse for MrList {
    fn into_response(self) -> Response {
        let response = with_unreadable(json_response(StatusCode::OK, &self.items), self.unreadable);
        with_next_before(with_omitted(response, self.omitted), self.next_before)
    }
}
