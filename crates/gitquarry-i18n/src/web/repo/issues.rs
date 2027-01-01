//! `webui::repo::issues`'s page copy.

use super::super::super::{Locale, msg};

msg!(number_column() { Locale::Es => "#", Locale::En => "#" });
msg!(title_column() { Locale::Es => "título", Locale::En => "title" });
msg!(status_column() { Locale::Es => "estado", Locale::En => "status" });
msg!(no_issues_yet_hint() { Locale::Es => "(sin tareas aún)", Locale::En => "(no tasks yet)" });
msg!(no_matches_hint() { Locale::Es => "(sin resultados)", Locale::En => "(no matches)" });
msg!(search_button() { Locale::Es => "buscar", Locale::En => "search" });
msg!(bulk_close_option() { Locale::Es => "cerrar", Locale::En => "close" });
msg!(bulk_reopen_option() { Locale::Es => "reabrir", Locale::En => "reopen" });
msg!(bulk_apply_button() { Locale::Es => "aplicar a las seleccionadas", Locale::En => "apply to selected" });
msg!(bulk_add_label_option() { Locale::Es => "poner la etiqueta", Locale::En => "add label" });
msg!(bulk_remove_label_option() { Locale::Es => "quitar la etiqueta", Locale::En => "remove label" });
msg!(bulk_set_assignee_option() { Locale::Es => "asignar a", Locale::En => "set assignee" });
msg!(bulk_set_milestone_option() { Locale::Es => "mover al milestone", Locale::En => "set milestone" });
msg!(bulk_set_priority_option() { Locale::Es => "cambiar la prioridad", Locale::En => "set priority" });
msg!(bulk_set_kind_option() { Locale::Es => "cambiar el tipo", Locale::En => "set kind" });
msg!(bulk_selected_template() { Locale::Es => "marcadas: {{n}}", Locale::En => "selected: {{n}}" });
msg!(select_all_label() { Locale::Es => "marcar todas", Locale::En => "select all" });
msg!(updated_column() { Locale::Es => "actualizada", Locale::En => "updated" });
msg!(views_menu() { Locale::Es => "vistas", Locale::En => "views" });
/// `set` is how many of the folded filters narrow the list.
pub fn more_filters(locale: Locale, set: usize) -> String {
    let label = match locale {
        Locale::Es => "más filtros",
        Locale::En => "more filters",
    };
    if set == 0 {
        label.to_string()
    } else {
        format!("{label} ({set})")
    }
}
msg!(bulk_assignee_placeholder() {
    Locale::Es => "usuario (vacío desasigna)",
    Locale::En => "user (empty unassigns)",
});
pub fn bulk_applied(locale: Locale, changed: usize, total: usize) -> String {
    let (tareas, tasks) = if total == 1 {
        ("tarea", "task")
    } else {
        ("tareas", "tasks")
    };
    match locale {
        Locale::Es => format!("aplicado a {changed} de {total} {tareas}"),
        Locale::En => format!("applied to {changed} of {total} {tasks}"),
    }
}
pub fn bulk_partly_applied(locale: Locale, changed: usize, total: usize, failures: &str) -> String {
    let (tareas, tasks) = if total == 1 {
        ("tarea", "task")
    } else {
        ("tareas", "tasks")
    };
    match locale {
        Locale::Es => format!("aplicado a {changed} de {total} {tareas}; sin aplicar: {failures}"),
        Locale::En => format!("applied to {changed} of {total} {tasks}; not applied: {failures}"),
    }
}
msg!(bulk_label_required() {
    Locale::Es => "elige la etiqueta que poner o quitar",
    Locale::En => "pick the label to add or remove",
});

msg!(open_status() { Locale::Es => "abierta", Locale::En => "open" });
msg!(closed_status() { Locale::Es => "cerrada", Locale::En => "closed" });
msg!(all_status_filter() { Locale::Es => "todas", Locale::En => "all" });

msg!(new_issue_heading() { Locale::Es => "nueva tarea", Locale::En => "new task" });
msg!(new_task_in(column: &str) {
    Locale::Es => "nueva tarea en {column}",
    Locale::En => "new task in {column}",
});
msg!(task_full_editor() { Locale::Es => "abrir el editor completo", Locale::En => "open full editor" });
msg!(task_create_another() { Locale::Es => "crear otra", Locale::En => "create another" });
msg!(task_add_existing() {
    Locale::Es => "añadir una tarea existente o una nota",
    Locale::En => "add an existing task or a note",
});
msg!(task_discard_confirm() {
    Locale::Es => "¿Descartar lo que has escrito?",
    Locale::En => "Discard what you typed?",
});
msg!(task_request_failed() {
    Locale::Es => "no se ha podido crear la tarea",
    Locale::En => "the task couldn't be created",
});
msg!(task_unconfirmed() {
    Locale::Es => "no ha llegado respuesta: comprueba la lista antes de reintentar, por si la tarea ya se creó",
    Locale::En => "no answer arrived: check the list before retrying, the task may already exist",
});
msg!(task_signed_out() {
    Locale::Es => "la sesión ha caducado: inicia sesión en otra pestaña y recarga esta",
    Locale::En => "your session has expired: sign in in another tab and reload this one",
});
msg!(task_page_stale() {
    Locale::Es => "no se ha podido actualizar la página: recárgala",
    Locale::En => "the page couldn't be refreshed: reload it",
});
msg!(task_not_placed(number: u64, column: &str, reason: &str) {
    Locale::Es => "se ha creado la tarea #{number}, pero no se ha podido colocar en {column}: {reason}",
    Locale::En => "created task #{number}, but it couldn't be placed in {column}: {reason}",
});
msg!(issue_template_label() { Locale::Es => "plantilla:", Locale::En => "template:" });
msg!(new_issue_button() { Locale::Es => "nueva tarea", Locale::En => "new task" });
msg!(title_label() { Locale::Es => "título", Locale::En => "title" });
msg!(body_label() { Locale::Es => "descripción", Locale::En => "description" });
msg!(create_issue_button() { Locale::Es => "crear tarea", Locale::En => "create task" });
msg!(create_another_button() { Locale::Es => "crear y añadir otra", Locale::En => "create and add another" });
msg!(create_with_all_fields_link() { Locale::Es => "con todos los campos", Locale::En => "with all fields" });
msg!(assign_me_label() { Locale::Es => "asignármela", Locale::En => "assign to me" });
msg!(issue_created_notice(number: u64) {
    Locale::Es => "creada la tarea #{number}",
    Locale::En => "created task #{number}",
});

