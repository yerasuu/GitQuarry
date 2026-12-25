use gitquarry_wire::RepoSummary;

#[test]
fn a_repo_entry_keeps_only_its_first_topics_in_order() {
    let topics: Vec<String> = (0..1000).rev().map(|i| format!("t{i:03}")).collect();
    let entry = serde_json::json!({ "name": "a/b", "description": null, "topics": topics }).to_string();
    let repo: RepoSummary = serde_json::from_str(&entry).unwrap();
    let kept: Vec<String> = (0..RepoSummary::MAX_TOPICS).map(|i| format!("t{i:03}")).collect();
    assert_eq!(repo.topics.into_iter().collect::<Vec<_>>(), kept);
}
