use super::super::super::{Locale, msg};

msg!(number_column() { Locale::Es => "#", Locale::En => "#" });
msg!(title_column() { Locale::Es => "título", Locale::En => "title" });
msg!(status_column() { Locale::Es => "estado", Locale::En => "status" });
msg!(author_column() { Locale::Es => "autor", Locale::En => "author" });
msg!(no_merges_yet_hint() { Locale::Es => "(sin merge requests aún)", Locale::En => "(no merge requests yet)" });
msg!(no_matches_hint() { Locale::Es => "(sin resultados)", Locale::En => "(no matches)" });
msg!(search_merges_placeholder() { Locale::Es => "buscar en título y descripción", Locale::En => "search title and description" });
msg!(search_button() { Locale::Es => "buscar", Locale::En => "search" });
msg!(bulk_close_option() { Locale::Es => "cerrar", Locale::En => "close" });
msg!(bulk_reopen_option() { Locale::Es => "reabrir", Locale::En => "reopen" });
msg!(bulk_apply_button() { Locale::Es => "aplicar a los seleccionados", Locale::En => "apply to selected" });

msg!(open_status() { Locale::Es => "abierto", Locale::En => "open" });
msg!(closed_status() { Locale::Es => "cerrado", Locale::En => "closed" });
msg!(merged_status() { Locale::Es => "fusionado", Locale::En => "merged" });
msg!(all_status_filter() { Locale::Es => "todos", Locale::En => "all" });

msg!(new_merge_heading() { Locale::Es => "nuevo merge request", Locale::En => "new merge request" });
msg!(new_merge_button() { Locale::Es => "nuevo merge request", Locale::En => "new merge request" });
msg!(source_repo_label() { Locale::Es => "repo origen", Locale::En => "source repo" });
msg!(source_repo_placeholder() {
    Locale::Es => "vacío para este repo, o owner/name de tu fork",
    Locale::En => "blank for this repo, or owner/name of your fork",
});
msg!(source_branch_label() { Locale::Es => "rama origen", Locale::En => "source branch" });
msg!(target_branch_label() { Locale::Es => "rama destino", Locale::En => "target branch" });
msg!(
    /// `field` is `source_branch_label` or `target_branch_label`.
    branch_missing(field: &str) {
        Locale::Es => "falta la {field}",
        Locale::En => "the {field} is missing",
    }
);
msg!(
    /// As `branch_missing`.
    branch_invalid(field: &str) {
        Locale::Es => "la {field} no es un nombre de rama válido",
        Locale::En => "the {field} isn't a valid branch name",
    }
);
msg!(title_label() { Locale::Es => "título", Locale::En => "title" });
msg!(description_label() { Locale::Es => "descripción", Locale::En => "description" });
msg!(create_merge_button() { Locale::Es => "crear merge request", Locale::En => "create merge request" });

msg!(opened_by_prefix() { Locale::Es => "abierto por ", Locale::En => "opened by " });
msg!(opened_by_middle() { Locale::Es => " el ", Locale::En => " on " });
msg!(close_button() { Locale::Es => "cerrar", Locale::En => "close" });
msg!(reopen_button() { Locale::Es => "reabrir", Locale::En => "reopen" });
msg!(merge_button() { Locale::Es => "fusionar", Locale::En => "merge" });
msg!(merge_confirm(number: u64, title: &str) {
    Locale::Es => "¿fusionar el merge request !{number} '{title}'? no se puede deshacer.",
    Locale::En => "merge request !{number} '{title}'? this cannot be undone.",
});
msg!(merge_confirm_with_branch_delete(number: u64, title: &str) {
    Locale::Es => "¿fusionar el merge request !{number} '{title}'? no se puede deshacer. si 'eliminar rama origen' está marcado, esa rama también se borrará.",
    Locale::En => "merge request !{number} '{title}'? this cannot be undone. if 'delete source branch' is checked, that branch is deleted too.",
});
msg!(close_confirm(number: u64, title: &str) {
    Locale::Es => "¿cerrar el merge request !{number} '{title}'?",
    Locale::En => "close merge request !{number} '{title}'?",
});
msg!(bulk_apply_confirm() {
    Locale::Es => "¿aplicar esta acción a todos los merge requests seleccionados?",
    Locale::En => "apply this action to every selected merge request?",
});
msg!(merge_strategy_label() { Locale::Es => "estrategia de fusión", Locale::En => "merge strategy" });
msg!(merge_strategy_merge_option() { Locale::Es => "fusión (merge commit)", Locale::En => "merge commit" });
msg!(merge_strategy_squash_option() { Locale::Es => "aplastar y fusionar (squash)", Locale::En => "squash and merge" });
msg!(merge_strategy_rebase_option() { Locale::Es => "rebasar y fusionar (rebase)", Locale::En => "rebase and merge" });
msg!(source_branch_kept(branch: &str) {
    Locale::Es => "el merge request está fusionado, pero la rama origen '{branch}' no se ha borrado.",
    Locale::En => "the merge request is merged, but the source branch '{branch}' was not deleted.",
});
msg!(delete_branch_checkbox_label() { Locale::Es => "eliminar rama origen", Locale::En => "delete source branch" });
msg!(merged_by_prefix() { Locale::Es => "fusionado por ", Locale::En => "merged by " });
msg!(merged_by_middle() { Locale::Es => " el ", Locale::En => " on " });
msg!(merge_commit_prefix() { Locale::Es => "commit de fusión: ", Locale::En => "merge commit: " });
msg!(no_commits_hint() { Locale::Es => "sin commits nuevos", Locale::En => "no new commits" });