msg!(opened_by_prefix() { Locale::Es => "abierta por ", Locale::En => "opened by " });
msg!(closed_by_prefix() { Locale::Es => "cerrada por ", Locale::En => "closed by " });
msg!(close_button() { Locale::Es => "cerrar", Locale::En => "close" });
msg!(reopen_button() { Locale::Es => "reabrir", Locale::En => "reopen" });
msg!(lock_button() { Locale::Es => "bloquear la conversación", Locale::En => "lock the conversation" });
msg!(unlock_button() { Locale::Es => "desbloquear la conversación", Locale::En => "unlock the conversation" });
msg!(pin_button() { Locale::Es => "fijar", Locale::En => "pin" });
msg!(unpin_button() { Locale::Es => "desfijar", Locale::En => "unpin" });
msg!(locked_badge() { Locale::Es => "bloqueada", Locale::En => "locked" });
msg!(pinned_badge() { Locale::Es => "fijada", Locale::En => "pinned" });
msg!(confidential_badge() { Locale::Es => "confidencial", Locale::En => "confidential" });
msg!(confidential_hint() {
    Locale::Es => "Solo la ven los developers del repo, quien la abrió y sus asignados.",
    Locale::En => "Only the repo's developers, whoever opened it and its assignees see it.",
});
msg!(confidential_new_hint() {
    Locale::Es => "Solo la verán los developers del repo, tú y sus asignados.",
    Locale::En => "Only the repo's developers, you and its assignees will see it.",
});
msg!(confidential_parent_notice(number: u64) {
    Locale::Es => "#{number} es confidencial, así que se ha marcado la casilla «confidencial»: desmárcala si esta tarea debe ser pública",
    Locale::En => "#{number} is confidential, so the \"confidential\" box is now ticked: untick it if this task should be public",
});
msg!(confidential_assign_hint() {
    Locale::Es => "asignar a alguien le da acceso a esta tarea confidencial",
    Locale::En => "assigning somebody gives them access to this confidential task",
});
msg!(visibility_label() { Locale::Es => "visibilidad", Locale::En => "visibility" });
msg!(visibility_public_hint() {
    Locale::Es => "La ve cualquiera que pueda ver el repo.",
    Locale::En => "Anyone who can see the repo sees it.",
});
msg!(make_confidential_button() { Locale::Es => "hacer confidencial", Locale::En => "make confidential" });
msg!(make_public_button() { Locale::Es => "hacer pública", Locale::En => "make public" });
msg!(make_confidential_heading(number: u64) {
    Locale::Es => "¿Hacer confidencial la tarea #{number}?",
    Locale::En => "Make task #{number} confidential?",
});
msg!(make_public_heading(number: u64) {
    Locale::Es => "¿Hacer pública la tarea #{number}?",
    Locale::En => "Make task #{number} public?",
});
msg!(make_confidential_warning() {
    Locale::Es => "Lo que ya se vio no se puede retirar: los webhooks y avisos enviados y las copias de terceros pueden conservarlo.",
    Locale::En => "What was already seen can't be taken back: webhooks and notices already sent and other people's copies may keep it.",
});
msg!(make_confidential_late_account() {
    Locale::Es => "Quien la abrió o tiene asignada no la verá si su cuenta es posterior a la tarea o no consta cuándo se creó. Para darle acceso, desasígnalo y vuelve a asignarlo.",
    Locale::En => "Whoever opened it or is assigned to it won't see it if their account is newer than the task or its creation date isn't known. To give them access, unassign them and assign them again.",
});
msg!(make_public_warning() {
    Locale::Es => "Se publica todo el hilo, no solo el texto actual: la descripción, todos los comentarios, las preguntas con sus respuestas y el historial, incluidos los títulos que tuvo mientras era confidencial.",
    Locale::En => "The whole thread is published, not just the current text: the description, every comment, the questions with their answers and the history, including the titles it had while it was confidential.",
});
msg!(make_public_is_final() {
    Locale::Es => "Repásalo antes: volver a hacerla confidencial no retira lo que alguien ya haya visto.",
    Locale::En => "Review it first: making it confidential again doesn't take back what somebody has already seen.",
});
msg!(make_public_changed() {
    Locale::Es => "La tarea o su hilo han cambiado desde que abriste esta página, así que sigue siendo confidencial. Repásala entera y confirma otra vez.",
    Locale::En => "The task or its thread changed since you opened this page, so it is still confidential. Review all of it and confirm again.",
});
msg!(locked_comment_notice() {
    Locale::Es => "Esta conversación está bloqueada: solo los developers del repo pueden comentar.",
    Locale::En => "This conversation is locked: only the repo's developers can comment.",
});
msg!(pinned_heading() { Locale::Es => "Fijadas", Locale::En => "Pinned" });
msg!(pin_limit_reached(max: usize) {
    Locale::Es => "ya hay {max} tareas fijadas en este repo; desfija una antes",
    Locale::En => "this repo already has {max} pinned tasks; unpin one first",
});
msg!(state_label() { Locale::Es => "estado", Locale::En => "state" });
msg!(move_to_state_button() { Locale::Es => "mover", Locale::En => "move" });

