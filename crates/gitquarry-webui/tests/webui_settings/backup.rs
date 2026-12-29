//! `/_settings/backup`: the form, and the run history it renders beneath it.

use crate::support::*;
use axum::http::StatusCode;
use gitquarry_core::app::AppContext;
use gitquarry_core::backup::inventory::Class;
use gitquarry_core::backup::replica_mark;
use gitquarry_core::backup::report::{self, BackupRun, Trigger};
use gitquarry_core::storage::entities::ServerSettings;
use gitquarry_core::storage::settings::{get_settings, put_settings};
use gitquarry_core::storage::{Backend, Cas};
use gitquarry_test_support::PASSWORD;
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::private_file::write_private;
use std::sync::Arc;

async fn backup_page(settings: &ServerSettings, runs: &[BackupRun]) -> String {
    let gq = Instance::new().await;
    let backend = gq.ctx.backend();
    let _ = gitquarry_core::storage::settings::put_settings(backend.as_ref(), settings, None, &gq.ctx.cipher)
        .await
        .unwrap();
    for run in runs {
        report::save(backend.as_ref(), &gq.ctx.cipher, run).await.unwrap();
    }
    let root = gq.login("root").await;
    let page = gq.get("/_settings/backup", Some(&root)).await;
    assert_eq!(page.status, StatusCode::OK);
    page.body
}

