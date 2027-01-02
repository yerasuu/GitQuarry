use crate::support::*;

#[tokio::test]
async fn labels_form_shows_the_saved_value_and_pills() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    gq.save(&root, &[("conf_action", "set_labels"), ("labels", "bug:#d73a4a")])
        .await;
    let html = gq.get(&settings_url("settings_labels"), Some(&root)).await.body;
    assert!(html.contains(r#"value="bug:#d73a4a""#), "{html}");
    assert!(html.contains(r#"value="set_labels""#), "{html}");
    assert!(html.contains("#d73a4a"), "{html}");
}

#[tokio::test]
async fn a_label_too_long_is_refused_with_the_reason_and_stored_nowhere() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    let typed = format!("{}:#d73a4a", "x".repeat(101));
    let page = gq
        .save(&root, &[("conf_action", "set_labels"), ("labels", &typed)])
        .await;
    assert!(page.body.contains("a name is 1 to 100 bytes"), "{}", page.body);
    assert!(gq.config().await.labels.is_empty());
}