msg!(labels_label() { Locale::Es => "etiquetas", Locale::En => "labels" });
msg!(labels_placeholder() { Locale::Es => "separadas por comas", Locale::En => "comma-separated" });
msg!(assignees_label() { Locale::Es => "asignados", Locale::En => "assignees" });
msg!(assignees_placeholder() { Locale::Es => "usuarios separados por comas", Locale::En => "comma-separated usernames" });
msg!(milestone_label() { Locale::Es => "milestone", Locale::En => "milestone" });
msg!(priority_label() { Locale::Es => "prioridad", Locale::En => "priority" });
msg!(kind_label() { Locale::Es => "tipo", Locale::En => "kind" });
msg!(no_choice_option() { Locale::Es => "(ninguno)", Locale::En => "(none)" });
msg!(any_priority_option() { Locale::Es => "cualquier prioridad", Locale::En => "any priority" });
msg!(any_kind_option() { Locale::Es => "cualquier tipo", Locale::En => "any kind" });
msg!(sort_label() { Locale::Es => "ordenar", Locale::En => "sort" });
msg!(sort_newest_option() { Locale::Es => "más recientes", Locale::En => "newest" });
msg!(sort_priority_option() { Locale::Es => "por prioridad", Locale::En => "by priority" });
msg!(sort_oldest_option() { Locale::Es => "más antiguas", Locale::En => "oldest" });
msg!(sort_updated_option() { Locale::Es => "actualizadas recientemente", Locale::En => "recently updated" });
msg!(any_label_option() { Locale::Es => "cualquier etiqueta", Locale::En => "any label" });
msg!(any_milestone_option() { Locale::Es => "cualquier milestone", Locale::En => "any milestone" });
msg!(label_filter_label() { Locale::Es => "etiqueta", Locale::En => "label" });
msg!(milestone_filter_label() { Locale::Es => "milestone", Locale::En => "milestone" });
msg!(assignee_filter_placeholder() {
    Locale::Es => "asignado (o none)",
    Locale::En => "assignee (or none)",
});
msg!(author_filter_placeholder() { Locale::Es => "autor", Locale::En => "author" });
pub fn issue_count(locale: Locale, count: usize) -> String {
    match (locale, count) {
        (Locale::Es, 1) => "1 tarea".to_string(),
        (Locale::En, 1) => "1 task".to_string(),
        (Locale::Es, _) => format!("{count} tareas"),
        (Locale::En, _) => format!("{count} tasks"),
    }
}
msg!(page_of(page: usize, last: usize) {
    Locale::Es => "página {page} de {last}",
    Locale::En => "page {page} of {last}",
});
msg!(previous_page_link() { Locale::Es => "« anterior", Locale::En => "« previous" });
msg!(next_page_link() { Locale::Es => "siguiente »", Locale::En => "next »" });
msg!(priority_urgent() { Locale::Es => "Urgente", Locale::En => "Urgent" });
msg!(priority_high() { Locale::Es => "Alta", Locale::En => "High" });
msg!(priority_medium() { Locale::Es => "Media", Locale::En => "Medium" });
msg!(priority_low() { Locale::Es => "Baja", Locale::En => "Low" });
msg!(kind_epic() { Locale::Es => "Épica", Locale::En => "Epic" });
msg!(kind_issue() { Locale::Es => "Incidencia", Locale::En => "Issue" });
msg!(kind_subtask() { Locale::Es => "Subtarea", Locale::En => "Subtask" });
msg!(kind_bug() { Locale::Es => "Error", Locale::En => "Bug" });
msg!(kind_feature() { Locale::Es => "Funcionalidad", Locale::En => "Feature" });
msg!(kind_task() { Locale::Es => "Tarea", Locale::En => "Task" });
msg!(hierarchy_nav_label() { Locale::Es => "jerarquía de la tarea", Locale::En => "task hierarchy" });
msg!(level_mismatch_banner() {
    Locale::Es => "los niveles de los tipos no permiten esta jerarquía con",
    Locale::En => "the levels of the kinds don't allow this hierarchy with",
});
msg!(blocked_banner() { Locale::Es => "bloqueado por", Locale::En => "blocked by" });
msg!(blocked_by_label() { Locale::Es => "bloqueado por", Locale::En => "blocked by" });
msg!(blocks_label() { Locale::Es => "bloquea a", Locale::En => "blocks" });
msg!(subtasks_heading() { Locale::Es => "subtareas", Locale::En => "subtasks" });
pub fn subtasks_progress(locale: Locale, closed: usize, total: usize) -> String {
    match (locale, total) {
        (Locale::Es, 1) => format!("{closed}/1 cerrada"),
        (Locale::En, 1) => format!("{closed}/1 closed"),
        (Locale::Es, _) => format!("{closed}/{total} cerradas"),
        (Locale::En, _) => format!("{closed}/{total} closed"),
    }
}
pub fn subtasks_points(locale: Locale, closed: u64, total: u64) -> String {
    match (locale, total) {
        (Locale::Es, 1) => format!("{closed}/1 punto"),
        (Locale::En, 1) => format!("{closed}/1 point"),
        (Locale::Es, _) => format!("{closed}/{total} puntos"),
        (Locale::En, _) => format!("{closed}/{total} points"),
    }
}
msg!(subtask_blocked_badge() { Locale::Es => "bloqueada", Locale::En => "blocked" });
msg!(subtask_title_label() { Locale::Es => "título de la subtarea", Locale::En => "subtask title" });
msg!(subtask_create_button() { Locale::Es => "crear subtarea", Locale::En => "create subtask" });
msg!(subtask_existing_label() { Locale::Es => "añadir una existente", Locale::En => "add an existing one" });
msg!(subtask_add_button() { Locale::Es => "añadir", Locale::En => "add" });
msg!(open_subtasks_notice(count: &str) {
    Locale::Es => "subtareas abiertas: {count}. Cerrar esta tarea no las cierra.",
    Locale::En => "open subtasks: {count}. Closing this task does not close them.",
});
msg!(close_open_subtasks_confirm(count: &str) {
    Locale::Es => "subtareas abiertas: {count}. ¿cerrar esta tarea de todos modos?",
    Locale::En => "open subtasks: {count}. close this task anyway?",
});
msg!(related_label() { Locale::Es => "relacionada con", Locale::En => "related to" });
msg!(estimate_label() { Locale::Es => "estimación", Locale::En => "estimate" });
pub fn estimate_points(locale: Locale, points: u32) -> String {
    match (locale, points) {
        (Locale::Es, 1) => "1 punto".to_string(),
        (Locale::En, 1) => "1 point".to_string(),
        (Locale::Es, _) => format!("{points} puntos"),
        (Locale::En, _) => format!("{points} points"),
    }
}
msg!(relations_heading() { Locale::Es => "relaciones", Locale::En => "relations" });
msg!(relation_kind_label() { Locale::Es => "tipo de vínculo", Locale::En => "link type" });
msg!(relation_issue_label() { Locale::Es => "número de tarea", Locale::En => "task number" });
msg!(relation_issue_placeholder() { Locale::Es => "#número", Locale::En => "#number" });
msg!(relation_add_button() { Locale::Es => "añadir", Locale::En => "add" });
msg!(relation_remove_button(number: u64) {
    Locale::Es => "quitar el vínculo con #{number}",
    Locale::En => "remove the link to #{number}",
});
msg!(parent_label() { Locale::Es => "tarea padre", Locale::En => "parent task" });
msg!(estimate_placeholder() { Locale::Es => "puntos de 0 a 1000, vacío para ninguno", Locale::En => "0 to 1000 points, empty for none" });
msg!(not_an_issue_number(raw: &str) {
    Locale::Es => "\"{raw}\" no es un número de tarea",
    Locale::En => "\"{raw}\" is not a task number",
});
msg!(estimate_not_a_number(raw: &str) {
    Locale::Es => "\"{raw}\" no es una estimación válida (un entero de puntos)",
    Locale::En => "\"{raw}\" is not a valid estimate (a whole number of points)",
});
msg!(mentioned_in_label() { Locale::Es => "mencionado en", Locale::En => "mentioned in" });
msg!(mentions_partial_hint(max: usize) {
    Locale::Es => "(búsqueda parcial: solo se revisan las {max} tareas más recientes)",
    Locale::En => "(partial search: only the {max} newest tasks are checked)",
});
msg!(list_partial_hint() {
    Locale::Es => "(lista incompleta: solo se muestran los primeros)",
    Locale::En => "(partial list: only the first ones are shown)",
});
msg!(save_button() { Locale::Es => "guardar", Locale::En => "save" });

