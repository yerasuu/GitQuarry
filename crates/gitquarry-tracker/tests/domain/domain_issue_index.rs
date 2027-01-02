//! The issue index behind an issue page's relations and incoming mentions:
//! a view it can answer reads a handful of objects whatever the size of the
//! repo, answers exactly what the scan answers, and any state it can't
//! vouch for falls back to the scan and gets rebuilt.

use crate::common;
use crate::counting;

use common::{test_state, test_target};
use counting::CountingBackend;
use gitquarry_i18n::Locale;
use gitquarry_tracker::domain::issue::{self, RelationsEdit};
use gitquarry_tracker::state::{TrackerState, TrackerTarget};
use gitquarry_tracker::storage::issue_index;
use gitquarry_tracker::storage::issues::{self as issue_storage, IssueMeta};
use gitquarry_wire::tracker::Viewer;
use std::sync::Arc;
use std::time::Duration;

async fn counted_state(root: &std::path::Path) -> (Arc<TrackerState>, Arc<CountingBackend>) {
    let (state, _fake) = test_state(root).await;
    let counting = CountingBackend::wrap(Arc::clone(&state.backend));
    let state = Arc::new(TrackerState {
        backend: Arc::clone(&counting) as Arc<dyn s3db::Backend>,
        cipher: Arc::clone(&state.cipher),
        core: state.core.clone(),
        background: Default::default(),
    });
    (state, counting)
}

/// Writes `issue` the way a tracker without the index would: straight to
/// storage, nothing else.
async fn put_bare(state: &TrackerState, target: &TrackerTarget, issue: &IssueMeta) {
    let (_, etag) =
        issue_storage::get_issue_unfiltered(state.backend.as_ref(), &state.cipher, &target.uid, issue.number)
            .await
            .unwrap();
    let _ = issue_storage::put_issue(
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
    issue::relations(state, target, &Viewer::public(), number)
        .await
        .unwrap()
        .unwrap();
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
    let relations = issue::relations(&state, &target, &Viewer::public(), 1)
        .await
        .unwrap()
        .unwrap();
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
    let indexed = issue::relations(&state, &target, &Viewer::public(), 1)
        .await
        .unwrap()
        .unwrap();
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
        issue::relations(&state, &target, &Viewer::public(), 1).await.unwrap();
        wait_until_trusted(&state, &target).await;

        let relations = reads_for(&state, &counting, &target, 1).await;
        let before = counting.counts().gets;
        let refs = issue::merge_request_mentions(&state, &target, &Viewer::public(), 7)
            .await
            .unwrap();
        let mentions = counting.counts().gets - before;
        assert_eq!(numbers(&refs.mentioned_in.issues), vec![6]);
        costs.push((relations, mentions));
    }
    assert_eq!(costs[0], costs[1], "40 issues vs 160 issues: {costs:?}");
    // The issue, its entry, two children with theirs, a blocker and a mentioner.
    assert!(costs[0].0 <= 8, "{costs:?}");
    assert!(costs[0].1 <= 3, "{costs:?}");
}

