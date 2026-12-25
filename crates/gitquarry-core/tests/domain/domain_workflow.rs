//! `domain::workflow::set_states` against a real repo config.

use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::domain::workflow::{format_states, set_states};
use gitquarry_core::storage::Cas;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_i18n::Locale;
use std::collections::BTreeSet;

async fn repo(dir: &std::path::Path) -> (AppContext, ResolvedRepo) {
    let ctx = gitquarry_test_support::ctx(dir);
    let repo = gitquarry_core::domain::repo::create(&ctx, "acme/proj", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    (ctx, repo)
}

fn used(ids: &[&str]) -> BTreeSet<String> {
    ids.iter().map(|id| (*id).to_string()).collect()
}

async fn stored_ids(repo: &ResolvedRepo) -> Vec<(String, bool)> {
    let (config, _) = repo.remote.get_repo_config().await.unwrap();
    config
        .effective_workflow_states()
        .iter()
        .map(|s| (s.id.clone(), s.terminal))
        .collect()
}

#[tokio::test]
async fn a_saved_workflow_replaces_the_default_pair_in_the_given_order() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, repo) = repo(dir.path()).await;
    let raw = "triage | Triage\nopen | Open\n\ndoing | In progress\nclosed | Closed | terminal\n";
    let (cas, states) = set_states(&ctx, &repo, raw, &used(&["open", "closed"]), Locale::En)
        .await
        .unwrap();
    assert_eq!(cas, Cas::Ok);
    assert_eq!(states[2].name, "In progress");
    assert_eq!(
        stored_ids(&repo).await,
        vec![
            ("triage".to_string(), false),
            ("open".to_string(), false),
            ("doing".to_string(), false),
            ("closed".to_string(), true),
        ]
    );
    assert_eq!(
        format_states(&states),
        "triage | Triage\nopen | Open\ndoing | In progress\nclosed | Closed | terminal"
    );
}

#[tokio::test]
async fn renaming_a_used_state_is_allowed() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, repo) = repo(dir.path()).await;
    let raw = "open | To do\nclosed | Done | terminal";
    let _ = set_states(&ctx, &repo, raw, &used(&["open", "closed"]), Locale::En)
        .await
        .unwrap();
    let (config, _) = repo.remote.get_repo_config().await.unwrap();
    assert_eq!(config.workflow_states[0].name, "To do");
}

#[tokio::test]
async fn deleting_a_state_an_issue_is_in_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, repo) = repo(dir.path()).await;
    let err = set_states(
        &ctx,
        &repo,
        "todo | To do\nclosed | Closed | terminal",
        &used(&["open"]),
        Locale::En,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("\"open\""), "{err:#}");
    assert_eq!(stored_ids(&repo).await[0].0, "open");
}

#[tokio::test]
async fn deleting_a_state_no_issue_is_in_is_allowed() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, repo) = repo(dir.path()).await;
    let _ = set_states(
        &ctx,
        &repo,
        "todo | To do\nclosed | Closed | terminal",
        &used(&["closed"]),
        Locale::En,
    )
    .await
    .unwrap();
    assert_eq!(stored_ids(&repo).await[0].0, "todo");
}

#[tokio::test]
async fn switching_a_used_state_between_open_and_terminal_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, repo) = repo(dir.path()).await;
    let err = set_states(
        &ctx,
        &repo,
        "open | Open | terminal\ntodo | To do\nclosed | Closed | terminal",
        &used(&["open"]),
        Locale::En,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("\"open\""), "{err:#}");
}

#[tokio::test]
async fn a_malformed_workflow_is_refused_before_anything_is_written() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, repo) = repo(dir.path()).await;
    for raw in [
        "open | Open",
        "closed | Closed | terminal",
        "open | Open\nopen | Again\nclosed | Closed | terminal",
        "Open | Open\nclosed | Closed | terminal",
        "open\nclosed | Closed | terminal",
        "open | Open | done\nclosed | Closed | terminal",
        "open | Open | | x\nclosed | Closed | terminal",
        "open | \nclosed | Closed | terminal",
        "",
    ] {
        assert!(
            set_states(&ctx, &repo, raw, &BTreeSet::new(), Locale::En)
                .await
                .is_err(),
            "{raw:?} was accepted"
        );
    }
    let (config, _) = repo.remote.get_repo_config().await.unwrap();
    assert!(config.workflow_states.is_empty());
}

#[tokio::test]
async fn more_states_than_the_cap_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, repo) = repo(dir.path()).await;
    let mut raw = String::from("closed | Closed | terminal\n");
    for i in 0..gitquarry_core::domain::workflow::MAX_WORKFLOW_STATES {
        raw.push_str(&format!("s{i} | State {i}\n"));
    }
    assert!(
        set_states(&ctx, &repo, &raw, &BTreeSet::new(), Locale::En)
            .await
            .is_err()
    );
}