msg!(no_comments_hint() { Locale::Es => "(sin comentarios aún)", Locale::En => "(no comments yet)" });
msg!(comment_button() { Locale::Es => "comentar", Locale::En => "comment" });
msg!(edit_comment_button() { Locale::Es => "editar", Locale::En => "edit" });
msg!(delete_comment_button() { Locale::Es => "borrar", Locale::En => "delete" });
msg!(delete_comment_confirm() {
    Locale::Es => "borrar este comentario? esta acción no se puede deshacer.",
    Locale::En => "delete this comment? this cannot be undone.",
});

msg!(sidebar_label() { Locale::Es => "detalles de la tarea", Locale::En => "task details" });
msg!(sidebar_edit() { Locale::Es => "cambiar", Locale::En => "change" });
msg!(sidebar_edit_field(field: &str) { Locale::Es => "cambiar {field}", Locale::En => "change {field}" });
msg!(sidebar_filter_placeholder() { Locale::Es => "filtrar etiquetas", Locale::En => "filter labels" });
msg!(sidebar_no_labels_defined() {
    Locale::Es => "(el repo aún no define etiquetas)",
    Locale::En => "(this repo defines no labels yet)",
});
msg!(assignees_picker_hint() {
    Locale::Es => "usuarios separados por comas; vacío para dejar sin asignar",
    Locale::En => "comma-separated usernames; empty for unassigned",
});
msg!(status_tab_count(label: &str, count: usize) { Locale::Es => "{label} ({count})", Locale::En => "{label} ({count})" });
msg!(no_open_issues_hint() { Locale::Es => "(sin tareas abiertas)", Locale::En => "(no open tasks)" });
msg!(no_closed_issues_hint() { Locale::Es => "(sin tareas cerradas)", Locale::En => "(no closed tasks)" });