msg!(draft_badge() { Locale::Es => "borrador", Locale::En => "draft" });
msg!(mark_draft_button() { Locale::Es => "marcar como borrador", Locale::En => "mark as draft" });
msg!(mark_ready_button() { Locale::Es => "marcar como listo", Locale::En => "mark ready for review" });
msg!(edit_metadata_heading() { Locale::Es => "editar", Locale::En => "edit" });
msg!(labels_label() { Locale::Es => "etiquetas", Locale::En => "labels" });
msg!(labels_placeholder() { Locale::Es => "separadas por comas", Locale::En => "comma-separated" });
msg!(assignees_label() { Locale::Es => "asignados", Locale::En => "assignees" });
msg!(assignees_placeholder() { Locale::Es => "usuarios separados por comas", Locale::En => "comma-separated usernames" });
msg!(reviewers_label() { Locale::Es => "revisores solicitados", Locale::En => "requested reviewers" });
msg!(reviewers_placeholder() { Locale::Es => "usuarios separados por comas", Locale::En => "comma-separated usernames" });
msg!(milestone_label() { Locale::Es => "milestone", Locale::En => "milestone" });
msg!(save_button() { Locale::Es => "guardar", Locale::En => "save" });

msg!(comments_heading() { Locale::Es => "comentarios", Locale::En => "comments" });
msg!(no_comments_hint() { Locale::Es => "(sin comentarios aún)", Locale::En => "(no comments yet)" });
msg!(comment_button() { Locale::Es => "comentar", Locale::En => "comment" });

msg!(comment_on_line_marker() { Locale::Es => "[+]", Locale::En => "[+]" });
msg!(line_comment_prefix() { Locale::Es => "en ", Locale::En => "on " });

msg!(reviews_heading() { Locale::Es => "revisiones", Locale::En => "reviews" });
msg!(no_reviews_hint() { Locale::Es => "(sin revisiones aún)", Locale::En => "(no reviews yet)" });
msg!(approved_verdict() { Locale::Es => "aprobó", Locale::En => "approved" });
msg!(changes_requested_verdict() { Locale::Es => "pidió cambios", Locale::En => "requested changes" });
msg!(commented_verdict() { Locale::Es => "comentó", Locale::En => "commented" });
msg!(approved_by_prefix() { Locale::Es => "aprobado por: ", Locale::En => "approved by: " });
msg!(changes_requested_by_prefix() {
    Locale::Es => "cambios pedidos por: ",
    Locale::En => "changes requested by: ",
});
msg!(outdated_review_marker() {
    Locale::Es => "desactualizada: sobre un commit anterior de la rama",
    Locale::En => "outdated: on an earlier commit of the branch",
});
msg!(review_without_grant_marker() {
    Locale::Es => "no cuenta: sin acceso concedido en este repo, o solo como guest",
    Locale::En => "doesn't count: no access granted on this repo, or only as guest",
});
msg!(review_verdict_label() { Locale::Es => "veredicto", Locale::En => "verdict" });
msg!(submit_review_button() { Locale::Es => "enviar revisión", Locale::En => "submit review" });
msg!(own_merge_request_review_hint() {
    Locale::Es => "es tu merge request: solo podés dejar una revisión neutral",
    Locale::En => "this is your own merge request: you can only leave a neutral review",
});

// Conflict notice on an open MR's page — the file list used to exist only
// as a `400` thrown by the merge handler.
msg!(conflicts_heading() { Locale::Es => "conflictos con la rama destino", Locale::En => "conflicts with the target branch" });
msg!(conflicts_intro(target: &str) {
    Locale::Es => "Esta rama no se puede fusionar automáticamente en {target}. Los siguientes ficheros cambian en ambos lados:",
    Locale::En => "This branch can't be merged into {target} automatically. These files changed on both sides:",
});
msg!(conflicts_howto_summary() {
    Locale::Es => "como resolverlo en local",
    Locale::En => "how to resolve it locally",
});

