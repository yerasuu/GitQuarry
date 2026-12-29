//! Commands that delete a credential from a bucket that keeps the copy s3db
//! archived of one deleted before: the deletion was made, so it is audited,
//! although the command fails.

use crate::federation::without_a_module;
use crate::instance::Instance;
use gitquarry_core::storage::audit;
use s3db::Collection;
use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

/// The `files` engine stores a file per key, so a read-only directory refuses
/// exactly the deletes under it.
struct Kept(PathBuf);

impl Kept {
    async fn in_collection(instance: &Instance, prefix: &str) -> Self {
        let ctx = instance.ctx().await;
        let collection = Collection::new_owned(prefix.to_string()).without_history();
        let _ = collection
            .put(ctx.backend.as_ref(), &ctx.cipher, "ghost", &"copy", None)
            .await
            .unwrap();
        collection
            .delete(ctx.backend.as_ref(), &ctx.cipher, "ghost")
            .await
            .unwrap();
        let dir = instance.bucket().join(prefix).join(".history/ghost");
        std::fs::set_permissions(&dir, Permissions::from_mode(0o555)).unwrap();
        Kept(dir)
    }
}

impl Drop for Kept {
    fn drop(&mut self) {
        let _ = std::fs::set_permissions(&self.0, Permissions::from_mode(0o755));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn what_a_command_deleted_is_audited_when_the_bucket_keeps_an_archived_copy() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::new(
        dir.path(),
        "[webhooks]\nallow_cidrs = [\"198.51.100.7/32\"]\n[federation]\ninternal_bind = \"127.0.0.1:1\"\n\
         internal_token = \"unused\"\nfederation_url = \"http://127.0.0.1:1\"\nallow_insecure_peers = true\n",
    );
    without_a_module(&instance, dir.path());
    instance.ok(&["init"], "");
    instance.ok(&["settings", "external-mirrors", "--hosts", "http://127.0.0.1"], "");
    instance.ok(&["admin", "create", "root"], "pw");
    let ctx = instance.ctx().await;
    let owner = gitquarry_core::domain::repo::resolve_owner_ref(&ctx, "root")
        .await
        .unwrap();
    let visibility = gitquarry_core::storage::entities::Visibility::Public;
    let repo = gitquarry_core::domain::repo::create(&ctx, "root/demo", None, owner, None, visibility)
        .await
        .unwrap()
        .unwrap()
        .uid;
    let first_id = |command: &[&str]| {
        let list = instance.ok(command, "");
        let row = list.lines().nth(1).unwrap_or_else(|| panic!("{list}"));
        row.split('\t').next().unwrap().to_string()
    };
    let user = ["--user", "root"];
    let of_repo = ["--repo", "root/demo"];
    let url = ["--url", "http://127.0.0.1:1/acme/demo.git"];

    instance.ok(
        &[
            "token",
            "create",
            "--label",
            "ci",
            user[0],
            user[1],
            "--repo",
            "root/demo:reporter",
            "--show",
        ],
        "",
    );
    let pat = first_id(&["token", "list", user[0], user[1]]);
    instance.ok(
        &[
            "federation",
            "token",
            "create",
            "--label",
            "f",
            user[0],
            user[1],
            "--repo",
            "root/demo",
            "--show",
        ],
        "",
    );
    let federation_token = first_id(&["federation", "token", "list", user[0], user[1]]);
    instance.ok(
        &[
            "webhook",
            "add",
            "root/demo",
            "--events",
            "push",
            "--url",
            "https://198.51.100.7/",
            "--show",
        ],
        "",
    );
    let webhook = first_id(&["webhook", "list", "root/demo"]);
    let mirror = instance.ok(&["mirror", "add", of_repo[0], of_repo[1], url[0], url[1]], "t");
    let mirror = mirror.trim();
    let publish = instance.ok(
        &[
            "publish-mirror",
            "add",
            of_repo[0],
            of_repo[1],
            url[0],
            url[1],
            "--branches",
            "main",
        ],
        "t",
    );
    let publish = publish.trim();

    // A generated secret would be printed, also by the command that then fails.
    let own = dir.path().join("secret");
    std::fs::write(&own, "a-secret-of-the-operators-own-0123\n").unwrap();
    let own = own.to_string_lossy();
    let in_repo = |collection: &str| format!("repos/{repo}/{collection}");
    let deletions: [(&str, String, Vec<&str>); 6] = [
        (
            "pat.revoke",
            ".conf/pat".into(),
            vec!["token", "revoke", &pat, user[0], user[1]],
        ),
        (
            "federation_token.revoke",
            ".conf/tokens".into(),
            vec!["federation", "token", "revoke", &federation_token, user[0], user[1]],
        ),
        (
            "webhook.rotate_secret",
            in_repo("webhooks"),
            vec!["webhook", "rotate-secret", "root/demo", &webhook, "--secret-file", &own],
        ),
        (
            "webhook.delete",
            in_repo("webhooks"),
            vec!["webhook", "remove", "root/demo", &webhook],
        ),
        (
            "mirror.delete",
            in_repo("mirrors"),
            vec!["mirror", "delete", of_repo[0], of_repo[1], "--mirror", mirror],
        ),
        (
            "publish_mirror.delete",
            in_repo("publish-mirrors"),
            vec!["publish-mirror", "delete", of_repo[0], of_repo[1], "--mirror", publish],
        ),
    ];
    for (action, collection, command) in &deletions {
        let kept = Kept::in_collection(&instance, collection).await;
        let error = instance.refused(command, "");
        drop(kept);

        let entries = audit::list_recent(&ctx.backend(), &ctx.cipher).await.unwrap();
        let count = entries.iter().filter(|e| e.action == *action).count();
        assert_eq!(count, 1, "{action}: {error}\n{entries:?}");
    }
}