msg!(composer_write() { Locale::Es => "escribir", Locale::En => "write" });
msg!(composer_preview() { Locale::Es => "vista previa", Locale::En => "preview" });
msg!(composer_split() { Locale::Es => "lado a lado", Locale::En => "side by side" });
msg!(composer_fullscreen() { Locale::Es => "pantalla completa", Locale::En => "full screen" });
msg!(composer_bold() { Locale::Es => "negrita", Locale::En => "bold" });
msg!(composer_italic() { Locale::Es => "cursiva", Locale::En => "italic" });
msg!(composer_code() { Locale::Es => "código", Locale::En => "code" });
msg!(composer_link() { Locale::Es => "enlace", Locale::En => "link" });
msg!(composer_list() { Locale::Es => "lista", Locale::En => "list" });
msg!(composer_quote() { Locale::Es => "cita", Locale::En => "quote" });
msg!(composer_preview_empty() { Locale::Es => "nada que previsualizar", Locale::En => "nothing to preview" });
msg!(composer_preview_loading() { Locale::Es => "cargando...", Locale::En => "loading..." });
msg!(composer_preview_failed() { Locale::Es => "no se pudo generar la vista previa", Locale::En => "the preview could not be rendered" });
msg!(composer_suggestions() { Locale::Es => "sugerencias", Locale::En => "suggestions" });
msg!(composer_toolbar() { Locale::Es => "formato", Locale::En => "formatting" });
msg!(composer_strike() { Locale::Es => "tachado", Locale::En => "strikethrough" });
msg!(composer_image() { Locale::Es => "imagen por dirección", Locale::En => "image by address" });
msg!(composer_numbered() { Locale::Es => "lista numerada", Locale::En => "numbered list" });
msg!(composer_task() { Locale::Es => "lista de casillas", Locale::En => "task list" });
msg!(composer_codeblock() { Locale::Es => "bloque de código", Locale::En => "code block" });
msg!(composer_language() { Locale::Es => "lenguaje del bloque de código", Locale::En => "code block language" });
msg!(composer_no_language() { Locale::Es => "sin lenguaje", Locale::En => "no language" });
msg!(composer_table() { Locale::Es => "tabla", Locale::En => "table" });
msg!(composer_details() { Locale::Es => "bloque plegable", Locale::En => "collapsible block" });
msg!(composer_sample_text() { Locale::Es => "texto", Locale::En => "text" });
msg!(composer_sample_code() { Locale::Es => "código", Locale::En => "code" });
msg!(composer_sample_column() { Locale::Es => "columna", Locale::En => "column" });
msg!(composer_sample_summary() { Locale::Es => "resumen", Locale::En => "summary" });
msg!(composer_sample_details() { Locale::Es => "contenido", Locale::En => "content" });
msg!(composer_heading(level: u8) { Locale::Es => "título de nivel {level}", Locale::En => "heading level {level}" });
msg!(composer_draft_saved() {
    Locale::Es => "borrador guardado sin cifrar y solo en este navegador: el texto de este cuadro, 7 días o hasta enviarlo, cerrar sesión o entrar con otra cuenta; si la sesión caduca, se conserva",
    Locale::En => "draft saved unencrypted, in this browser only: the text of this box, for 7 days or until you send it, sign out or sign in to another account; it is kept if your session expires",
});
msg!(composer_draft_restored() {
    Locale::Es => "borrador recuperado de este navegador",
    Locale::En => "draft restored from this browser",
});
msg!(composer_draft_older() {
    Locale::Es => "hay un borrador de una versión anterior de este texto",
    Locale::En => "there is a draft of an earlier version of this text",
});
msg!(composer_draft_failed() {
    Locale::Es => "este navegador no permite guardar el borrador",
    Locale::En => "this browser does not allow saving the draft",
});
msg!(composer_draft_signed_out() {
    Locale::Es => "se ha cerrado la sesión: este texto ya no se guarda como borrador; cópialo si lo necesitas",
    Locale::En => "you have signed out: this text is no longer saved as a draft; copy it if you need it",
});
msg!(composer_draft_restore() {
    Locale::Es => "recuperar borrador",
    Locale::En => "restore draft",
});
msg!(composer_draft_discard() {
    Locale::Es => "descartar borrador",
    Locale::En => "discard draft",
});
msg!(composer_suggest_too_long(max: usize) {
    Locale::Es => "la consulta supera los {max} caracteres",
    Locale::En => "the query is over {max} characters",
});
msg!(composer_preview_too_large(max: usize) {
    Locale::Es => "el texto supera el máximo de {max} bytes para la vista previa",
    Locale::En => "the text is over the {max}-byte preview limit",
});

