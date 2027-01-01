//! A repo's issue priorities and kinds — what
//! `domain::issue_fields::set_priorities`/`set_kinds` refuse a save with.

use super::super::{Locale, msg};

msg!(invalid_line(line: &str) {
    Locale::Es => "línea inválida (se espera id | nombre): {line}",
    Locale::En => "invalid line (expected id | name): {line}",
});
msg!(invalid_kind_line(line: &str) {
    Locale::Es => "línea inválida (se espera id | nombre, o id | nombre | nivel): {line}",
    Locale::En => "invalid line (expected id | name, or id | name | level): {line}",
});
msg!(invalid_level(id: &str, max: u8) {
    Locale::Es => "nivel inválido para \"{id}\" (de 1 a {max}, o vacío para no tener)",
    Locale::En => "invalid level for \"{id}\" (1 to {max}, or empty for none)",
});
msg!(invalid_id(id: &str) {
    Locale::Es => "id inválido (a-z, 0-9 y '-', max 32, y no \"none\"): {id}",
    Locale::En => "invalid id (a-z, 0-9 and '-', max 32, and not \"none\"): {id}",
});
msg!(invalid_name(id: &str) {
    Locale::Es => "nombre inválido para \"{id}\" (vacío, demasiado largo, con espacios alrededor, \"|\" o caracteres de control)",
    Locale::En => "invalid name for \"{id}\" (empty, too long, or with spaces around it, \"|\" or control characters)",
});
msg!(duplicate_id(id: &str) {
    Locale::Es => "el id \"{id}\" aparece más de una vez",
    Locale::En => "id \"{id}\" appears more than once",
});
msg!(too_many(max: usize) {
    Locale::Es => "demasiadas entradas (max {max})",
    Locale::En => "too many entries (max {max})",
});
msg!(priority_in_use(id: &str) {
    Locale::Es => "la prioridad \"{id}\" la usan o pueden usarla tareas existentes: cámbialas de prioridad antes de borrarla",
    Locale::En => "priority \"{id}\" is, or may be, used by existing tasks: change their priority before deleting it",
});
msg!(kind_in_use(id: &str) {
    Locale::Es => "el tipo \"{id}\" lo usan o pueden usarlo tareas existentes: cámbialas de tipo antes de borrarlo",
    Locale::En => "kind \"{id}\" is, or may be, used by existing tasks: change their kind before deleting it",
});
