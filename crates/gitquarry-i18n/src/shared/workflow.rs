//! A repo's issue workflow states — what `domain::workflow::set_states`
//! refuses a save with.

use super::super::{Locale, msg};

msg!(invalid_line(line: &str) {
    Locale::Es => "linea invalida (se espera id | nombre, o id | nombre | terminal): {line}",
    Locale::En => "invalid line (expected id | name, or id | name | terminal): {line}",
});
msg!(invalid_id(id: &str) {
    Locale::Es => "id de estado invalido (a-z, 0-9 y '-', max 32): {id}",
    Locale::En => "invalid state id (a-z, 0-9 and '-', max 32): {id}",
});
msg!(invalid_name(id: &str) {
    Locale::Es => "nombre invalido para el estado \"{id}\" (vacio, demasiado largo o con caracteres de control)",
    Locale::En => "invalid name for state \"{id}\" (empty, too long, or with control characters)",
});
msg!(duplicate_id(id: &str) {
    Locale::Es => "el id de estado \"{id}\" aparece mas de una vez",
    Locale::En => "state id \"{id}\" appears more than once",
});
msg!(too_many(max: usize) {
    Locale::Es => "demasiados estados (max {max})",
    Locale::En => "too many states (max {max})",
});
msg!(needs_both_kinds() {
    Locale::Es => "el flujo necesita al menos un estado abierto y uno terminal",
    Locale::En => "the workflow needs at least one open state and one terminal state",
});
msg!(state_in_use(id: &str) {
    Locale::Es => "el estado \"{id}\" lo usan issues existentes: muevelos a otro estado antes de borrarlo",
    Locale::En => "state \"{id}\" is used by existing issues: move them to another state before deleting it",
});
msg!(state_kind_in_use(id: &str) {
    Locale::Es => "el estado \"{id}\" lo usan issues existentes: no puede pasar de abierto a terminal ni al reves",
    Locale::En => "state \"{id}\" is used by existing issues: it can't switch between open and terminal",
});