msg!(query_input_label() { Locale::Es => "consulta de tareas", Locale::En => "task query" });
msg!(query_placeholder() {
    Locale::Es => "is:open label:bug assignee:me texto",
    Locale::En => "is:open label:bug assignee:me text",
});
msg!(quick_filters_label() { Locale::Es => "filtros rápidos", Locale::En => "quick filters" });
msg!(quick_assigned_to_me() { Locale::Es => "asignadas a mi", Locale::En => "assigned to me" });
msg!(quick_created_by_me() { Locale::Es => "creadas por mi", Locale::En => "created by me" });
msg!(quick_clear_filters() { Locale::Es => "quitar filtros", Locale::En => "clear filters" });
msg!(saved_filters_label() { Locale::Es => "filtros guardados", Locale::En => "saved filters" });
msg!(save_filter_name_label() { Locale::Es => "nombre del filtro", Locale::En => "filter name" });
msg!(save_filter_button() { Locale::Es => "guardar este filtro", Locale::En => "save this filter" });
msg!(delete_filter_button() { Locale::Es => "borrar", Locale::En => "delete" });
msg!(filter_saved() { Locale::Es => "filtro guardado", Locale::En => "filter saved" });
msg!(filter_deleted() { Locale::Es => "filtro borrado", Locale::En => "filter deleted" });
msg!(active_filter(query: &str) { Locale::Es => "filtro activo: {query}", Locale::En => "active filter: {query}" });
msg!(query_invalid(detail: &str) {
    Locale::Es => "consulta no válida: {detail}",
    Locale::En => "invalid query: {detail}",
});
msg!(query_me_needs_login() {
    Locale::Es => "`me` solo vale con la sesión iniciada: inicia sesión o escribe el nombre de usuario",
    Locale::En => "`me` only works when logged in: log in or write the username",
});
msg!(query_sort_unsupported(value: &str) {
    Locale::Es => "el listado no ordena por `{value}`",
    Locale::En => "the list cannot sort by `{value}`",
});
msg!(query_too_long(max: usize) {
    Locale::Es => "más de {max} bytes",
    Locale::En => "longer than {max} bytes",
});
msg!(query_too_many_terms(max: usize) {
    Locale::Es => "más de {max} términos",
    Locale::En => "more than {max} terms",
});
msg!(query_unterminated_quote() { Locale::Es => "comilla sin cerrar", Locale::En => "unterminated quote" });
msg!(query_bad_escape() {
    Locale::Es => "solo se pueden escapar \\\" y \\\\",
    Locale::En => "only \\\" and \\\\ may be escaped",
});
msg!(query_unexpected_quote() {
    Locale::Es => "comilla dentro de una palabra: entrecomilla el valor entero",
    Locale::En => "quote inside a word; quote the whole value",
});
msg!(query_expected_space() {
    Locale::Es => "falta un espacio tras la comilla de cierre",
    Locale::En => "expected a space after the closing quote",
});
msg!(query_unknown_key(key: &str) {
    Locale::Es => "clave desconocida `{key}`; entrecomilla el término para buscarlo como texto",
    Locale::En => "unknown key `{key}`; quote the term to search it as text",
});
msg!(query_empty_value() { Locale::Es => "valor vacío", Locale::En => "empty value" });
msg!(query_bad_value(key: &str, value: &str) {
    Locale::Es => "`{value}` no es un valor válido para `{key}`",
    Locale::En => "`{value}` is not a valid value for `{key}`",
});
msg!(query_duplicate_key(key: &str) {
    Locale::Es => "`{key}` aparece más de una vez",
    Locale::En => "`{key}` given more than once",
});
msg!(query_conflict(why: &str) { Locale::Es => "filtros incompatibles: {why}", Locale::En => "conflicting filters: {why}" });
msg!(query_at_byte(position: usize, detail: &str) {
    Locale::Es => "en el byte {position}: {detail}",
    Locale::En => "at byte {position}: {detail}",
});

msg!(event_unknown_actor() { Locale::Es => "alguien", Locale::En => "someone" });
msg!(event_none_value() { Locale::Es => "ninguno", Locale::En => "none" });
msg!(event_renamed() { Locale::Es => "renombró la tarea:", Locale::En => "renamed the task:" });
msg!(event_labeled() { Locale::Es => "puso la etiqueta", Locale::En => "added the label" });
msg!(event_unlabeled() { Locale::Es => "quitó la etiqueta", Locale::En => "removed the label" });
msg!(event_assigned() { Locale::Es => "asignó a", Locale::En => "assigned" });
msg!(event_unassigned() { Locale::Es => "desasignó a", Locale::En => "unassigned" });
msg!(event_milestone_changed() { Locale::Es => "cambió el milestone:", Locale::En => "changed the milestone:" });
msg!(event_priority_changed() { Locale::Es => "cambió la prioridad:", Locale::En => "changed the priority:" });
msg!(event_kind_changed() { Locale::Es => "cambió el tipo:", Locale::En => "changed the kind:" });
msg!(event_estimate_changed() { Locale::Es => "cambió la estimación:", Locale::En => "changed the estimate:" });
msg!(event_time_estimate_changed() { Locale::Es => "cambió el tiempo estimado:", Locale::En => "changed the time estimate:" });
/// The same in every language: `h` and `min` are symbols, not words.
pub fn duration(minutes: u64) -> String {
    match (minutes / 60, minutes % 60) {
        (0, minutes) => format!("{minutes} min"),
        (hours, 0) => format!("{hours} h"),
        (hours, minutes) => format!("{hours} h {minutes} min"),
    }
}
msg!(event_closed() { Locale::Es => "cerró la tarea como", Locale::En => "closed the task as" });
msg!(event_closed_by_merge_request() {
    Locale::Es => "cerró la tarea con el merge request",
    Locale::En => "closed the task with merge request",
});
msg!(event_referenced_by_merge_request() {
    Locale::Es => "mencionó la tarea en el merge request",
    Locale::En => "mentioned the task in merge request",
});
msg!(event_reopened() { Locale::Es => "reabrió la tarea en", Locale::En => "reopened the task in" });
msg!(event_state_changed() { Locale::Es => "cambió el estado:", Locale::En => "changed the state:" });
msg!(event_parent_changed() { Locale::Es => "cambió el padre:", Locale::En => "changed the parent:" });
msg!(event_blocks_added() { Locale::Es => "ahora bloquea a", Locale::En => "now blocks" });
msg!(event_blocks_removed() { Locale::Es => "ya no bloquea a", Locale::En => "no longer blocks" });
msg!(event_blocked_by_added() { Locale::Es => "ahora está bloqueada por", Locale::En => "is now blocked by" });
msg!(event_blocked_by_removed() {
    Locale::Es => "ya no está bloqueada por",
    Locale::En => "is no longer blocked by",
});
msg!(event_related_added() { Locale::Es => "la relacionó con", Locale::En => "related it to" });
msg!(event_related_removed() {
    Locale::Es => "quitó la relación con",
    Locale::En => "removed the relation to",
});
msg!(event_merge_request_linked() { Locale::Es => "la enlazó con", Locale::En => "linked it to" });
msg!(event_merge_request_linked_closing() {
    Locale::Es => "(se cierra al fusionar)",
    Locale::En => "(closes on merge)",
});
msg!(event_merge_request_unlinked() { Locale::Es => "quitó el enlace con", Locale::En => "unlinked it from" });
msg!(event_locked() { Locale::Es => "bloqueó la conversación", Locale::En => "locked the conversation" });
msg!(event_unlocked() { Locale::Es => "desbloqueó la conversación", Locale::En => "unlocked the conversation" });
msg!(event_pinned() { Locale::Es => "fijó la tarea", Locale::En => "pinned the task" });
msg!(event_unpinned() { Locale::Es => "desfijó la tarea", Locale::En => "unpinned the task" });
msg!(event_made_confidential() {
    Locale::Es => "hizo confidencial la tarea",
    Locale::En => "made the task confidential",
});
msg!(event_made_public() {
    Locale::Es => "quitó la confidencialidad de la tarea",
    Locale::En => "made the task no longer confidential",
});
msg!(event_changed() { Locale::Es => "cambió la tarea", Locale::En => "changed the task" });
msg!(events_partial_hint() {
    Locale::Es => "(eventos más antiguos omitidos)",
    Locale::En => "(older events omitted)",
});
msg!(events_unavailable_hint() {
    Locale::Es => "No se pudo cargar el historial de cambios; se muestran solo los comentarios.",
    Locale::En => "The change history could not be loaded; only comments are shown.",
});

