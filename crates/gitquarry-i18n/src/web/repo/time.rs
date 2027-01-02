//! Copy for the time logged on issues and added up on milestones.

use super::super::super::{Locale, msg};

msg!(heading() { Locale::Es => "tiempo", Locale::En => "time" });
msg!(estimate_label() { Locale::Es => "tiempo estimado", Locale::En => "time estimate" });
msg!(estimate_placeholder() { Locale::Es => "p. ej. 8h (vacío lo quita)", Locale::En => "e.g. 8h (empty removes it)" });
msg!(spent(time: &str) { Locale::Es => "dedicado: {time}", Locale::En => "spent: {time}" });
msg!(spent_of(time: &str, estimate: &str) {
    Locale::Es => "dedicado: {time} de {estimate}",
    Locale::En => "spent: {time} of {estimate}",
});
msg!(remaining(time: &str) { Locale::Es => "quedan {time}", Locale::En => "{time} left" });
msg!(over(time: &str) { Locale::Es => "{time} de más", Locale::En => "{time} over" });
msg!(unavailable() {
    Locale::Es => "no se ha podido leer el tiempo apuntado",
    Locale::En => "the logged time couldn't be read",
});
pub fn unreadable_entries(locale: Locale, count: usize) -> String {
    match (locale, count) {
        (Locale::Es, 1) => "1 apunte no se puede leer y no está en la suma".to_string(),
        (Locale::En, 1) => "1 entry can't be read and is missing from the total".to_string(),
        (Locale::Es, _) => format!("{count} apuntes no se pueden leer y no están en la suma"),
        (Locale::En, _) => format!("{count} entries can't be read and are missing from the total"),
    }
}
msg!(damaged_entry() { Locale::Es => "apunte ilegible", Locale::En => "damaged entry" });
msg!(entries_summary() { Locale::Es => "apuntes", Locale::En => "entries" });
msg!(log_summary() { Locale::Es => "apuntar tiempo", Locale::En => "log time" });
msg!(duration_label() { Locale::Es => "duración", Locale::En => "duration" });
msg!(duration_placeholder() { Locale::Es => "1h30m, 1,5h o 90m", Locale::En => "1h30m, 1.5h or 90m" });
msg!(day_label() { Locale::Es => "día", Locale::En => "day" });
msg!(note_label() { Locale::Es => "nota", Locale::En => "note" });
msg!(log_button() { Locale::Es => "apuntar", Locale::En => "log" });
msg!(save_button() { Locale::Es => "guardar", Locale::En => "save" });
msg!(edit_entry() { Locale::Es => "editar el apunte", Locale::En => "edit entry" });
msg!(delete_entry() { Locale::Es => "borrar el apunte", Locale::En => "delete entry" });
msg!(delete_confirm() { Locale::Es => "¿Borrar este apunte de tiempo?", Locale::En => "Delete this time entry?" });
msg!(edited() { Locale::Es => "(editado)", Locale::En => "(edited)" });
msg!(bad_duration(typed: &str) {
    Locale::Es => "«{typed}» no es una duración: escribe algo como 1h30m, 1,5h o 90m",
    Locale::En => "\"{typed}\" is not a duration: write something like 1h30m, 1.5h or 90m",
});
msg!(entry_out_of_range(max: &str) {
    Locale::Es => "un apunte va de 1 min a {max}",
    Locale::En => "an entry is from 1 min to {max}",
});
msg!(estimate_out_of_range(max: &str) {
    Locale::Es => "el tiempo estimado va de 1 min a {max}; déjalo vacío para quitarlo",
    Locale::En => "the time estimate is from 1 min to {max}; leave it empty to remove it",
});
msg!(refused_entry(max: usize) {
    Locale::Es => "revisa el día, que no puede ser futuro, y la nota, de {max} bytes como mucho",
    Locale::En => "check the day, which can't be in the future, and the note, of {max} bytes at most",
});
msg!(entry_changed() {
    Locale::Es => "el apunte ha cambiado mientras tanto: revísalo y vuelve a guardar",
    Locale::En => "the entry changed meanwhile: check it and save again",
});
msg!(too_many(max: usize) {
    Locale::Es => "esta tarea ya tiene {max} apuntes de tiempo, que es el máximo",
    Locale::En => "this task already has {max} time entries, which is the most it can have",
});

msg!(milestone_estimated(time: &str) { Locale::Es => "estimado: {time}", Locale::En => "estimated: {time}" });
pub fn milestone_without_estimate(locale: Locale, count: u32) -> String {
    match (locale, count) {
        (Locale::Es, 1) => "1 tarea sin tiempo estimado".to_string(),
        (Locale::En, 1) => "1 task has no time estimate".to_string(),
        (Locale::Es, _) => format!("{count} tareas sin tiempo estimado"),
        (Locale::En, _) => format!("{count} tasks have no time estimate"),
    }
}
msg!(milestone_partial() {
    Locale::Es => "falta algo que no se puede leer: la suma puede quedarse corta",
    Locale::En => "something that can't be read is missing: the totals may fall short",
});