#[tokio::test]
async fn an_unconfigured_instance_shows_the_defaults_the_job_would_use() {
    let html = backup_page(&ServerSettings::default(), &[]).await;

    // Off until someone turns it on: a backup writes somewhere an operator
    // hasn't necessarily chosen yet.
    assert!(!html.contains(r#"name="enabled" value="1" checked"#), "{html}");
    // The default selection: everything but the rebuildable caches.
    for class in [
        "class_git",
        "class_lfs",
        "class_releases",
        "class_avatars",
        "class_entities",
        "class_audit",
    ] {
        assert!(
            html.contains(&format!(r#"name="{class}" value="1" checked"#)),
            "{class} should default to on: {html}"
        );
    }
    assert!(
        html.contains(r#"name="class_derived" value="1">"#),
        "derived should default to off: {html}"
    );
    // And the snapshot half is on: it's the only half that keeps history.
    assert!(html.contains(r#"name="snapshot" value="1" checked"#), "{html}");
}

#[tokio::test]
async fn a_stored_configuration_is_rendered_back_into_the_form() {
    let settings = ServerSettings {
        backup_dest: Some("bucket:offsite".to_string()),
        backup_enabled: true,
        backup_interval: Some("6h".to_string()),
        backup_include_lfs: Some(false),
        backup_include_derived: Some(true),
        backup_keep: Some(7),
        backup_audit_keep_months: Some(12),
        backup_delete_grace_days: Some(30),
        backup_concurrency: Some(16),
        ..Default::default()
    };
    let html = backup_page(&settings, &[]).await;

    assert!(html.contains(r#"name="backup_dest" value="bucket:offsite""#), "{html}");
    assert!(html.contains(r#"name="enabled" value="1" checked"#), "{html}");
    assert!(html.contains(r#"name="interval" value="6h""#), "{html}");
    assert!(
        html.contains(r#"name="class_lfs" value="1">"#),
        "lfs should be off: {html}"
    );
    assert!(
        html.contains(r#"name="class_derived" value="1" checked"#),
        "derived should be on: {html}"
    );
    assert!(html.contains(r#"name="keep" value="7""#), "{html}");
    assert!(html.contains(r#"name="audit_keep_months" value="12""#), "{html}");
    assert!(html.contains(r#"name="delete_grace_days" value="30""#), "{html}");
    assert!(html.contains(r#"name="concurrency" value="16""#), "{html}");
}

#[tokio::test]
async fn an_unset_numeric_field_renders_empty_rather_than_a_zero() {
    // Empty means "the documented default", and a rendered `0` would read as
    // "keep no snapshots" / "no concurrency" instead.
    let html = backup_page(&ServerSettings::default(), &[]).await;
    assert!(html.contains(r#"name="keep" value="""#), "{html}");
    assert!(html.contains(r#"name="delete_grace_days" value="""#), "{html}");
}

#[tokio::test]
async fn run_now_is_its_own_form_so_it_cannot_carry_unsaved_edits() {
    let html = backup_page(&ServerSettings::default(), &[]).await;
    assert!(
        html.contains(r#"<form method="post" action="/_settings/backup/run">"#),
        "{html}"
    );
}

/// Starting a run walks the whole bucket, so a cross-site form must not be
/// able to trigger one.
#[tokio::test]
async fn run_now_needs_the_sessions_csrf_token() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    let forged = Session {
        csrf: "not-the-token".to_string(),
        ..root
    };
    let page = gq.post("/_settings/backup/run", &forged, &[]).await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST);
    let runs = report::list_recent(gq.ctx.backend().as_ref(), &gq.ctx.cipher, 20)
        .await
        .unwrap();
    assert!(runs.is_empty());
}

/// An interval the job couldn't parse is refused at save time rather than
/// silently falling back to the default on every run.
#[tokio::test]
async fn an_unparseable_interval_is_refused_and_nothing_is_stored() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    let page = gq
        .post(
            "/_settings/backup",
            &root,
            &[("interval", "every tuesday"), ("enabled", "1")],
        )
        .await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("interval: "), "{}", page.body);
    let (settings, _) = gitquarry_core::storage::settings::get_settings(gq.ctx.backend().as_ref(), &gq.ctx.cipher)
        .await
        .unwrap();
    assert!(!settings.backup_enabled);
}

#[tokio::test]
async fn a_refused_submit_keeps_what_was_typed() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    let page = gq
        .post(
            "/_settings/backup",
            &root,
            &[
                ("backup_dest", "bucket:typed"),
                ("interval", "every tuesday"),
                ("keep", "many"),
                ("enabled", "1"),
            ],
        )
        .await;
    assert_eq!(page.status, StatusCode::OK);
    for kept in [
        r#"name="backup_dest" value="bucket:typed""#,
        r#"name="interval" value="every tuesday""#,
        r#"name="keep" value="many""#,
        r#"name="enabled" value="1" checked"#,
        r#"name="class_git" value="1">"#,
    ] {
        assert!(page.body.contains(kept), "{kept}: {}", page.body);
    }
}

/// Valid values, refused only because someone else saved the settings first.
#[tokio::test]
async fn a_submit_that_lost_a_race_keeps_what_was_typed() {
    let dir = tempfile::tempdir().unwrap();
    let seeded = gitquarry_test_support::ctx(dir.path());
    gitquarry_test_support::user(&seeded, "root", true).await;
    let (backend, cipher) = (Arc::clone(&seeded.backend), Arc::clone(&seeded.cipher));
    let racing = Arc::new(Interrupted::new(
        Arc::clone(&seeded.backend),
        Before::Put,
        ".conf/global.json",
        async move {
            let (current, etag) = get_settings(backend.as_ref(), &cipher).await.unwrap();
            let theirs = ServerSettings {
                backup_keep: Some(3),
                ..current
            };
            let put = put_settings(backend.as_ref(), &theirs, etag.as_deref(), &cipher).await;
            assert_eq!(put.unwrap(), Cas::Ok);
        },
    ));
    let ctx = Arc::new(AppContext {
        backend: Arc::clone(&racing) as Arc<dyn Backend>,
        ..seeded
    });
    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    let root = Session::login(&app, "root").await;
    assert!(!racing.happened().await);

    let page = root
        .post(&app, "/_settings/backup", &[("keep", "7"), ("reauth", PASSWORD)])
        .await;

    assert!(racing.happened().await);
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains(r#"name="keep" value="7""#), "{}", page.body);
    let (stored, _etag) = get_settings(ctx.backend().as_ref(), &ctx.cipher).await.unwrap();
    assert_eq!(stored.backup_keep, Some(3));
}

#[tokio::test]
async fn blobs_in_the_snapshot_are_off_until_ticked_and_then_stored() {
    let html = backup_page(&ServerSettings::default(), &[]).await;
    assert!(html.contains(r#"name="snapshot_blobs" value="1">"#), "{html}");

    let gq = Instance::new().await;
    let root = gq.login("root").await;
    let page = gq
        .post(
            "/_settings/backup",
            &root,
            &[("snapshot", "1"), ("snapshot_blobs", "1"), ("reauth", PASSWORD)],
        )
        .await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(
        page.body.contains(r#"name="snapshot_blobs" value="1" checked"#),
        "{}",
        page.body
    );
    let (settings, _) = gitquarry_core::storage::settings::get_settings(gq.ctx.backend().as_ref(), &gq.ctx.cipher)
        .await
        .unwrap();
    assert_eq!(settings.backup_snapshot_blobs, Some(true));
}

#[tokio::test]
async fn the_destination_secrets_warning_is_always_shown() {
    // The replica holds the ssh host key, the signing key and every password
    // hash: an admin choosing a destination has to see that said out loud.
    let html = backup_page(&ServerSettings::default(), &[]).await;
    assert!(html.contains("same secrets as this bucket"), "{html}");
}

#[tokio::test]
async fn with_no_runs_the_history_says_so_instead_of_an_empty_table() {
    let html = backup_page(&ServerSettings::default(), &[]).await;
    assert!(html.contains("no backup has run yet."), "{html}");
    assert!(!html.contains("<tbody>"), "{html}");
}

#[tokio::test]
async fn a_finished_run_shows_its_totals() {
    let mut run = BackupRun::starting("bucket:offsite", Trigger::Scheduled);
    run.count(Class::Git, Some(2 * 1024 * 1024));
    run.count(Class::Lfs, Some(1024));
    run.count(Class::Entities, None);
    run.finish();

    let html = backup_page(&ServerSettings::default(), &[run]).await;
    assert!(html.contains("<tbody>"), "{html}");
    assert!(html.contains(">ok<"), "{html}");
    assert!(html.contains(">scheduled<"), "{html}");
    // Two objects copied, rendered with a human byte total.
    assert!(html.contains("2 (2.0M)"), "{html}");
    // And the one that was already at the destination.
    assert!(html.contains(">1</td>"), "{html}");
}

#[tokio::test]
async fn a_failed_run_shows_the_reason_it_never_started() {
    let mut run = BackupRun::starting("bucket:typo", Trigger::Scheduled);
    run.fail("bucket 'typo' not configured".to_string());

    let html = backup_page(&ServerSettings::default(), &[run]).await;
    assert!(html.contains(">failed<"), "{html}");
    assert!(html.contains("bucket 'typo' not configured"), "{html}");
}

#[tokio::test]
async fn per_object_failures_are_listed_behind_a_disclosure() {
    let mut run = BackupRun::starting("self", Trigger::Manual);
    run.count_failure(Class::Lfs, "repos/r1/lfs/abc", "connection reset");
    run.finish();

    let html = backup_page(&ServerSettings::default(), &[run]).await;
    assert!(html.contains(">partial<"), "{html}");
    assert!(html.contains("<details>"), "{html}");
    assert!(html.contains("repos/r1/lfs/abc: connection reset"), "{html}");
}

#[tokio::test]
async fn unclassified_keys_are_surfaced_so_they_can_be_classified() {
    // They're always copied; the point of showing them is that someone
    // should go teach `backup::inventory` what they are.
    let mut run = BackupRun::starting("self", Trigger::Cli);
    run.note_unknown("brand-new-feature/thing.json");
    run.finish();

    let html = backup_page(&ServerSettings::default(), &[run]).await;
    assert!(html.contains("unclassified objects copied"), "{html}");
    assert!(html.contains("<code>brand-new-feature/thing.json</code>"), "{html}");
}

#[tokio::test]
async fn package_versions_the_replica_lacks_files_of_are_listed_on_a_run_that_is_ok() {
    let mut run = BackupRun::starting("bucket:offsite", Trigger::Scheduled);
    run.note_incomplete_version("artifacts/pkg/raw/tool/versions/1.json", "artifacts/blobs/abc", 2);
    run.finish();

    let html = backup_page(&ServerSettings::default(), &[run]).await;
    assert!(html.contains(">ok<"), "{html}");
    assert!(html.contains("that the replica keeps without some file (1)"), "{html}");
    assert!(
        html.contains("artifacts/pkg/raw/tool/versions/1.json: lacks 2 file(s), the first artifacts/blobs/abc"),
        "{html}"
    );
}

#[tokio::test]
async fn package_versions_published_without_a_file_are_listed_on_a_run_that_is_ok() {
    let mut run = BackupRun::starting("bucket:offsite", Trigger::Scheduled);
    run.note_broken_version("artifacts/pkg/raw/tool/versions/1.json", "lacks 2 file(s)");
    run.finish();

    let html = backup_page(&ServerSettings::default(), &[run]).await;
    assert!(html.contains(">ok<"), "{html}");
    assert!(
        html.contains("published here that lack some file or can't be read (1)"),
        "{html}"
    );
    assert!(
        html.contains("artifacts/pkg/raw/tool/versions/1.json: lacks 2 file(s)"),
        "{html}"
    );
}

#[tokio::test]
async fn what_retention_kept_is_listed_on_a_run_that_is_ok() {
    let mut run = BackupRun::starting("bucket:offsite", Trigger::Scheduled);
    run.note_kept(vec!["artifacts/blobs/aa: tool still names it".to_string()], 1);
    run.finish();

    let html = backup_page(&ServerSettings::default(), &[run]).await;
    assert!(html.contains(">ok<"), "{html}");
    assert!(html.contains("kept by retention"), "{html}");
    assert!(html.contains("artifacts/blobs/aa: tool still names it"), "{html}");
}

#[tokio::test]
async fn a_still_running_run_shows_no_duration_rather_than_zero() {
    let run = BackupRun::starting("self", Trigger::Manual);
    let html = backup_page(&ServerSettings::default(), &[run]).await;
    assert!(html.contains(">running<"), "{html}");
    assert!(html.contains("<td>-</td>"), "{html}");
}

/// The schedule is off there whatever the form says, and the form alone looks
/// as if it ran.
#[tokio::test]
async fn a_replica_says_that_its_schedule_does_not_run() {
    const NOTICE: &str = "the scheduled backup doesn&#39;t run here";
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    let shown = async || {
        gq.get("/_settings/backup", Some(&root))
            .await
            .body
            .replace('\'', "&#39;")
    };
    assert!(!shown().await.contains(NOTICE));

    let _ = gq
        .ctx
        .backend()
        .put_cas(replica_mark::KEY, b"mark".to_vec(), None)
        .await
        .unwrap();
    let html = shown().await;
    assert!(html.contains(NOTICE), "{html}");
}

/// The whole bucket goes there, the password hashes included.
#[tokio::test]
async fn the_destination_changes_only_once_confirmed() {
    let gq = Instance::new().await;
    write_private(
        &gq.ctx.config_path,
        "[buckets.live]\ndriver = \"local\"\nbucket = \"/tmp/live\"\npassphrase = \"pw\"\n\
         [buckets.offsite]\ndriver = \"local\"\nbucket = \"/tmp/offsite\"\npassphrase = \"pw\"\n",
    )
    .unwrap();
    let root = gq.login("root").await;
    let stored = async || {
        let (settings, _etag) = get_settings(gq.ctx.backend().as_ref(), &gq.ctx.cipher).await.unwrap();
        (settings.backup_dest, settings.backup_keep)
    };

    for (dest, keep) in [("bucket:offsite", 5), ("self", 6), ("", 7)] {
        let before = stored().await;
        let typed = keep.to_string();
        let fields = [("backup_dest", dest), ("keep", typed.as_str())];
        for attempt in ["", "not the password"] {
            let page = gq
                .post(
                    "/_settings/backup",
                    &root,
                    &[&fields[..], &[("reauth", attempt)]].concat(),
                )
                .await;
            for kept in [
                "flash-err",
                &format!(r#"name="backup_dest" value="{dest}""#),
                &format!(r#"name="keep" value="{keep}""#),
                r#"name="reauth""#,
            ] {
                assert!(page.body.contains(kept), "{kept}: {}", page.body);
            }
            assert!(!page.body.contains("not the password"), "{}", page.body);
            assert_eq!(stored().await, before, "{dest}");
        }
        let page = gq
            .post(
                "/_settings/backup",
                &root,
                &[&fields[..], &[("reauth", PASSWORD)]].concat(),
            )
            .await;
        assert!(page.body.contains("flash-ok"), "{}", page.body);
        let dest = Some(dest.to_string()).filter(|dest| !dest.is_empty());
        assert_eq!(stored().await, (dest.clone(), Some(keep)));

        let page = gq.post("/_settings/backup", &root, &fields).await;
        assert!(
            page.body.contains("flash-ok"),
            "asked for nothing changed: {}",
            page.body
        );
        assert_eq!(stored().await, (dest, Some(keep)));
    }
}

/// Whoever turns the backups off, or keeps less of them, leaves nothing to go
/// back to.
#[tokio::test]
async fn backups_are_weakened_only_once_confirmed() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    let good = [
        ("enabled", "1"),
        ("interval", "6h"),
        ("snapshot", "1"),
        ("class_git", "1"),
        ("class_entities", "1"),
        ("keep", "30"),
        ("audit_keep_months", "12"),
        ("delete_grace_days", "30"),
    ];
    let stored = async || {
        let (settings, _etag) = get_settings(gq.ctx.backend().as_ref(), &gq.ctx.cipher).await.unwrap();
        serde_json::to_value(settings).unwrap()
    };
    let save = async |fields: &[(&str, &str)]| gq.post("/_settings/backup", &root, fields).await.body;
    let html = save(&[&good[..], &[("reauth", PASSWORD)]].concat()).await;
    assert!(html.contains("flash-ok"), "{html}");
    let before = stored().await;

    let without = |field: &str| good.into_iter().filter(|(name, _)| *name != field).collect::<Vec<_>>();
    for (field, worse) in [
        ("enabled", None),
        ("snapshot", None),
        ("class_git", None),
        ("class_entities", None),
        ("interval", Some("3650d")),
        ("keep", Some("1")),
        ("audit_keep_months", Some("1")),
        ("delete_grace_days", Some("0")),
    ] {
        let mut fields = without(field);
        fields.extend(worse.map(|worse| (field, worse)));
        for attempt in ["", "not the password"] {
            let html = save(&[&fields[..], &[("reauth", attempt)]].concat()).await;
            assert!(html.contains("flash-err"), "{field}: {html}");
            assert_eq!(stored().await, before, "{field}");
        }
    }

    let html = save(&[&without("enabled")[..], &[("reauth", PASSWORD)]].concat()).await;
    assert!(html.contains("flash-ok"), "{html}");
    assert_ne!(stored().await, before);
}

#[tokio::test]
async fn a_run_starts_only_once_confirmed() {
    let gq = Instance::new().await;
    let root = gq.login("root").await;
    let shown = gq.get("/_settings/backup", Some(&root)).await.body;
    let (_, form) = shown.split_once(r#"action="/_settings/backup/run""#).unwrap();
    let form = form.split("</form>").next().unwrap();
    assert!(form.contains(r#"name="reauth""#), "{form}");

    let runs = async || {
        report::list_recent(gq.ctx.backend().as_ref(), &gq.ctx.cipher, 20)
            .await
            .unwrap()
            .len()
    };
    for attempt in ["", "not the password"] {
        let page = gq.post("/_settings/backup/run", &root, &[("reauth", attempt)]).await;
        assert!(page.body.contains("flash-err"), "{}", page.body);
        assert!(!page.body.contains("not the password"), "{}", page.body);
    }
    assert_eq!(runs().await, 0);

    let page = gq.post("/_settings/backup/run", &root, &[("reauth", PASSWORD)]).await;
    assert!(page.body.contains("flash-ok"), "{}", page.body);
    let started = async {
        while runs().await == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(30), started)
        .await
        .unwrap();
    assert_eq!(runs().await, 1);
}
