//! The issue index behind an issue page's relations and incoming mentions:
//! a view it can answer reads a handful of objects whatever the size of the
//! repo, answers exactly what the scan answers, and any state it can't
//! vouch for falls back to the scan and gets rebuilt.

mod common;
mod counting;

use common::{test_state, test_target};
use counting::CountingBackend;
use gitquarry_i18n::Locale;
use gitquarry_tracker::domain::issue::{self, RelationsEdit};
use gitquarry_tracker::state::{TrackerState, TrackerTarget};
use gitquarry_tracker::storage::issue_index;
use gitquarry_tracker::storage::issues::{self as issue_storage, IssueMeta};
use std::sync::Arc;
use std::time::Duration;

async fn counted_state(root: &std::path::Path) -> (Arc<TrackerState>, Arc<CountingBackend>) {
    let (state, _fake) = test_state(root).await;
    let counting = CountingBackend::wrap(Arc::clone(&state.backend));
    let state = Arc::new(TrackerState {
        backend: Arc::clone(&counting) as Arc<dyn s3db::Backend>,
        cipher: Arc::clone(&state.cipher),
        core: state.core.clone(),
    });
    (state, counting)
}

/// Writes `issue` the way a tracker without the index would: straight to
/// storage, nothing else.
async fn put_bare(state: &TrackerState, target: &TrackerTarget, issue: &IssueMeta) {
    let (_, etag) = issue_storage::get_issue(state.backend.as_ref(), &state.cipher, &target.uid, issue.number)
        .await
        .unwrap();
    issue_storage::put_issue(
        state.backend.as_ref(),
        &state.cipher,
        &target.uid,
        issue,
        etag.as_deref(),
    )
    .await
    .unwrap();
}

fn bare(number: u64, parent: Option<u64>, body: &str) -> IssueMeta {
    IssueMeta {
        number,
        title: format!("issue {number}"),
        body: body.to_string(),
        parent,
        ..IssueMeta::default()
    }
}

async fn index_state(state: &TrackerState, target: &TrackerTarget) -> issue_index::IndexState {
    issue_index::read_state(state.backend.as_ref(), &target.uid)
        .await
        .unwrap()
}

