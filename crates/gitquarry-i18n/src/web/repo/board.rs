//! `webui::repo::board`'s page copy.

use super::super::super::{Locale, msg};

msg!(board_heading() { Locale::Es => "tablero", Locale::En => "board" });
msg!(no_columns_hint() { Locale::Es => "(sin columnas todavía)", Locale::En => "(no columns yet)" });
msg!(new_column_placeholder() { Locale::Es => "nombre de la columna", Locale::En => "column name" });
msg!(add_column_button() { Locale::Es => "agregar columna", Locale::En => "add column" });
msg!(rename_column_summary() { Locale::Es => "renombrar columna", Locale::En => "rename column" });
msg!(rename_column_button() { Locale::Es => "renombrar", Locale::En => "rename" });
msg!(move_column_up_title() { Locale::Es => "mover la columna a la izquierda", Locale::En => "move column left" });
msg!(move_column_down_title() { Locale::Es => "mover la columna a la derecha", Locale::En => "move column right" });
msg!(remove_column_button() { Locale::Es => "borrar columna", Locale::En => "delete column" });

msg!(add_task_link() { Locale::Es => "crear tarea", Locale::En => "create task" });
msg!(add_card_summary() {
    Locale::Es => "añadir una tarea existente o una nota",
    Locale::En => "add an existing task or a note",
});
msg!(column_changed() {
    Locale::Es => "el tablero ha cambiado: vuelve a abrir la columna desde él",
    Locale::En => "the board has changed: open the column from it again",
});
msg!(card_kind_label() { Locale::Es => "tipo", Locale::En => "kind" });
msg!(card_kind_note() { Locale::Es => "nota", Locale::En => "note" });
msg!(card_kind_issue() { Locale::Es => "tarea", Locale::En => "task" });
msg!(card_kind_merge_request() { Locale::Es => "merge request", Locale::En => "merge request" });
msg!(card_value_label() { Locale::Es => "valor", Locale::En => "value" });
msg!(card_value_placeholder() {
    Locale::Es => "número de tarea o de merge request, o texto de la nota",
    Locale::En => "task or merge request number, or the note's text",
});
msg!(add_card_button() { Locale::Es => "agregar tarjeta", Locale::En => "add card" });
msg!(remove_card_button() { Locale::Es => "quitar", Locale::En => "remove" });
msg!(move_button() { Locale::Es => "mover", Locale::En => "move" });
msg!(column_settings_summary() { Locale::Es => "ajustes de la columna", Locale::En => "column settings" });
msg!(bound_state_label() { Locale::Es => "estado de la tarea", Locale::En => "task state" });
msg!(bound_state_none() { Locale::Es => "(ninguno)", Locale::En => "(none)" });
msg!(wip_limit_label() { Locale::Es => "límite WIP (vacío: sin límite)", Locale::En => "WIP limit (empty: none)" });
msg!(wip_limit_invalid() {
    Locale::Es => "el límite WIP tiene que ser un número entero",
    Locale::En => "the WIP limit must be a whole number",
});
msg!(wip_over_limit_title() {
    Locale::Es => "esta columna supera su límite WIP",
    Locale::En => "this column is over its WIP limit",
});
msg!(save_column_settings_button() { Locale::Es => "guardar", Locale::En => "save" });
msg!(bound_state_hint(state: &str) {
    Locale::Es => "mueve las tareas a: {state}",
    Locale::En => "moves tasks to: {state}",
});
msg!(bound_state_missing(id: &str) {
    Locale::Es => "el estado \"{id}\" ya no existe; esta columna no mueve tareas",
    Locale::En => "state \"{id}\" no longer exists; this column doesn't move tasks",
});
msg!(state_differs_badge(state: &str) {
    Locale::Es => "la tarea está en: {state}",
    Locale::En => "task is in: {state}",
});

msg!(closed_badge() { Locale::Es => "cerrado", Locale::En => "closed" });
msg!(merged_badge() { Locale::Es => "mergeado", Locale::En => "merged" });
msg!(broken_reference_hint() { Locale::Es => "(referencia rota)", Locale::En => "(broken reference)" });
msg!(
    /// A card whose issue's stored record is damaged.
    unreadable_issue_hint(number: u64) {
        Locale::Es => "#{number} (no se puede leer)",
        Locale::En => "#{number} (can't be read)",
    }
);
msg!(
    /// The card's merge request exists but couldn't be read.
    unreadable_merge_request_hint(number: u64) {
        Locale::Es => "!{number} (no se puede leer)",
        Locale::En => "!{number} (can't be read)",
    }
);

msg!(filter_label_any() { Locale::Es => "cualquier etiqueta", Locale::En => "any label" });
msg!(filter_label_aria() { Locale::Es => "filtrar por etiqueta", Locale::En => "filter by label" });
msg!(filter_milestone_any() { Locale::Es => "cualquier hito", Locale::En => "any milestone" });
msg!(filter_milestone_aria() { Locale::Es => "filtrar por hito", Locale::En => "filter by milestone" });
msg!(filter_assignee_any() { Locale::Es => "cualquier asignado", Locale::En => "any assignee" });
msg!(filter_assignee_aria() { Locale::Es => "filtrar por asignado", Locale::En => "filter by assignee" });
msg!(filter_button() { Locale::Es => "filtrar", Locale::En => "filter" });
msg!(filter_clear() { Locale::Es => "quitar filtros", Locale::En => "clear filters" });
msg!(filter_active_hint() {
    Locale::Es => "filtro activo: solo se muestran las tarjetas que lo cumplen y no se puede arrastrar",
    Locale::En => "filter active: only matching cards are shown and dragging is off",
});
msg!(filter_hidden_count(shown: usize, total: usize) {
    Locale::Es => "{shown} de {total}",
    Locale::En => "{shown} of {total}",
});

msg!(move_card_up_label() { Locale::Es => "subir la tarjeta", Locale::En => "move card up" });
msg!(move_card_down_label() { Locale::Es => "bajar la tarjeta", Locale::En => "move card down" });
msg!(move_to_column_label() { Locale::Es => "mover a la columna", Locale::En => "move to column" });
msg!(rename_column_label() { Locale::Es => "nombre de la columna", Locale::En => "column name" });

msg!(estimate_title() { Locale::Es => "estimación", Locale::En => "estimate" });
msg!(unassigned_title() { Locale::Es => "sin asignar", Locale::En => "unassigned" });
msg!(draft_badge() { Locale::Es => "borrador", Locale::En => "draft" });
msg!(drop_hint() { Locale::Es => "arrastra aquí una tarjeta", Locale::En => "drag a card here" });
msg!(no_cards_hint() { Locale::Es => "sin tarjetas", Locale::En => "no cards" });
msg!(confirm_remove_column_button() { Locale::Es => "confirmar borrado", Locale::En => "confirm delete" });
msg!(column_menu_label(name: &str) {
    Locale::Es => "acciones de la columna {name}",
    Locale::En => "actions of column {name}",
});
msg!(card_menu_label(name: &str) {
    Locale::Es => "acciones de la tarjeta {name}",
    Locale::En => "actions of card {name}",
});
msg!(search_placeholder() { Locale::Es => "buscar en el tablero", Locale::En => "search the board" });
msg!(search_invalid(max: usize) {
    Locale::Es => "la búsqueda admite hasta {max} caracteres, sin caracteres de control",
    Locale::En => "a search is at most {max} characters, with no control characters",
});
msg!(filter_mine() { Locale::Es => "solo lo mio", Locale::En => "only mine" });
msg!(filter_unassigned() { Locale::Es => "sin asignar", Locale::En => "unassigned" });
