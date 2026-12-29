use gitquarry_i18n::Locale::{En, Es};
use gitquarry_i18n::shared::auth::group_still_has_subgroups;
use gitquarry_i18n::web::repo::{issues, merges, milestones};
use gitquarry_i18n::web::{
    auth, mirror_diff, mirror_force, publish_mirrors, release_trash, remote_pulls, repo, repo_settings,
};

#[test]
fn a_damaged_record_is_told_in_the_singular() {
    let spanish = [
        merges::unreadable_merges_warning(Es, 1),
        merges::unreadable_mr_thread_warning(Es, 1),
        milestones::unreadable_milestones_warning(Es, 1),
        auth::groups::unreadable_groups_warning(Es, 1),
        auth::users::unreadable_users_warning(Es, 1),
        repo_settings::unreadable_grants_warning(Es, 1),
    ];
    for warning in spanish {
        assert!(warning.starts_with("falta un"), "{warning}");
        assert!(warning.contains("no se puede leer"), "{warning}");
    }
    let english = [
        merges::unreadable_merges_warning(En, 1),
        merges::unreadable_mr_thread_warning(En, 1),
        milestones::unreadable_milestones_warning(En, 1),
        auth::groups::unreadable_groups_warning(En, 1),
        auth::users::unreadable_users_warning(En, 1),
        repo_settings::unreadable_grants_warning(En, 1),
    ];
    for warning in english {
        assert!(
            warning.starts_with("a ") && warning.contains(" is missing"),
            "{warning}"
        );
    }
    assert!(merges::unreadable_merges_warning(Es, 2).contains("2 no se pueden leer"));
}

#[test]
fn a_peers_left_out_records_are_told_in_the_singular() {
    for warning in [
        remote_pulls::unreadable_pull_thread_warning(Es, 1),
        remote_pulls::unreadable_pulls_warning(Es, 1),
    ] {
        assert!(warning.starts_with("falta un"), "{warning}");
    }
    assert!(remote_pulls::omitted_pulls_notice(En, 1).contains("1 pull request is left out"));
    assert!(remote_pulls::omitted_comments_notice(Es, 1).contains("falta 1 comentario anterior, que está"));
    assert!(remote_pulls::omitted_reviews_notice(En, 1).contains("don't count it"));
    assert!(remote_pulls::omitted_reviews_notice(Es, 2).contains("faltan 2 revisiones"));
}

#[test]
fn counted_nouns_agree_with_one() {
    let cases = [
        (milestones::progress_summary(Es, 1, 1), "1 tarea abierta · 1 cerrada"),
        (milestones::progress_summary(En, 1, 0), "1 open task · 0 closed"),
        (milestones::progress_summary(Es, 0, 2), "0 tareas abiertas · 2 cerradas"),
        (issues::subtasks_progress(Es, 1, 1), "1/1 cerrada"),
        (issues::subtasks_points(En, 0, 1), "0/1 point"),
        (issues::estimate_points(Es, 1), "1 punto"),
        (issues::task_progress(Es, 0, 1), "0/1 tarea"),
        (repo::summary::n_releases(En, 1), "1 release"),
        (release_trash::kind_release(En, 1), "whole release (1 asset)"),
        (mirror_diff::commits_heading(Es, 1), "1 commit solo en este lado"),
        (mirror_force::lost_heading(En, 1), "1 commit the overwritten side loses"),
        (publish_mirrors::run_counts(Es, 1, 2), "(1 publicado, 2 excluidos)"),
        (
            publish_mirrors::run_history_counts(Es, 2, 1, 1),
            "2 reescritos, 1 reutilizado, 1 colapsado",
        ),
        (
            publish_mirrors::finding_unmapped_tagger(En, "a@b", 1, "v1"),
            "unmapped tagger a@b on 1 tag, e.g. v1",
        ),
        (
            repo_settings::mirror_removed(Es, 1),
            "espejo eliminado; 1 registro purgado.",
        ),
        (repo_settings::deletions_discarded_flash(En, 1), "1 deletion discarded."),
        (auth::pat::lifetime_days(Es, 1), "1 día"),
        (auth::pat::lifetime_max(En, 1), "the maximum (1 day)"),
    ];
    for (got, expected) in cases {
        assert_eq!(got, expected);
    }
}

#[test]
fn whole_sentences_agree_with_one() {
    assert!(group_still_has_subgroups(Es, 1).contains("1 subgrupo — elimínalo"));
    assert!(repo_settings::deletions_approved_flash(Es, 1).contains("se aplica en"));
    assert!(repo_settings::deleted_repo_notice(En, 1).contains("in 1 day unless"));
    assert!(mirror_force::prose(Es, 1).contains("durante 1 día;"));
    assert!(auth::security::recovery_codes_remaining_hint(Es, 1).starts_with("Te queda 1 código"));
    assert!(auth::pat::edit_drop_unseen(Es, 1).contains("el repositorio"));
    assert!(auth::pat::expiry_required(En, 1).ends_with("within 1 day."));
    let purge = repo_settings::delete_mirror_purge_warning(En, 1, 1, 1);
    assert!(
        purge.contains("1 applied deletion and 1 forced overwrite that can be restored, and 1 queued deletion."),
        "{purge}"
    );
    assert!(repo_settings::notice_release_capped(Es, 1, "v1").contains("el único borrado"));
}