/// Views of an unbuilt index start its rebuild in the background; this
/// waits for it.
async fn wait_until_trusted(state: &TrackerState, target: &TrackerTarget) {
    for _ in 0..400 {
        if index_state(state, target).await.trusted() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("the issue index was never rebuilt");
}

/// Reads one relations view costs.
async fn reads_for(state: &TrackerState, counting: &CountingBackend, target: &TrackerTarget, number: u64) -> usize {
    let before = counting.counts().gets;
    issue::relations(state, target, number).await.unwrap().unwrap();
    counting.counts().gets - before
}

fn numbers(refs: &[issue::IssueRef]) -> Vec<u64> {
    refs.iter().map(|r| r.number).collect()
}

/// A repo of `size` bare issues where #1 has children #2 and #3, is blocked
/// by #4 (on #4's side only) and is mentioned by #5, and #6 mentions merge
/// request !7.
async fn seeded_repo(state: &TrackerState, target: &TrackerTarget, size: u64) {
    for number in 1..=size {
        let mut issue = match number {
            2 | 3 => bare(number, Some(1), ""),
            5 => bare(number, None, "see #1"),
            6 => bare(number, None, "after !7 lands"),
            _ => bare(number, None, ""),
        };
        if number == 4 {
            issue.blocks = vec![1];
        }
        put_bare(state, target, &issue).await;
    }
}

#[tokio::test]
async fn a_repo_with_no_index_answers_by_scan_and_then_builds_one() {
    let dir = tempfile::tempdir().unwrap();
    let (state, counting) = counted_state(dir.path()).await;
    let target = test_target();
    seeded_repo(&state, &target, 60).await;
    assert!(!index_state(&state, &target).await.built);

    let scanned = reads_for(&state, &counting, &target, 1).await;
    let relations = issue::relations(&state, &target, 1).await.unwrap().unwrap();
    assert_eq!(numbers(&relations.children.issues), vec![2, 3]);
    assert_eq!(numbers(&relations.blocked_by), vec![4]);
    assert_eq!(numbers(&relations.mentioned_in.issues), vec![5]);
    assert!(scanned >= 60, "{scanned} reads for a scan of 60 issues");
    // The view's scan and the rebuild it started, 32 reads in flight each.
    assert!(
        counting.counts().max_in_flight <= 64,
        "{}",
        counting.counts().max_in_flight
    );

    wait_until_trusted(&state, &target).await;
    let indexed = issue::relations(&state, &target, 1).await.unwrap().unwrap();
    assert_eq!(format!("{relations:?}"), format!("{indexed:?}"));
}

#[tokio::test]
async fn an_indexed_view_reads_the_same_few_objects_however_many_issues_there_are() {
    let mut costs = Vec::new();
    for size in [40, 160] {
        let dir = tempfile::tempdir().unwrap();
        let (state, counting) = counted_state(dir.path()).await;
        let target = test_target();
        seeded_repo(&state, &target, size).await;
        issue::relations(&state, &target, 1).await.unwrap();
        wait_until_trusted(&state, &target).await;

        let relations = reads_for(&state, &counting, &target, 1).await;
        let before = counting.counts().gets;
        let refs = issue::merge_request_mentions(&state, &target, 7).await.unwrap();
        let mentions = counting.counts().gets - before;
        assert_eq!(numbers(&refs.mentioned_in.issues), vec![6]);
        costs.push((relations, mentions));
    }
    assert_eq!(costs[0], costs[1], "40 issues vs 160 issues: {costs:?}");
    // The issue, its entry, two children, a blocker and a mentioner.
    assert!(costs[0].0 <= 8, "{costs:?}");
    assert!(costs[0].1 <= 3, "{costs:?}");
}

#[tokio::test]
async fn an_entry_naming_an_issue_that_no_longer_points_back_falls_back_and_heals() {
    let dir = tempfile::tempdir().unwrap();
    let (state, counting) = counted_state(dir.path()).await;
    let target = test_target();
    seeded_repo(&state, &target, 30).await;
    issue::relations(&state, &target, 1).await.unwrap();
    wait_until_trusted(&state, &target).await;

    // Moved out from under #1 by a writer that doesn't keep the index.
    put_bare(&state, &target, &bare(2, None, "")).await;
    let relations = issue::relations(&state, &target, 1).await.unwrap().unwrap();
    assert_eq!(numbers(&relations.children.issues), vec![3]);

    for _ in 0..400 {
        if reads_for(&state, &counting, &target, 1).await < 30 {
            let healed = issue::relations(&state, &target, 1).await.unwrap().unwrap();
            assert_eq!(numbers(&healed.children.issues), vec![3]);
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("the index never healed");
}

#[tokio::test]
async fn an_issue_whose_entry_disagrees_with_it_falls_back_and_heals() {
    let dir = tempfile::tempdir().unwrap();
    let (state, counting) = counted_state(dir.path()).await;
    let target = test_target();
    seeded_repo(&state, &target, 30).await;
    issue::relations(&state, &target, 1).await.unwrap();
    wait_until_trusted(&state, &target).await;

    // A new child the index never heard of: viewing the child itself is
    // what notices, since its own entry doesn't match it.
    put_bare(&state, &target, &bare(9, Some(1), "")).await;
    let child = issue::relations(&state, &target, 9).await.unwrap().unwrap();
    assert_eq!(numbers(&child.ancestors), vec![1]);

    for _ in 0..400 {
        let relations = issue::relations(&state, &target, 1).await.unwrap().unwrap();
        if numbers(&relations.children.issues) == vec![2, 3, 9] && reads_for(&state, &counting, &target, 1).await < 30 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("the index never learned about #9");
}

#[tokio::test]
async fn a_write_left_pending_makes_views_scan() {
    let dir = tempfile::tempdir().unwrap();
    let (state, counting) = counted_state(dir.path()).await;
    let target = test_target();
    seeded_repo(&state, &target, 30).await;
    issue::relations(&state, &target, 1).await.unwrap();
    wait_until_trusted(&state, &target).await;

    // A write that died after its issue landed and before its index update.
    issue_index::mark_pending(state.backend.as_ref(), &state.cipher, &target.uid)
        .await
        .unwrap();
    put_bare(&state, &target, &bare(10, Some(1), "")).await;

    let before = counting.counts().gets;
    let relations = issue::relations(&state, &target, 1).await.unwrap().unwrap();
    assert_eq!(numbers(&relations.children.issues), vec![2, 3, 10]);
    assert!(counting.counts().gets - before >= 30, "the view didn't scan");
}

/// A small deterministic generator, so the fixture is the same every run.
struct Lcg(u64);

impl Lcg {
    fn below(&mut self, bound: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) % bound
    }
}

#[tokio::test]
async fn indexed_answers_match_the_scan_on_a_generated_repo() {
    const SIZE: u64 = 40;
    let dir = tempfile::tempdir().unwrap();
    let (state, counting) = counted_state(dir.path()).await;
    let target = test_target();
    // Built while empty, so every write below goes through the index's
    // incremental upkeep rather than a rebuild.
    issue::merge_request_mentions(&state, &target, 1).await.unwrap();
    wait_until_trusted(&state, &target).await;

    let mut rng = Lcg(0x5eed);
    for number in 1..=SIZE {
        let mentions: Vec<String> = (0..rng.below(4))
            .map(|_| {
                let sigil = if rng.below(3) == 0 { '!' } else { '#' };
                format!("{sigil}{}", 1 + rng.below(SIZE))
            })
            .collect();
        let created = issue::create(
            &state,
            &target,
            &format!("issue {number}"),
            &mentions.join(" "),
            "alice",
        )
        .await
        .unwrap();
        assert_eq!(created.number, number);
    }
    for number in 2..=SIZE {
        let parent = (rng.below(2) == 0).then(|| 1 + rng.below(number - 1));
        let mut others: Vec<u64> = (0..rng.below(4)).map(|_| 1 + rng.below(SIZE)).collect();
        others.retain(|other| *other != number);
        others.sort_unstable();
        others.dedup();
        let split = others.len() / 2;
        let edit = RelationsEdit {
            actor: "alice",
            parent,
            blocks: &others[..split],
            blocked_by: &others[split..],
            estimate: None,
            is_moderator: true,
        };
        // A generated pair can overfill or contradict an earlier one; the
        // refusals are the edit's business, not the index's.
        let _ = issue::edit_relations(&state, &target, number, edit, Locale::En).await;
    }
    // Some bodies rewritten, so mentions are dropped as well as added.
    for number in (1..=SIZE).step_by(7) {
        let body = format!("now about #{}", 1 + rng.below(SIZE));
        let edit = issue::IssueEdit {
            actor: "alice",
            title: "rewritten",
            body: &body,
            labels_csv: "",
            assignees_csv: "",
            expected_version: None,
            milestone: None,
            fields: issue::IssueFields::default(),
        };
        issue::edit(&state, &target, number, edit, Locale::En).await.unwrap();
    }
    assert!(index_state(&state, &target).await.trusted());

    let mut indexed = Vec::new();
    for number in 1..=SIZE {
        assert!(
            reads_for(&state, &counting, &target, number).await < SIZE as usize,
            "#{number} was answered by a scan"
        );
        let relations = issue::relations(&state, &target, number).await.unwrap().unwrap();
        let mentions = issue::merge_request_mentions(&state, &target, number).await.unwrap();
        indexed.push(format!("{relations:?} {mentions:?}"));
    }

    // A pending marker of a write still in flight makes every view scan
    // without asking for a rebuild.
    let marker = issue_index::mark_pending(state.backend.as_ref(), &state.cipher, &target.uid)
        .await
        .unwrap();
    for number in 1..=SIZE {
        let relations = issue::relations(&state, &target, number).await.unwrap().unwrap();
        let mentions = issue::merge_request_mentions(&state, &target, number).await.unwrap();
        assert_eq!(
            indexed[(number - 1) as usize],
            format!("{relations:?} {mentions:?}"),
            "#{number}"
        );
    }
    issue_index::clear_pending(state.backend.as_ref(), &target.uid, &marker)
        .await
        .unwrap();
}
