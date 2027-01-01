use super::rejection::{RejectionKind, reject};
use super::{account_named, get, not_found, require_unarchived, source_head};
use crate::app::{AppContext, ResolvedRepo};
use crate::auth::access;
use crate::auth::entities::User;
use crate::crypto::Cipher;
use crate::storage::Backend;
use crate::storage::merge_requests::{self, MrReview, ReviewVerdict};
use crate::storage::uid::Uid;
use anyhow::Result;
use gitquarry_i18n::shared::merge_request as msg;
use gitquarry_wire::PartialListing;
use gitquarry_wire::authorship::Whose;
use gitquarry_wire::time::now_stamp;
use std::collections::HashMap;

pub struct NewReview<'a> {
    pub author: &'a str,
    pub verdict: ReviewVerdict,
    pub body: &'a str,
    /// The source head the reviewer was shown ([`super::MrDiff::head_sha`]); `None`
    /// if they were shown none because the branch was gone.
    pub seen_head: Option<&'a str>,
}

/// Records a review of `number`, bound to the source head it was made on.
///
/// `Err` if the repo is archived, if `number` doesn't exist, if the author is the MR's own author
/// submitting anything but the neutral [`ReviewVerdict::Commented`] — you
/// don't get to approve your own work — or if `seen_head` is no longer the
/// source head. That last one is a rejection rather than recording the
/// review against `seen_head`: a review of a head that is already gone
/// could never count, and storing it would let the reviewer believe they
/// approved the current code. They reload and review what is there now.
pub async fn add_review(
    ctx: &AppContext,
    target: &ResolvedRepo,
    number: u64,
    new: NewReview<'_>,
    locale: gitquarry_i18n::Locale,
) -> Result<()> {
    let review = preview_review(ctx, target, number, &new, locale).await?;
    merge_requests::add_mr_review(ctx.backend().as_ref(), &ctx.cipher, &target.uid, number, &review).await?;
    crate::events::emit(
        ctx,
        crate::events::RepoEvent::MergeRequestReview {
            repo_uid: target.uid.clone(),
            number,
            author: review.author,
            verdict: review.verdict,
        },
    );
    Ok(())
}

/// The review [`add_review`] would record, after every check it runs;
/// nothing is written.
pub async fn preview_review(
    ctx: &AppContext,
    target: &ResolvedRepo,
    number: u64,
    new: &NewReview<'_>,
    locale: gitquarry_i18n::Locale,
) -> Result<MrReview> {
    require_unarchived(target, locale).await?;
    let mr = get(ctx, target, number)
        .await?
        .ok_or_else(|| not_found(number, locale))?;
    let author = account_named(ctx, new.author).await?;
    // Refused also when it can't be told, or an author could approve their own.
    let own = match &author {
        Some(user) => mr.signature().whose(&user.account()) != Whose::Others,
        None => mr.author == new.author,
    };
    if own && new.verdict != ReviewVerdict::Commented {
        return Err(reject(
            RejectionKind::NotAllowed,
            msg::cannot_review_own_merge_request(locale),
        ));
    }
    let head_sha = source_head(ctx, target, &mr).await?;
    if head_sha.as_deref() != new.seen_head {
        return Err(reject(RejectionKind::StaleHead, msg::review_of_outdated_head(locale)));
    }
    Ok(MrReview {
        author: new.author.to_string(),
        verdict: new.verdict,
        body: new.body.to_string(),
        created_at: now_stamp(),
        head_sha,
        author_uid: author.map(|user| user.uid),
    })
}

pub async fn list_reviews(ctx: &AppContext, target: &ResolvedRepo, number: u64) -> Result<Vec<MrReview>> {
    let backend = ctx.backend();
    merge_requests::list_mr_reviews(&backend, &ctx.cipher, &target.uid, number).await
}

/// [`list_reviews`] for a page that shows them: one that can't be parsed is
/// counted, and the page must say so. A merge is decided on [`list_reviews`],
/// which fails instead, since the missing one could be a request for changes.
///
/// # Errors
///
/// The listing, or a review that can't be read or decrypted.
pub async fn list_readable_reviews(
    ctx: &AppContext,
    target: &ResolvedRepo,
    number: u64,
) -> Result<PartialListing<(String, MrReview)>> {
    merge_requests::list_readable_mr_reviews(&ctx.backend(), &ctx.cipher, &target.uid, number).await
}

/// [`list_readable_reviews`] for a caller that keeps few of them, see
/// [`merge_requests::visit_readable_mr_reviews`].
///
/// # Errors
///
/// As [`list_readable_reviews`].
pub async fn visit_readable_reviews(
    ctx: &AppContext,
    target: &ResolvedRepo,
    number: u64,
    visit: impl FnMut(String, MrReview),
) -> Result<usize> {
    merge_requests::visit_readable_mr_reviews(ctx.backend().as_ref(), &ctx.cipher, &target.uid, number, visit).await
}

/// Who currently approves and who currently requests changes, both sorted
/// by username for a stable render.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ReviewSummary {
    pub approved_by: Vec<String>,
    pub changes_requested_by: Vec<String>,
}

