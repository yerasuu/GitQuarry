//! `webui::repo::milestones`'s page copy.

use super::super::super::{Locale, msg};

msg!(milestones_heading() { Locale::Es => "milestones", Locale::En => "milestones" });
msg!(no_open_milestones_hint() { Locale::Es => "(sin milestones abiertos)", Locale::En => "(no open milestones)" });
msg!(no_closed_milestones_hint() { Locale::Es => "(sin milestones cerrados)", Locale::En => "(no closed milestones)" });
msg!(open_milestones_heading() { Locale::Es => "abiertos", Locale::En => "open" });
msg!(closed_milestones_heading() { Locale::Es => "cerrados", Locale::En => "closed" });
msg!(due_date_prefix() { Locale::Es => "vence: ", Locale::En => "due: " });
pub fn progress_summary(locale: Locale, open: u32, closed: u32) -> String {
    let open = match (locale, open) {
        (Locale::Es, 1) => "1 tarea abierta".to_string(),
        (Locale::En, 1) => "1 open task".to_string(),
        (Locale::Es, _) => format!("{open} tareas abiertas"),
        (Locale::En, _) => format!("{open} open tasks"),
    };
    let closed = match (locale, closed) {
        (Locale::Es, 1) => "1 cerrada".to_string(),
        (Locale::Es, _) => format!("{closed} cerradas"),
        (Locale::En, _) => format!("{closed} closed"),
    };
    format!("{open} · {closed}")
}
msg!(start_date_prefix() { Locale::Es => "inicio: ", Locale::En => "start: " });
msg!(progress_label(percent: u32) { Locale::Es => "progreso: {percent}% completado", Locale::En => "progress: {percent}% complete" });
msg!(percent_complete(percent: u32) { Locale::Es => "{percent}% completado", Locale::En => "{percent}% complete" });
msg!(overdue_badge() { Locale::Es => "vencido", Locale::En => "overdue" });
msg!(status_open() { Locale::Es => "abierto", Locale::En => "open" });
msg!(status_closed() { Locale::Es => "cerrado", Locale::En => "closed" });
msg!(open_issues_tab(count: u32) { Locale::Es => "tareas abiertas ({count})", Locale::En => "open tasks ({count})" });
msg!(closed_issues_tab(count: u32) { Locale::Es => "tareas cerradas ({count})", Locale::En => "closed tasks ({count})" });
msg!(no_open_issues_hint() { Locale::Es => "(sin tareas abiertas en este milestone)", Locale::En => "(no open tasks in this milestone)" });
msg!(no_closed_issues_hint() { Locale::Es => "(sin tareas cerradas en este milestone)", Locale::En => "(no closed tasks in this milestone)" });
msg!(back_to_milestones() { Locale::Es => "volver a milestones", Locale::En => "back to milestones" });
msg!(milestone_not_found(number: u64) { Locale::Es => "el milestone #{number} no existe", Locale::En => "milestone #{number} does not exist" });
msg!(issues_number_column() { Locale::Es => "#", Locale::En => "#" });
msg!(issues_title_column() { Locale::Es => "título", Locale::En => "title" });
msg!(issues_author_column() { Locale::Es => "autor", Locale::En => "author" });
msg!(start_date_label() { Locale::Es => "fecha de inicio (opcional, AAAA-MM-DD)", Locale::En => "start date (optional, YYYY-MM-DD)" });
msg!(close_button() { Locale::Es => "cerrar", Locale::En => "close" });
msg!(reopen_button() { Locale::Es => "reabrir", Locale::En => "reopen" });
msg!(edit_button() { Locale::Es => "editar", Locale::En => "edit" });
msg!(save_button() { Locale::Es => "guardar", Locale::En => "save" });

msg!(new_milestone_heading() { Locale::Es => "nuevo milestone", Locale::En => "new milestone" });
msg!(title_label() { Locale::Es => "título", Locale::En => "title" });
msg!(description_label() { Locale::Es => "descripción", Locale::En => "description" });
msg!(due_date_label() { Locale::Es => "fecha límite (opcional, AAAA-MM-DD)", Locale::En => "due date (optional, YYYY-MM-DD)" });
msg!(create_milestone_button() { Locale::Es => "crear milestone", Locale::En => "create milestone" });

msg!(no_milestone_option() { Locale::Es => "(ninguno)", Locale::En => "(none)" });

msg!(bulk_select_heading() { Locale::Es => "acciones masivas", Locale::En => "bulk actions" });
msg!(bulk_close_option() { Locale::Es => "cerrar", Locale::En => "close" });
msg!(bulk_reopen_option() { Locale::Es => "reabrir", Locale::En => "reopen" });
msg!(bulk_apply_button() { Locale::Es => "aplicar a los seleccionados", Locale::En => "apply to selected" });

msg!(bulk_action_label() { Locale::Es => "acción en lote", Locale::En => "bulk action" });
msg!(milestone_select_label() { Locale::Es => "milestone", Locale::En => "milestone" });
/// `count` stored records are damaged and missing from the page.
pub fn unreadable_milestones_warning(locale: Locale, count: usize) -> String {
    match (locale, count) {
        (Locale::Es, 1) => "falta un milestone en esta página: 1 no se puede leer porque su registro está dañado; el log del servidor dice cuál".to_string(),
        (Locale::En, 1) => "a milestone is missing from this page: 1 can't be read because the stored record is damaged; the server log says which".to_string(),
        (Locale::Es, _) => format!("faltan milestones en esta página: {count} no se pueden leer porque su registro está dañado; el log del servidor dice cuáles"),
        (Locale::En, _) => format!("some milestones are missing from this page: {count} can't be read because the stored record is damaged; the server log says which"),
    }
}
