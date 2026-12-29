//! Forced sync from the mirrors tab (#296): the buttons under a difference,
//! the preview, the typed confirmation, the record with its restore button,
//! Owner tier and CSRF. The remote is a local bare repo, so the forced push
//! really lands.

use crate::support::*;
use axum::http::StatusCode;
use gitquarry_core::auth::entities::Permission;
use gitquarry_mirror_external::access::{self, ExternalMirror, RefSyncStatus};
use gitquarry_mirror_external::force::{AUDIT_REF_FORCE, list_forced};
use gitquarry_test_support::{PASSWORD, Work, git};
use std::path::{Path, PathBuf};

const SENTINEL: &str = "ghp_SENTINEL_FORCE_TOKEN_296";
const MAIN: &str = "refs/heads/main";

struct Diverged {
    gq: Instance,
    mirror_id: String,
    _dir: tempfile::TempDir,
    target: PathBuf,
    local: String,
    remote: String,
}

/// `alice/proj`'s `main` (its default branch) is `base` plus a local commit;
/// the mirror's remote has `base` plus a commit of its own.
async fn diverged() -> Diverged {
    let gq = Instance::new().await;
    let resolved = gq.resolved().await;
    let work = Work::new().await;
    work.commit(&[("f.txt", "base\n")], "base").await;
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("target.git");
    git(
        dir.path(),
        &["clone", "-q", "--bare", &work.path().to_string_lossy(), "target.git"],
    )
    .await;
    let local = work.commit(&[("f.txt", "local\n")], "local change").await;
    work.push(&resolved, MAIN).await;
    let remote_work = dir.path().join("remote-work");
    git(dir.path(), &["clone", "-q", &target.to_string_lossy(), "remote-work"]).await;
    let remote = commit_and_push(&remote_work, "remote <b>change</b>").await;

    let (mut settings, etag) =
        gitquarry_core::storage::settings::get_settings(gq.ctx.backend().as_ref(), &gq.ctx.cipher)
            .await
            .unwrap();
    settings.mirror_extra_hosts = vec!["example.invalid".to_string()];
    let _ = gitquarry_core::storage::settings::put_settings(
        gq.ctx.backend().as_ref(),
        &settings,
        etag.as_deref(),
        &gq.ctx.cipher,
    )
    .await
    .unwrap();
    let mirror = gitquarry_mirror_external::domain::create(
        &gq.ctx,
        &resolved.uid,
        ExternalMirror {
            remote_url: "https://example.invalid/acme/target.git".to_string(),
            token: gitquarry_mirror_external::publish::MirrorToken::new(SENTINEL.to_string()),
            enabled: true,
            label: "backup".to_string(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    // A fixture only: the form takes http(s) URLs alone, and pushing needs a
    // remote git can write to, so the stored record is pointed at the bare
    // repo directly.
    let collection = s3db::Collection::new_owned(format!(
        "{}/{}/mirrors",
        gitquarry_core::storage::REPOS_PREFIX,
        resolved.uid
    ));
    let (_, etag) = collection
        .get::<ExternalMirror>(gq.ctx.backend().as_ref(), &gq.ctx.cipher, &mirror.id)
        .await
        .unwrap();
    let local_url = ExternalMirror {
        remote_url: target.to_string_lossy().to_string(),
        ..mirror
    };
    let _ = collection
        .put(
            gq.ctx.backend().as_ref(),
            &gq.ctx.cipher,
            &local_url.id,
            &local_url,
            etag.as_deref(),
        )
        .await
        .unwrap();
    access::set_ref_status_with_reason(
        gq.ctx.backend().as_ref(),
        &gq.ctx.cipher,
        &resolved.uid,
        &local_url.id,
        MAIN,
        RefSyncStatus::Diverged,
        None,
    )
    .await
    .unwrap();
    Diverged {
        gq,
        mirror_id: local_url.id,
        _dir: dir,
        target,
        local,
        remote,
    }
}

async fn commit_and_push(work: &Path, message: &str) -> String {
    std::fs::write(work.join("r.txt"), message).unwrap();
    git(work, &["add", "-A"]).await;
    git(work, &["commit", "-q", "-m", message]).await;
    git(work, &["push", "-q", "-f", "origin", "HEAD:refs/heads/main"]).await;
    git(work, &["rev-parse", "HEAD"]).await
}

impl Diverged {
    fn force<'a>(
        &'a self,
        action: &'a str,
        direction: &'a str,
        extra: &[(&'a str, &'a str)],
    ) -> Vec<(&'a str, &'a str)> {
        let mut fields = vec![
            ("conf_action", action),
            ("reauth", PASSWORD),
            ("mirror_id", self.mirror_id.as_str()),
            ("force_ref", MAIN),
            ("force_direction", direction),
            ("force_local_sha", self.local.as_str()),
            ("force_remote_sha", self.remote.as_str()),
        ];
        fields.extend_from_slice(extra);
        fields
    }

    fn confirmed<'a>(&'a self, direction: &'a str) -> Vec<(&'a str, &'a str)> {
        self.force(
            "apply_mirror_force",
            direction,
            &[("force_confirm_ref", MAIN), ("force_confirm_head", "1")],
        )
    }

    async fn mark_diverged(&self) {
        access::set_ref_status_with_reason(
            self.gq.ctx.backend().as_ref(),
            &self.gq.ctx.cipher,
            &self.gq.resolved().await.uid,
            &self.mirror_id,
            MAIN,
            RefSyncStatus::Diverged,
            None,
        )
        .await
        .unwrap();
    }

    async fn remote_main(&self) -> String {
        git(&self.target, &["rev-parse", MAIN]).await
    }

    async fn local_main(&self) -> Option<String> {
        let resolved = self.gq.resolved().await;
        resolved.remote.get_manifest().await.unwrap().0.refs.get(MAIN).cloned()
    }

    async fn records(&self) -> usize {
        let resolved = self.gq.resolved().await;
        list_forced(&self.gq.ctx, &resolved.uid, &self.mirror_id)
            .await
            .unwrap()
            .len()
    }

    fn unchanged_both(&self) -> (String, Option<String>) {
        (self.remote.clone(), Some(self.local.clone()))
    }
}

#[tokio::test]
async fn the_difference_offers_both_directions_and_the_preview_asks_to_type_the_name() {
    let d = diverged().await;
    let alice = d.gq.login("alice").await;
    let diff =
        d.gq.save(
            &alice,
            &[
                ("conf_action", "view_mirror_diff"),
                ("mirror_id", d.mirror_id.as_str()),
                ("diff_ref", MAIN),
            ],
        )
        .await;
    assert!(diff.body.contains(r#"value="preview_mirror_force""#), "{}", diff.body);
    assert!(diff.body.contains(r#"value="local_wins""#), "{}", diff.body);
    assert!(diff.body.contains(r#"value="remote_wins""#), "{}", diff.body);

    let page =
        d.gq.save(&alice, &d.force("preview_mirror_force", "local_wins", &[]))
            .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let body = &page.body;
    assert!(body.contains("preview computed"), "{body}");
    assert!(body.contains("the remote is overwritten"), "{body}");
    assert!(body.contains("1 commit the overwritten side loses"), "{body}");
    assert!(body.contains("remote &lt;b&gt;change&lt;/b&gt;"), "{body}");
    assert!(body.contains("default branch"), "{body}");
    assert!(body.contains(r#"name="force_confirm_ref""#), "{body}");
    assert!(body.contains(r#"value="apply_mirror_force""#), "{body}");
    assert!(!body.contains(SENTINEL), "{body}");
    assert_eq!((d.remote_main().await, d.local_main().await), d.unchanged_both());
}

#[tokio::test]
async fn confirming_overwrites_the_remote_and_the_record_restores_it() {
    let d = diverged().await;
    let alice = d.gq.login("alice").await;
    let page = d.gq.save(&alice, &d.confirmed("local_wins")).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("refs/heads/main forced"), "{}", page.body);
    assert_eq!(d.remote_main().await, d.local);
    assert!(page.body.contains(r#"value="restore_mirror_force""#), "{}", page.body);
    assert!(
        page.body.contains("--force-with-lease=refs/heads/main:"),
        "{}",
        page.body
    );
    assert!(!page.body.contains(SENTINEL), "{}", page.body);

    let audit = gitquarry_core::storage::audit::list_recent(&d.gq.ctx.backend(), &d.gq.ctx.cipher)
        .await
        .unwrap();
    let entry = audit.iter().find(|e| e.action == AUDIT_REF_FORCE).expect("audited");
    assert_eq!(entry.actor, "alice");
    assert_eq!(entry.target, REPO);
    assert!(!entry.detail.as_deref().unwrap_or("").contains(SENTINEL));

    let restored =
        d.gq.save(
            &alice,
            &[
                ("conf_action", "restore_mirror_force"),
                ("mirror_id", d.mirror_id.as_str()),
                ("restore_side", "remote"),
                ("restore_ref", MAIN),
                ("restore_sha", d.remote.as_str()),
            ],
        )
        .await;
    assert!(restored.body.contains("refs/heads/main restored"), "{}", restored.body);
    assert_eq!(d.remote_main().await, d.remote);
    assert!(restored.body.contains("restored by alice"), "{}", restored.body);
}

/// A divergence the mirror's conflict level resolved on "sync now" is listed
/// with the mirror as its author and the level that applied it, with the
/// same restore button as a user's force.
#[tokio::test]
async fn an_automatic_resolution_is_listed_with_its_level() {
    let d = diverged().await;
    let resolved = d.gq.resolved().await;
    // `main` stops being the branch `HEAD` points at, which no level
    // overwrites.
    let (mut manifest, etag) = resolved.remote.get_manifest().await.unwrap();
    manifest.head = None;
    let _ = resolved.remote.put_manifest(&manifest, etag.as_deref()).await.unwrap();
    let collection = s3db::Collection::new_owned(format!(
        "{}/{}/mirrors",
        gitquarry_core::storage::REPOS_PREFIX,
        resolved.uid
    ));
    let (mirror, etag) = collection
        .get::<ExternalMirror>(d.gq.ctx.backend().as_ref(), &d.gq.ctx.cipher, &d.mirror_id)
        .await
        .unwrap();
    let mut mirror = mirror.unwrap();
    mirror.on_diverge.branches = access::OnDiverge::LocalWins;
    let _ = collection
        .put(
            d.gq.ctx.backend().as_ref(),
            &d.gq.ctx.cipher,
            &mirror.id,
            &mirror,
            etag.as_deref(),
        )
        .await
        .unwrap();

    let alice = d.gq.login("alice").await;
    let page =
        d.gq.save(
            &alice,
            &[
                ("conf_action", "sync_mirror_now"),
                ("reauth", PASSWORD),
                ("mirror_id", d.mirror_id.as_str()),
            ],
        )
        .await;

    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(d.remote_main().await, d.local);
    assert_eq!(d.records().await, 1);
    let body = &page.body;
    assert!(
        body.contains(&format!("mirror:{}", d.mirror_id)) && body.contains("(automatic: local wins)"),
        "{body}"
    );
    assert!(body.contains(r#"value="restore_mirror_force""#), "{body}");
    assert!(!body.contains(SENTINEL), "{body}");
}

#[tokio::test]
async fn confirming_the_other_way_overwrites_this_repo() {
    let d = diverged().await;
    let alice = d.gq.login("alice").await;
    let page = d.gq.save(&alice, &d.confirmed("remote_wins")).await;
    assert!(page.body.contains("refs/heads/main forced"), "{}", page.body);
    assert_eq!(d.local_main().await, Some(d.remote.clone()));
    assert_eq!(d.remote_main().await, d.remote);
}

#[tokio::test]
async fn an_unconfirmed_force_changes_nothing_and_asks_again() {
    let d = diverged().await;
    let alice = d.gq.login("alice").await;
    for attempt in ["", "not the password"] {
        let mut fields = d.confirmed("local_wins");
        fields.retain(|(name, _)| *name != "reauth");
        fields.push(("reauth", attempt));
        let page = d.gq.save(&alice, &fields).await;
        assert!(page.body.contains("flash-err"), "{}", page.body);
        assert_eq!((d.remote_main().await, d.local_main().await), d.unchanged_both());
        assert_eq!(d.records().await, 0);
        for kept in [
            r#"value="apply_mirror_force""#,
            r#"name="force_confirm_ref" autocomplete="off" required value="refs/heads/main""#,
            r#"name="force_confirm_head" value="1" checked"#,
        ] {
            assert!(page.body.contains(kept), "{kept}: {}", page.body);
        }
        assert!(!page.body.contains("not the password"), "{}", page.body);
    }
}

#[tokio::test]
async fn a_wrong_name_or_a_missing_head_confirmation_forces_nothing() {
    let d = diverged().await;
    let alice = d.gq.login("alice").await;
    let page =
        d.gq.save(
            &alice,
            &d.force(
                "apply_mirror_force",
                "local_wins",
                &[("force_confirm_ref", "main"), ("force_confirm_head", "1")],
            ),
        )
        .await;
    assert!(page.body.contains("nothing was forced"), "{}", page.body);
    let page =
        d.gq.save(
            &alice,
            &d.force("apply_mirror_force", "local_wins", &[("force_confirm_ref", MAIN)]),
        )
        .await;
    assert!(page.body.contains("needs its own confirmation"), "{}", page.body);
    assert_eq!((d.remote_main().await, d.local_main().await), d.unchanged_both());
    assert_eq!(d.records().await, 0);
}

#[tokio::test]
async fn a_remote_that_moved_since_the_preview_is_left_alone() {
    let d = diverged().await;
    let alice = d.gq.login("alice").await;
    let remote_work = d._dir.path().join("remote-work");
    let newer = commit_and_push(&remote_work, "meanwhile").await;
    let page = d.gq.save(&alice, &d.confirmed("local_wins")).await;
    assert!(page.body.contains("the remote side changed"), "{}", page.body);
    assert_eq!(d.remote_main().await, newer);
    assert_eq!(d.records().await, 0);
}

#[tokio::test]
async fn a_protected_branch_is_refused() {
    let d = diverged().await;
    let alice = d.gq.login("alice").await;
    d.gq.save(
        &alice,
        &[("conf_action", "set_protected_branches"), ("protected", "main")],
    )
    .await;
    let page = d.gq.save(&alice, &d.confirmed("remote_wins")).await;
    assert!(
        page.body.contains("protected branch or tag is never forced"),
        "{}",
        page.body
    );
    assert_eq!((d.remote_main().await, d.local_main().await), d.unchanged_both());
}

#[tokio::test]
async fn only_the_owner_tier_may_force_and_only_with_csrf() {
    let d = diverged().await;
    d.gq.user_with_perm("maint", Permission::Maintainer).await;
    let maint = d.gq.login("maint").await;
    for fields in [
        d.force("preview_mirror_force", "local_wins", &[]),
        d.confirmed("local_wins"),
        vec![
            ("conf_action", "restore_mirror_force"),
            ("mirror_id", d.mirror_id.as_str()),
            ("restore_side", "remote"),
            ("restore_ref", MAIN),
            ("restore_sha", d.remote.as_str()),
        ],
    ] {
        assert_eq!(d.gq.save(&maint, &fields).await.status, StatusCode::FORBIDDEN);
    }
    let alice = d.gq.login("alice").await;
    let forged = Session {
        cookie: alice.cookie.clone(),
        csrf: String::new(),
    };
    assert_eq!(
        d.gq.save(&forged, &d.confirmed("local_wins")).await.status,
        StatusCode::BAD_REQUEST
    );
    assert_eq!((d.remote_main().await, d.local_main().await), d.unchanged_both());
    assert_eq!(d.records().await, 0);
}

#[tokio::test]
async fn malformed_fields_never_reach_the_remote() {
    let d = diverged().await;
    let alice = d.gq.login("alice").await;
    for (field, bad) in [
        ("force_ref", "main"),
        ("force_ref", "refs/heads/a:refs/heads/b"),
        ("force_direction", "both"),
        ("force_local_sha", "HEAD"),
        ("force_remote_sha", ""),
    ] {
        let mut fields = d.confirmed("local_wins");
        for entry in fields.iter_mut().filter(|(name, _)| *name == field) {
            entry.1 = bad;
        }
        let page = d.gq.save(&alice, &fields).await;
        assert!(
            page.body.contains("invalid force request"),
            "{field}={bad}: {}",
            page.body
        );
    }
    assert_eq!((d.remote_main().await, d.local_main().await), d.unchanged_both());
}

/// Either side, the forge's included, answers with the archived 403.
#[tokio::test]
async fn an_archived_repo_is_neither_forced_nor_restored() {
    let d = diverged().await;
    let alice = d.gq.login("alice").await;
    let restore = |side, sha| {
        vec![
            ("conf_action", "restore_mirror_force"),
            ("mirror_id", d.mirror_id.as_str()),
            ("restore_side", side),
            ("restore_ref", MAIN),
            ("restore_sha", sha),
        ]
    };
    gitquarry_test_support::set_archived(&d.gq.ctx, &d.gq.resolved().await, true).await;

    for fields in [
        d.force("preview_mirror_force", "remote_wins", &[]),
        d.confirmed("remote_wins"),
        restore("local", d.local.as_str()),
        d.force("preview_mirror_force", "local_wins", &[]),
        d.confirmed("local_wins"),
        restore("remote", d.remote.as_str()),
    ] {
        let refused = d.gq.save(&alice, &fields).await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
        assert!(refused.body.contains("unarchive it first"), "{}", refused.body);
    }
    assert_eq!((d.remote_main().await, d.local_main().await), d.unchanged_both());
    assert_eq!(d.records().await, 0);
}

#[tokio::test]
async fn an_archived_repo_offers_no_force_and_no_restore() {
    let d = diverged().await;
    let alice = d.gq.login("alice").await;
    // One forced overwrite of each side, so both kinds of restore are listed.
    d.gq.save(&alice, &d.confirmed("local_wins")).await;
    let remote_work = d._dir.path().join("remote-work");
    git(&remote_work, &["fetch", "-q", "origin"]).await;
    git(&remote_work, &["reset", "-q", "--hard", "origin/main~1"]).await;
    let newer = commit_and_push(&remote_work, "again").await;
    let mut pull = d.confirmed("remote_wins");
    for field in pull.iter_mut() {
        match field.0 {
            "force_local_sha" => field.1 = d.local.as_str(),
            "force_remote_sha" => field.1 = newer.as_str(),
            _ => {}
        }
    }
    d.mark_diverged().await;
    let page = d.gq.save(&alice, &pull).await;
    assert!(
        page.body.contains(r#"name="restore_side" value="local""#),
        "{}",
        page.body
    );
    assert!(
        page.body.contains(r#"name="restore_side" value="remote""#),
        "{}",
        page.body
    );

    git(&remote_work, &["reset", "-q", "--hard", "HEAD~1"]).await;
    let latest = commit_and_push(&remote_work, "once more").await;
    d.mark_diverged().await;
    gitquarry_test_support::set_archived(&d.gq.ctx, &d.gq.resolved().await, true).await;
    let page =
        d.gq.save(
            &alice,
            &[
                ("conf_action", "view_mirror_diff"),
                ("mirror_id", d.mirror_id.as_str()),
                ("diff_ref", MAIN),
            ],
        )
        .await;

    assert!(page.body.contains(&latest), "{}", page.body);
    assert!(!page.body.contains(r#"value="preview_mirror_force""#), "{}", page.body);
    assert!(!page.body.contains(r#"value="restore_mirror_force""#), "{}", page.body);
    assert!(!page.body.contains(">expired<"), "{}", page.body);
}