/// Collapses a review thread to its current state: only each reviewer's
/// *latest* review counts, so someone who requested changes and later
/// approved shows up as an approval only — same semantics GitHub's own
/// review state has. A [`ReviewVerdict::Commented`] review counts for
/// neither side, but still supersedes that reviewer's earlier verdict:
/// it's an explicit "I no longer hold a position", not a no-op.
///
/// An approval counts only if it is [`review_is_current`] for `head_sha`,
/// the source head being judged: once the branch moves, every approval has
/// to be given again. A change request blocks whatever head it was made on —
/// pushing new commits is not how a request for changes gets dismissed; the
/// reviewer does that with a later review.
///
/// Everyone who reviewed is in it, with a grant on the repo or not: only
/// [`counted_reviews`] tells whose verdict counts. This is all there is to
/// show for a peer's merge request, whose accounts can't be looked up here.
pub fn review_summary(reviews: &[MrReview], head_sha: Option<&str>) -> ReviewSummary {
    let mut latest = std::collections::HashMap::new();
    for review in reviews {
        latest.insert(review.author.as_str(), review);
    }

    let mut summary = ReviewSummary::default();
    for (author, review) in latest {
        match review.verdict {
            ReviewVerdict::Approved if review_is_current(review, head_sha) => {
                summary.approved_by.push(author.to_string())
            }
            ReviewVerdict::Approved | ReviewVerdict::Commented => {}
            ReviewVerdict::ChangesRequested => summary.changes_requested_by.push(author.to_string()),
        }
    }
    summary.approved_by.sort_unstable();
    summary.changes_requested_by.sort_unstable();
    summary
}

/// The [`review_summary`] of a merge request, split by whether each verdict
/// counts.
#[derive(Debug, Default)]
pub struct CountedReviews {
    pub counted: ReviewSummary,
    /// Verdicts to show that neither approve nor block anything.
    pub discounted: ReviewSummary,
}

/// Which of `reviews` count for a merge request of `target`, whose full name
/// is `full_name`. Anyone who can read a public repo can review it, and a
/// review names its author by username, so without this a stranger could block
/// a merge for good, and a revoked reviewer, or a new account under the name of
/// a deleted one, could approve it. A review that says which account made it
/// ([`MrReview::author_uid`]) never counts for another one.
///
/// An approval counts only while its author holds a grant on the repo above
/// guest ([`access::approval_counts`]). A change request also counts from a
/// guest, from an admin and from who has the repo through `default_permission`
/// alone: they are no strangers, and a merge held back by mistake is easier to put right than one
/// that landed over their objection.
///
/// The accounts and groups are read from `backend`: a page passes
/// [`AppContext::backend`], a merge [`AppContext::latest_backend`], or it would
/// count the approval of a reviewer who has just lost their grant.
///
/// # Errors
///
/// When an account or the repo's group chain can't be read.
pub async fn counted_reviews(
    backend: &dyn Backend,
    cipher: &Cipher,
    target: &Uid,
    full_name: &str,
    reviews: &[MrReview],
    head_sha: Option<&str>,
) -> Result<CountedReviews> {
    let ReviewSummary {
        approved_by,
        changes_requested_by,
    } = review_summary(reviews, head_sha);
    // Oldest first, so this keeps the review that `review_summary` went by.
    let accounts: HashMap<&str, Option<&Uid>> = reviews
        .iter()
        .map(|review| (review.author.as_str(), review.author_uid.as_ref()))
        .collect();
    let reviewer = async |name: &str| -> Result<Option<User>> {
        let (user, _etag) = access::get_user(backend, cipher, name).await?;
        let made_by = accounts.get(name).copied().flatten();
        Ok(user.filter(|user| made_by.is_none_or(|uid| *uid == user.uid)))
    };
    let mut split = CountedReviews::default();
    for name in approved_by {
        let counts = match reviewer(&name).await? {
            Some(user) => access::approval_counts(backend, cipher, &user, full_name, target).await?,
            None => false,
        };
        split.side(counts).approved_by.push(name);
    }
    for name in changes_requested_by {
        let counts = match reviewer(&name).await? {
            Some(user) => {
                user.is_admin
                    || user.default_permission.is_some()
                    || access::holds_repo_grant(backend, cipher, &user, full_name, target).await?
            }
            None => false,
        };
        split.side(counts).changes_requested_by.push(name);
    }
    Ok(split)
}

impl CountedReviews {
    fn side(&mut self, counts: bool) -> &mut ReviewSummary {
        if counts {
            &mut self.counted
        } else {
            &mut self.discounted
        }
    }
}

/// Whether `review` was made against `head_sha`, the source head being
/// judged. A review with no recorded head (stored before reviews carried
/// one, or from a peer that doesn't send it) is never current, and nothing
/// is current against an unknown head: either way nothing proves the
/// reviewer saw this code.
pub fn review_is_current(review: &MrReview, head_sha: Option<&str>) -> bool {
    head_sha.is_some() && review.head_sha.as_deref() == head_sha
}
