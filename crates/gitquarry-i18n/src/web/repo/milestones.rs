//! `webui::repo::milestones`'s page copy.

use super::super::super::{Locale, msg};

msg!(milestones_heading() { Locale::Es => "milestones", Locale::En => "milestones" });
msg!(no_open_milestones_hint() { Locale::Es => "(sin milestones abiertos)", Locale::En => "(no open milestones)" });
msg!(no_closed_milestones_hint() { Locale::Es => "(sin milestones cerrados)", Locale::En => "(no closed milestones)" });
msg!(open_milestones_heading() { Locale::Es => "abiertos", Locale::En => "open" });
msg!(closed_milestones_heading() { Locale::Es => "cerrados", Locale::En => "closed" });
msg!(due_date_prefix() { Locale::Es => "vence: ", Locale::En => "due: " });
msg!(progress_summary(open: u32, closed: u32) {
    Locale::Es => "{open} issue(s) abierto(s) · {closed} cerrado(s)",
    Locale::En => "{open} open issue(s) · {closed} closed",
});
msg!(start_date_prefix() { Locale::Es => "inicio: ", Locale::En => "start: " });
msg!(progress_label(percent: u32) { Locale::Es => "progreso: {percent}% completado", Locale::En => "progress: {percent}% complete" });
msg!(percent_complete(percent: u32) { Locale::Es => "{percent}% completado", Locale::En => "{percent}% complete" });
msg!(overdue_badge() { Locale::Es => "vencido", Locale::En => "overdue" });
msg!(status_open() { Locale::Es => "abierto", Locale::En => "open" });
msg!(status_closed() { Locale::Es => "cerrado", Locale::En => "closed" });
msg!(open_issues_tab(count: u32) { Locale::Es => "issues abiertos ({count})", Locale::En => "open issues ({count})" });
msg!(closed_issues_tab(count: u32) { Locale::Es => "issues cerrados ({count})", Locale::En => "closed issues ({count})" });
msg!(no_open_issues_hint() { Locale::Es => "(sin issues abiertos en este milestone)", Locale::En => "(no open issues in this milestone)" });
msg!(no_closed_issues_hint() { Locale::Es => "(sin issues cerrados en este milestone)", Locale::En => "(no closed issues in this milestone)" });
msg!(back_to_milestones() { Locale::Es => "volver a milestones", Locale::En => "back to milestones" });
msg!(milestone_not_found(number: u64) { Locale::Es => "el milestone #{number} no existe", Locale::En => "milestone #{number} does not exist" });
msg!(issues_number_column() { Locale::Es => "#", Locale::En => "#" });
msg!(issues_title_column() { Locale::Es => "titulo", Locale::En => "title" });
msg!(issues_author_column() { Locale::Es => "autor", Locale::En => "author" });
msg!(start_date_label() { Locale::Es => "fecha de inicio (opcional, AAAA-MM-DD)", Locale::En => "start date (optional, YYYY-MM-DD)" });
msg!(close_button() { Locale::Es => "cerrar", Locale::En => "close" });
msg!(reopen_button() { Locale::Es => "reabrir", Locale::En => "reopen" });
msg!(edit_button() { Locale::Es => "editar", Locale::En => "edit" });
msg!(save_button() { Locale::Es => "guardar", Locale::En => "save" });

msg!(new_milestone_heading() { Locale::Es => "nuevo milestone", Locale::En => "new milestone" });
msg!(title_label() { Locale::Es => "titulo", Locale::En => "title" });
msg!(description_label() { Locale::Es => "descripcion", Locale::En => "description" });
msg!(due_date_label() { Locale::Es => "fecha limite (opcional, AAAA-MM-DD)", Locale::En => "due date (optional, YYYY-MM-DD)" });
msg!(create_milestone_button() { Locale::Es => "crear milestone", Locale::En => "create milestone" });

msg!(no_milestone_option() { Locale::Es => "(ninguno)", Locale::En => "(none)" });

msg!(bulk_select_heading() { Locale::Es => "acciones masivas", Locale::En => "bulk actions" });
msg!(bulk_close_option() { Locale::Es => "cerrar", Locale::En => "close" });
msg!(bulk_reopen_option() { Locale::Es => "reabrir", Locale::En => "reopen" });
msg!(bulk_apply_button() { Locale::Es => "aplicar a los seleccionados", Locale::En => "apply to selected" });

msg!(bulk_action_label() { Locale::Es => "accion en lote", Locale::En => "bulk action" });
msg!(milestone_select_label() { Locale::Es => "milestone", Locale::En => "milestone" });
msg!(
    /// `count` stored records are damaged and missing from the page.
    unreadable_milestones_warning(count: usize) {
        Locale::Es => "faltan milestones en esta pagina: {count} no se pueden leer porque su registro esta dañado; el log del servidor dice cuales",
        Locale::En => "some milestones are missing from this page: {count} can't be read because the stored record is damaged; the server log says which",
    }
);
