// `users` itself is a private submodule of `auth::access` (see that
// module's doc comment); its public items are re-exported at
// `auth::access::*`, which is the path visible from outside the crate.
use gitquarry_core::auth::access::*;
use gitquarry_test_support::{account, ctx, warnings};

#[test]
fn validate_username_rejects_empty_and_control_chars() {
    assert!(validate_username("alice").is_ok());
    assert!(validate_username("").is_err());
    assert!(validate_username("  ").is_err());
    assert!(validate_username("bad\nname").is_err());
}

#[test]
fn validate_username_rejects_path_separators() {
    // Usernames are literal S3 key segments now (`.conf/users/<name>.json`).
    assert!(validate_username("acme/proj").is_err());
    assert!(validate_username("acme\\proj").is_err());
}

/// The decode error of a record quotes the value it couldn't use (#1055).
#[test]
fn a_damaged_account_is_logged_by_name_and_without_what_it_holds() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let logged = warnings(|| {
        runtime.block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let ctx = ctx(dir.path());
            account(&ctx, "bob", None).await;
            let users = s3db::Collection::new(".conf/users");
            let (record, etag) = users
                .get::<serde_json::Value>(ctx.backend.as_ref(), &ctx.cipher, "bob")
                .await
                .unwrap();
            let mut record = record.unwrap();
            record["totp_recovery_codes"] = "a-recovery-code".into();
            let _ = users
                .put(ctx.backend.as_ref(), &ctx.cipher, "bob", &record, etag.as_deref())
                .await
                .unwrap();
            assert_eq!(list_all_users(&ctx.backend(), &ctx.cipher).await.unwrap().unreadable, 1);
        });
    });
    assert!(logged.contains("user bob"), "{logged}");
    assert!(!logged.contains("a-recovery-code"), "{logged}");
}

/// Whoever can push chooses the emails of the commits, so none may fail the
/// page that looks them up. The `files` engine has the shortest names.
#[tokio::test]
async fn an_email_or_author_no_account_can_have_does_not_fail_the_avatars() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let files = gitquarry_test_support::files_backend(&dir.path().join("files"));
    for backend in [ctx.backend(), files] {
        let emails = [
            "".to_string(),
            "a/../b\n".to_string(),
            "x".repeat(254),
            "x".repeat(100_000),
        ];
        let found = avatar_by_commit_email(&backend, &ctx.cipher, emails).await.unwrap();
        assert!(found.is_empty());

        let authors = ["", ".conf", "..", "a/b", "a\nb", "nobody"].map(str::to_string);
        let authors = authors.into_iter().chain(["x".repeat(100_000)]);
        let found = avatar_content_types(&backend, &ctx.cipher, authors).await.unwrap();
        assert!(found.is_empty());
    }
}