pub fn task_progress(locale: Locale, done: usize, total: usize) -> String {
    match (locale, total) {
        (Locale::Es, 1) => format!("{done}/1 tarea"),
        (Locale::En, 1) => format!("{done}/1 task"),
        (Locale::Es, _) => format!("{done}/{total} tareas"),
        (Locale::En, _) => format!("{done}/{total} tasks"),
    }
}
msg!(task_check_label() { Locale::Es => "marcar la tarea como hecha", Locale::En => "mark the task as done" });
msg!(task_uncheck_label() { Locale::Es => "marcar la tarea como pendiente", Locale::En => "mark the task as not done" });
msg!(task_not_found() {
    Locale::Es => "esa casilla ya no existe en la tarea",
    Locale::En => "that checkbox is no longer in the task",
});

msg!(shortcuts_title() { Locale::Es => "atajos de teclado", Locale::En => "keyboard shortcuts" });
msg!(shortcut_go_issues() { Locale::Es => "ir al listado de tareas", Locale::En => "go to the task list" });
msg!(shortcut_new() { Locale::Es => "nueva tarea", Locale::En => "new task" });
msg!(shortcut_search() { Locale::Es => "buscar en las tareas", Locale::En => "search the tasks" });
msg!(shortcut_edit() { Locale::Es => "editar esta tarea", Locale::En => "edit this task" });
msg!(shortcut_help() { Locale::Es => "mostrar esta ayuda", Locale::En => "show this help" });
msg!(shortcut_close() { Locale::Es => "cerrar", Locale::En => "close" });
msg!(shortcut_assignees() { Locale::Es => "cambiar asignados", Locale::En => "change assignees" });
msg!(shortcut_labels() { Locale::Es => "cambiar etiquetas", Locale::En => "change labels" });
msg!(shortcut_close_picker() { Locale::Es => "cerrar el selector", Locale::En => "close the picker" });
msg!(shortcut_comment() { Locale::Es => "escribir un comentario", Locale::En => "write a comment" });
msg!(shortcut_submit() { Locale::Es => "guardar o crear", Locale::En => "save or create" });
msg!(saved_notice() { Locale::Es => "guardado", Locale::En => "saved" });