#[tokio::test]
async fn an_entry_naming_an_issue_that_no_longer_points_back_falls_back_and_heals() {
    let dir = tempfile::tempdir().unwrap();
    let (state, counting) = counted_state(dir.path()).await;
    let target = test_target();
    seeded_repo(&state, &target, 30).await;
    issue::relations(&state, &target, &Viewer::public(), 1).await.unwrap();
    wait_until_trusted(&state, &target).await;

    // Moved out from under #1 by a writer that doesn't keep the index.
    put_bare(&state, &target, &bare(2, None, "")).await;
    let relations = issue::relations(&state, &target, &Viewer::public(), 1)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(numbers(&relations.children.issues), vec![3]);

    for _ in 0..400 {
        if reads_for(&state, &counting, &target, 1).await < 30 {
            let healed = issue::relations(&state, &target, &Viewer::public(), 1)
                .await
                .unwrap()
                .unwrap();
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
    issue::relations(&state, &target, &Viewer::public(), 1).await.unwrap();
    wait_until_trusted(&state, &target).await;

    // A new child the index never heard of: viewing the child itself is
    // what notices, since its own entry doesn't match it.
    put_bare(&state, &target, &bare(9, Some(1), "")).await;
    let child = issue::relations(&state, &target, &Viewer::public(), 9)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(numbers(&child.ancestors), vec![1]);

    for _ in 0..400 {
        let relations = issue::relations(&state, &target, &Viewer::public(), 1)
            .await
            .unwrap()
            .unwrap();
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
    issue::relations(&state, &target, &Viewer::public(), 1).await.unwrap();
    wait_until_trusted(&state, &target).await;

    // A write that died after its issue landed and before its index update.
    issue_index::mark_pending(state.backend.as_ref(), &state.cipher, &target.uid)
        .await
        .unwrap();
    put_bare(&state, &target, &bare(10, Some(1), "")).await;

    let before = counting.counts().gets;
    let relations = issue::relations(&state, &target, &Viewer::public(), 1)
        .await
        .unwrap()
        .unwrap();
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
    issue::merge_request_mentions(&state, &target, &Viewer::public(), 1)
        .await
        .unwrap();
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
        let _ = issue::edit_relations(&state, &target, &Viewer::public(), number, edit, Locale::En).await;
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
        let _ = issue::edit(&state, &target, &Viewer::public(), number, edit, Locale::En)
            .await
            .unwrap();
    }
    assert!(index_state(&state, &target).await.trusted());

    let mut indexed = Vec::new();
    for number in 1..=SIZE {
        assert!(
            reads_for(&state, &counting, &target, number).await < SIZE as usize,
            "#{number} was answered by a scan"
        );
        let relations = issue::relations(&state, &target, &Viewer::public(), number)
            .await
            .unwrap()
            .unwrap();
        let mentions = issue::merge_request_mentions(&state, &target, &Viewer::public(), number)
            .await
            .unwrap();
        indexed.push(format!("{relations:?} {mentions:?}"));
    }

    // A pending marker of a write still in flight makes every view scan
    // without asking for a rebuild.
    let marker = issue_index::mark_pending(state.backend.as_ref(), &state.cipher, &target.uid)
        .await
        .unwrap();
    for number in 1..=SIZE {
        let relations = issue::relations(&state, &target, &Viewer::public(), number)
            .await
            .unwrap()
            .unwrap();
        let mentions = issue::merge_request_mentions(&state, &target, &Viewer::public(), number)
            .await
            .unwrap();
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

fn index_key(target: &TrackerTarget, collection: &str, name: &str) -> String {
    s3db::Collection::new_owned(format!("repos/{}/issue-index/{collection}", target.uid))
        .key(name)
        .unwrap()
}

async fn overwrite(state: &TrackerState, key: &str, body: Vec<u8>) {
    let (_, etag) = state.backend.get(key).await.unwrap();
    let _ = state.backend.put_cas(key, body, etag.as_deref()).await.unwrap();
}

/// The views of [`seeded_repo`]'s #1 and !7 are right; whether both came from
/// the index.
async fn right_from_the_index(state: &TrackerState, counting: &CountingBackend, target: &TrackerTarget) -> [bool; 2] {
    let start = counting.counts().gets;
    let around = issue::relations(state, target, &Viewer::public(), 1)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(numbers(&around.children.issues), [2, 3]);
    let middle = counting.counts().gets;
    let refs = issue::merge_request_mentions(state, target, &Viewer::public(), 7)
        .await
        .unwrap();
    assert_eq!(numbers(&refs.mentioned_in.issues), [6]);
    [middle - start < 30, counting.counts().gets - middle < 30]
}

/// Such an entry made every view of its page scan for good: nothing asked for
/// a rebuild, and one asked for by something else failed on it (#939).
#[tokio::test]
async fn an_entry_that_does_not_parse_falls_back_and_heals() {
    for (collection, name) in [("issues", "1"), ("merge-requests", "7")] {
        let dir = tempfile::tempdir().unwrap();
        let (state, counting) = counted_state(dir.path()).await;
        let target = test_target();
        seeded_repo(&state, &target, 30).await;
        issue::relations(&state, &target, &Viewer::public(), 1).await.unwrap();
        wait_until_trusted(&state, &target).await;
        let key = index_key(&target, collection, name);
        let junk = state
            .cipher
            .seal(&key, b"\xff", s3db_crypto::CompressionStrategy::None)
            .unwrap();
        overwrite(&state, &key, junk).await;

        let mut healed = false;
        for _ in 0..400 {
            if right_from_the_index(&state, &counting, &target).await == [true, true] {
                healed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(healed, "{collection}: views scan for good");
    }
}

/// Failing to decrypt means the wrong key or a swapped object, never something
/// to write over: not by a view, nor by a rebuild, which finds entries it wants
/// to rewrite (#1, !7) and one it has no use for (#900).
#[tokio::test]
async fn an_entry_that_does_not_decrypt_is_left_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let (state, counting) = counted_state(dir.path()).await;
    let target = test_target();
    seeded_repo(&state, &target, 30).await;
    issue::relations(&state, &target, &Viewer::public(), 1).await.unwrap();
    wait_until_trusted(&state, &target).await;
    let foreign = b"sealed with some other key".to_vec();
    let keys = [("issues", "1"), ("merge-requests", "7"), ("issues", "900")]
        .map(|(collection, name)| index_key(&target, collection, name));
    for key in &keys {
        overwrite(&state, key, foreign.clone()).await;
    }

    assert_eq!(right_from_the_index(&state, &counting, &target).await, [false, false]);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(index_state(&state, &target).await.trusted(), "a view gave the index up");

    issue_index::set_built(state.backend.as_ref(), &state.cipher, &target.uid, false)
        .await
        .unwrap();
    issue::relations(&state, &target, &Viewer::public(), 1).await.unwrap();
    wait_until_trusted(&state, &target).await;
    assert_eq!(right_from_the_index(&state, &counting, &target).await, [false, false]);
    assert!(
        reads_for(&state, &counting, &target, 8).await < 30,
        "the rest lost its index"
    );
    for key in &keys {
        assert_eq!(state.backend.get(key).await.unwrap().0, foreign, "{key}");
    }
}

/// The bucket it wraps, where `key` can't be read.
#[derive(Debug)]
struct FailingReads {
    inner: Arc<dyn s3db::Backend>,
    key: String,
}

#[async_trait::async_trait]
impl s3db::Backend for FailingReads {
    async fn get(&self, key: &str) -> anyhow::Result<(Vec<u8>, Option<String>)> {
        anyhow::ensure!(key != self.key, "the store is having a bad day");
        self.inner.get(key).await
    }
    async fn put_cas(&self, key: &str, body: Vec<u8>, expected_etag: Option<&str>) -> anyhow::Result<s3db::Cas> {
        self.inner.put_cas(key, body, expected_etag).await
    }
    async fn delete(&self, key: &str) -> anyhow::Result<s3db::DeleteOutcome> {
        self.inner.delete(key).await
    }
    async fn delete_many(&self, keys: &[String]) -> anyhow::Result<s3db::DeleteOutcome> {
        self.inner.delete_many(keys).await
    }
    async fn list_prefix(&self, prefix: &str) -> anyhow::Result<Vec<(String, u64)>> {
        self.inner.list_prefix(prefix).await
    }
    async fn put_stream(&self, key: &str, source: &std::path::Path) -> anyhow::Result<()> {
        self.inner.put_stream(key, source).await
    }
    async fn get_stream(&self, key: &str, dest: &std::path::Path) -> anyhow::Result<()> {
        self.inner.get_stream(key, dest).await
    }
    async fn get_range(&self, key: &str, offset: u64, len: u64) -> anyhow::Result<Vec<u8>> {
        self.inner.get_range(key, offset, len).await
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// A store having a bad moment is no reason to throw the index away.
#[tokio::test]
async fn an_entry_the_store_fails_to_read_does_not_take_the_index_down() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _counting) = counted_state(dir.path()).await;
    let target = test_target();
    seeded_repo(&state, &target, 30).await;
    issue::relations(&state, &target, &Viewer::public(), 1).await.unwrap();
    wait_until_trusted(&state, &target).await;

    let key = index_key(&target, "issues", "1");
    let failing = TrackerState {
        backend: Arc::new(FailingReads {
            inner: Arc::clone(&state.backend),
            key,
        }),
        cipher: Arc::clone(&state.cipher),
        core: state.core.clone(),
        background: Default::default(),
    };
    let around = issue::relations(&failing, &target, &Viewer::public(), 1)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(numbers(&around.children.issues), [2, 3]);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(index_state(&state, &target).await.trusted(), "the index was given up");
}
