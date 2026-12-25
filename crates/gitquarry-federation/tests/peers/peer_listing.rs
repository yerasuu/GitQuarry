//! What is kept of a hostile peer's `/_api/repos`.

use gitquarry_federation::instance_client::fetch_repos;
use gitquarry_federation::validate::PeerTransport;

async fn listing(repos: serde_json::Value) -> Vec<gitquarry_wire::RepoSummary> {
    fetched(repos).await.unwrap()
}

async fn fetched(repos: serde_json::Value) -> anyhow::Result<Vec<gitquarry_wire::RepoSummary>> {
    let app = axum::Router::new().route(
        "/_api/repos",
        axum::routing::get(move || std::future::ready(axum::Json(repos.clone()))),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    fetch_repos(&url, PeerTransport::AllowInsecure).await
}

#[tokio::test]
async fn a_repo_whose_name_could_leave_its_own_path_is_dropped() {
    let named = |name: &str| serde_json::json!({ "name": name, "description": null });
    let long = "a".repeat(513);
    let kept = listing(serde_json::json!([
        named("alice/demo"),
        named("team/sub/proj_1.x~"),
        named("../../etc"),
        named("alice/../bob"),
        named("/alice/demo"),
        named("alice//demo"),
        named("alice/-rf"),
        named("alice/de mo"),
        named("alice/<b>"),
        named("alice/%2e%2e"),
        named("alice\\demo"),
        named(""),
        named(&long),
    ]))
    .await;
    let names: Vec<&str> = kept.iter().map(|repo| repo.name.as_str()).collect();
    assert_eq!(names, ["alice/demo", "team/sub/proj_1.x~"]);
}

#[tokio::test]
async fn a_huge_description_and_topic_list_are_cut() {
    let topics: Vec<String> = (0..1000).map(|i| format!("{i}-{}", "t".repeat(200))).collect();
    let kept = listing(serde_json::json!([{
        "name": "alice/demo",
        "description": format!("one\ntwo\u{202e}{}", "d".repeat(1_000_000)),
        "topics": topics,
    }]))
    .await;
    let description = kept[0].description.as_deref().unwrap();
    assert!(description.starts_with("one twod"), "{}", &description[..20]);
    assert_eq!(description.chars().count(), 500);
    assert_eq!(kept[0].topics.len(), 20);
    assert!(kept[0].topics.iter().all(|topic| topic.chars().count() <= 50));
}

#[tokio::test]
async fn a_list_of_too_many_repos_is_refused_rather_than_cut() {
    let repos = |count| serde_json::Value::from(vec![serde_json::json!({ "name": "a/b" }); count]);
    assert_eq!(listing(repos(20_000)).await.len(), 20_000);
    let refused = fetched(repos(20_001)).await.map(|kept| kept.len()).unwrap_err();
    assert!(
        refused.to_string().ends_with("listed more than 20000 repos"),
        "{refused:#}"
    );
}