msg!(merge_strategy_fast_forward_option() {
    Locale::Es => "avanzar sin commit (fast-forward)",
    Locale::En => "fast-forward (no new commit)",
});
msg!(merge_strategy_fast_forward_unavailable() {
    Locale::Es => "- no disponible, la rama ha divergido",
    Locale::En => "- unavailable, the branch has diverged",
});
/// `count` stored comments or reviews of the merge request are damaged and
/// missing.
pub fn unreadable_mr_thread_warning(locale: Locale, count: usize) -> String {
    match (locale, count) {
        (Locale::Es, 1) => "falta un comentario o una revisión de este merge request: 1 no se puede leer porque su registro está dañado; el log del servidor dice cuál".to_string(),
        (Locale::En, 1) => "a comment or review of this merge request is missing: 1 can't be read because the stored record is damaged; the server log says which".to_string(),
        (Locale::Es, _) => format!("faltan comentarios o revisiones de este merge request: {count} no se pueden leer porque su registro está dañado; el log del servidor dice cuáles"),
        (Locale::En, _) => format!("some comments or reviews of this merge request are missing: {count} can't be read because the stored record is damaged; the server log says which"),
    }
}
msg!(tracker_unavailable_notice() {
    Locale::Es => "los datos del tracker no están disponibles: faltan el nombre del milestone, las tareas enlazadas y las que mencionan este merge request",
    Locale::En => "tracker data is unavailable: the milestone's name, the linked tasks and those that mention this merge request are missing",
});
/// `count` stored records are damaged and missing from the page.
pub fn unreadable_merges_warning(locale: Locale, count: usize) -> String {
    match (locale, count) {
        (Locale::Es, 1) => "falta un merge request en esta página: 1 no se puede leer porque su registro está dañado; el log del servidor dice cuál".to_string(),
        (Locale::En, 1) => "a merge request is missing from this page: 1 can't be read because the stored record is damaged; the server log says which".to_string(),
        (Locale::Es, _) => format!("faltan merge requests en esta página: {count} no se pueden leer porque su registro está dañado; el log del servidor dice cuáles"),
        (Locale::En, _) => format!("some merge requests are missing from this page: {count} can't be read because the stored record is damaged; the server log says which"),
    }
}

msg!(tracker_unavailable_merge_notice() {
    Locale::Es => "mientras el tracker no responda, fusionar no cierra ninguna tarea",
    Locale::En => "while the tracker doesn't answer, merging closes no task",
});
msg!(linked_issues_heading() { Locale::Es => "tareas", Locale::En => "tasks" });
msg!(linked_issue_column() { Locale::Es => "tarea", Locale::En => "task" });
msg!(linked_issue_origin_column() { Locale::Es => "origen", Locale::En => "origin" });
msg!(linked_issue_closes_column() { Locale::Es => "cerrar al fusionar", Locale::En => "close on merge" });
msg!(linked_issue_closes_label(number: u64) {
    Locale::Es => "cerrar la tarea #{number} al fusionar",
    Locale::En => "close task #{number} on merge",
});
msg!(linked_issue_by_link() { Locale::Es => "enlace", Locale::En => "link" });
msg!(linked_issue_by_text(number: u64) {
    Locale::Es => "\"closes #{number}\" (texto)",
    Locale::En => "\"closes #{number}\" (text)",
});
msg!(linked_issue_yes() { Locale::Es => "sí", Locale::En => "yes" });
msg!(linked_issue_no() { Locale::Es => "no", Locale::En => "no" });
msg!(linked_issue_open_subtasks(count: usize) {
    Locale::Es => "subtareas abiertas: {count}",
    Locale::En => "open subtasks: {count}",
});
msg!(link_issue_label() { Locale::Es => "enlazar tarea", Locale::En => "link a task" });
msg!(unlink_issue_button() { Locale::Es => "quitar enlace", Locale::En => "unlink" });
msg!(unlink_issue_label(number: u64) {
    Locale::Es => "quitar el enlace con la tarea #{number}",
    Locale::En => "unlink task #{number}",
});
msg!(will_close_prefix() { Locale::Es => "Al fusionar en", Locale::En => "Merging into" });
msg!(will_close_suffix() { Locale::Es => "se cerrarán:", Locale::En => "will close:" });
msg!(closes_nothing_suffix() { Locale::Es => "no se cierra ninguna tarea.", Locale::En => "closes no task." });
msg!(
    /// The repo closes issues only on merges into its default branch.
    closes_nothing_here() {
        Locale::Es => "Al fusionar en esta rama no se cierra ninguna tarea (solo en la rama por defecto).",
        Locale::En => "Merging into this branch closes no task (only merging into the default branch does).",
    }
);
msg!(will_close_with_notice() {
    Locale::Es => "Alguna de esas tareas está bloqueada o tiene subtareas abiertas: se cerrará igualmente.",
    Locale::En => "Some of those tasks are blocked or have open subtasks: they will be closed anyway.",
});
