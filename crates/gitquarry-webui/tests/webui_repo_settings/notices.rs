use crate::support::*;
use gitquarry_test_support::PASSWORD;

/// Every one of these notices was fixed English text.
#[tokio::test]
async fn the_settings_notices_are_in_the_viewers_language() {
    let gq = Instance::new().await;
    gq.set_refs(&["refs/heads/main"], Some("refs/heads/main")).await;
    let root = gq.login("root").await;
    let spanish = Session {
        cookie: format!("{}; locale=es", root.cookie),
        csrf: root.csrf.clone(),
    };
    let lfs = ("lfs_max_blob_size", "50M");
    for (action, field, notice) in [
        ("set_labels", ("labels", "bug:#ff0000"), "etiquetas actualizadas."),
        ("set_topics", ("topics", "git"), "temas actualizados."),
        (
            "set_default_branch",
            ("branch", "main"),
            "rama por defecto actualizada.",
        ),
        (
            "set_protected_branches",
            ("protected", "main"),
            "ramas protegidas actualizadas.",
        ),
        (
            "set_protected_tags",
            ("protected_tags", ""),
            "tags protegidos actualizados.",
        ),
        (
            "set_required_reviewers",
            ("required_reviewers", ""),
            "revisores obligatorios actualizados.",
        ),
        ("set_lfs_max_blob_size", lfs, "límite de tamaño de LFS actualizado."),
        (
            "set_require_signed_commits",
            ("signed_required", "main"),
            "exigencia de commits firmados actualizada.",
        ),
    ] {
        let page = gq.save(&spanish, &[("conf_action", action), field]).await;
        assert!(page.body.contains(notice), "{action}: {} {}", page.status, page.body);
    }

    let fields = [
        ("conf_action", "move_repo"),
        ("reauth", PASSWORD),
        ("confirm_name", REPO),
        ("new_namespace", "alice"),
        ("new_local_name", "..."),
    ];
    let page = gq.save(&spanish, &fields).await;
    assert!(
        page.body
            .contains("el nombre tiene que tener al menos una letra o un dígito."),
        "{}",
        page.body
    );
}