msg!(comment_body_label() { Locale::Es => "comentario", Locale::En => "comment" });
msg!(bulk_action_label() { Locale::Es => "acción en lote", Locale::En => "bulk action" });
msg!(select_column_label() { Locale::Es => "seleccionar", Locale::En => "select" });
msg!(select_issue_label(number: u64) {
    Locale::Es => "seleccionar la tarea #{number}",
    Locale::En => "select task #{number}",
});
msg!(delete_filter_label(name: &str) {
    Locale::Es => "borrar el filtro {name}",
    Locale::En => "delete filter {name}",
});
/// `count` stored records are damaged and missing from the page.
pub fn unreadable_issues_warning(locale: Locale, count: usize) -> String {
    match (locale, count) {
        (Locale::Es, 1) => "falta una tarea en esta página: 1 no se puede leer porque su registro está dañado; el log del servidor dice cuál".to_string(),
        (Locale::En, 1) => "a task is missing from this page: 1 can't be read because the stored record is damaged; the server log says which".to_string(),
        (Locale::Es, _) => format!("faltan tareas en esta página: {count} no se pueden leer porque su registro está dañado; el log del servidor dice cuáles"),
        (Locale::En, _) => format!("some tasks are missing from this page: {count} can't be read because the stored record is damaged; the server log says which"),
    }
}
/// `count` tasks of the repo are damaged, so links from and to them may be
/// missing from the page.
pub fn unreadable_links_warning(locale: Locale, count: usize) -> String {
    match (locale, count) {
        (Locale::Es, 1) => "puede faltar una tarea relacionada en esta página: 1 no se puede leer porque su registro está dañado; el log del servidor dice cuál".to_string(),
        (Locale::En, 1) => "related tasks may be missing from this page: 1 can't be read because the stored record is damaged; the server log says which".to_string(),
        (Locale::Es, _) => format!("pueden faltar tareas relacionadas en esta página: {count} no se pueden leer porque su registro está dañado; el log del servidor dice cuáles"),
        (Locale::En, _) => format!("related tasks may be missing from this page: {count} can't be read because the stored record is damaged; the server log says which"),
    }
}
/// `count` stored comments or events of the issue are damaged and missing.
pub fn unreadable_thread_warning(locale: Locale, count: usize) -> String {
    match (locale, count) {
        (Locale::Es, 1) => "falta un comentario o un cambio de esta tarea: 1 no se puede leer porque su registro está dañado; el log del servidor dice cuál".to_string(),
        (Locale::En, 1) => "a comment or change of this task is missing: 1 can't be read because the stored record is damaged; the server log says which".to_string(),
        (Locale::Es, _) => format!("faltan comentarios o cambios de esta tarea: {count} no se pueden leer porque su registro está dañado; el log del servidor dice cuáles"),
        (Locale::En, _) => format!("some comments or changes of this task are missing: {count} can't be read because the stored record is damaged; the server log says which"),
    }
}

msg!(linked_merges_heading() { Locale::Es => "merge requests", Locale::En => "merge requests" });
msg!(linked_merge_will_close(closes: &str) {
    Locale::Es => "la cerrará: {closes}",
    Locale::En => "will close it: {closes}",
});
msg!(linked_merge_closed(closes: &str) {
    Locale::Es => "cerró esta tarea: {closes}",
    Locale::En => "closed this task: {closes}",
});

msg!(edit_button() { Locale::Es => "editar", Locale::En => "edit" });
msg!(cancel_link() { Locale::Es => "cancelar", Locale::En => "cancel" });
msg!(more_actions_label() { Locale::Es => "más acciones", Locale::En => "more actions" });
msg!(details_toggle() { Locale::Es => "detalles", Locale::En => "details" });
msg!(dates_heading() { Locale::Es => "fechas", Locale::En => "dates" });
msg!(created_label() { Locale::Es => "creada", Locale::En => "created" });
msg!(updated_label() { Locale::Es => "actualizada", Locale::En => "updated" });
msg!(closed_label() { Locale::Es => "cerrada", Locale::En => "closed" });
msg!(updated_prefix() { Locale::Es => "actualizada ", Locale::En => "updated " });

msg!(activity_heading() { Locale::Es => "actividad", Locale::En => "activity" });
msg!(activity_all() { Locale::Es => "todo", Locale::En => "all" });
msg!(activity_comments(count: usize) { Locale::Es => "comentarios ({count})", Locale::En => "comments ({count})" });
/// Only for a folded run, so `count` is always more than one.
pub fn events_run(locale: Locale, count: usize) -> String {
    match locale {
        Locale::Es => format!("{count} cambios"),
        Locale::En => format!("{count} changes"),
    }
}
/// [`events_run`] of one person's changes.
pub fn events_run_by(locale: Locale, actor: &str, count: usize) -> String {
    match locale {
        Locale::Es => format!("{actor} hizo {count} cambios"),
        Locale::En => format!("{actor} made {count} changes"),
    }
}

msg!(time_just_now() { Locale::Es => "ahora mismo", Locale::En => "just now" });
pub fn time_minutes_ago(locale: Locale, minutes: u64) -> String {
    match (locale, minutes) {
        (Locale::Es, 1) => "hace 1 minuto".to_string(),
        (Locale::En, 1) => "1 minute ago".to_string(),
        (Locale::Es, _) => format!("hace {minutes} minutos"),
        (Locale::En, _) => format!("{minutes} minutes ago"),
    }
}
pub fn time_hours_ago(locale: Locale, hours: u64) -> String {
    match (locale, hours) {
        (Locale::Es, 1) => "hace 1 hora".to_string(),
        (Locale::En, 1) => "1 hour ago".to_string(),
        (Locale::Es, _) => format!("hace {hours} horas"),
        (Locale::En, _) => format!("{hours} hours ago"),
    }
}
pub fn time_days_ago(locale: Locale, days: u64) -> String {
    match (locale, days) {
        (Locale::Es, 1) => "ayer".to_string(),
        (Locale::En, 1) => "yesterday".to_string(),
        (Locale::Es, _) => format!("hace {days} días"),
        (Locale::En, _) => format!("{days} days ago"),
    }
}
pub fn time_months_ago(locale: Locale, months: u64) -> String {
    match (locale, months) {
        (Locale::Es, 1) => "hace 1 mes".to_string(),
        (Locale::En, 1) => "1 month ago".to_string(),
        (Locale::Es, _) => format!("hace {months} meses"),
        (Locale::En, _) => format!("{months} months ago"),
    }
}
pub fn time_years_ago(locale: Locale, years: u64) -> String {
    match (locale, years) {
        (Locale::Es, 1) => "hace 1 año".to_string(),
        (Locale::En, 1) => "1 year ago".to_string(),
        (Locale::Es, _) => format!("hace {years} años"),
        (Locale::En, _) => format!("{years} years ago"),
    }
}
