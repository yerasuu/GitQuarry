//! Forced sync of a diverged mirror ref (#296): the two buttons of the
//! difference panel, the preview with its confirmation, and the list of
//! forced overwrites with their restore button.

use super::super::{Locale, msg};

msg!(local_wins_button() {
    Locale::Es => "igualar el remoto a este repo…",
    Locale::En => "make the remote equal this repo…",
});
msg!(remote_wins_button() {
    Locale::Es => "igualar este repo al remoto…",
    Locale::En => "make this repo equal the remote…",
});
msg!(heading(ref_name: &str, label: &str) {
    Locale::Es => "forzar {ref_name} con «{label}»",
    Locale::En => "force {ref_name} with '{label}'",
});
msg!(direction_local_wins() {
    Locale::Es => "la versión de este repo sustituye a la del remoto: se sobrescribe el remoto",
    Locale::En => "this repo's version replaces the remote's: the remote is overwritten",
});
msg!(direction_remote_wins() {
    Locale::Es => "la versión del remoto sustituye a la de este repo: se sobrescribe este repo",
    Locale::En => "the remote's version replaces this repo's: this repo is overwritten",
});
pub fn prose(locale: Locale, days: u32) -> String {
    match (locale, days) {
        (Locale::Es, 1) => "Sobrescribe un lado de este ref. El sha sobrescrito queda registrado y se puede restaurar con un botón durante 1 día; sus objetos se conservan en este repo durante ese plazo. Si cualquiera de los dos lados cambia antes de confirmar, no se fuerza nada.".to_string(),
        (Locale::En, 1) => "Overwrites one side of this ref. The overwritten sha is recorded and can be restored with a button for 1 day; its objects are kept in this repo for that long. If either side changes before you confirm, nothing is forced.".to_string(),
        (Locale::Es, _) => format!("Sobrescribe un lado de este ref. El sha sobrescrito queda registrado y se puede restaurar con un botón durante {days} días; sus objetos se conservan en este repo durante ese plazo. Si cualquiera de los dos lados cambia antes de confirmar, no se fuerza nada."),
        (Locale::En, _) => format!("Overwrites one side of this ref. The overwritten sha is recorded and can be restored with a button for {days} days; its objects are kept in this repo for that long. If either side changes before you confirm, nothing is forced."),
    }
}
msg!(overwritten_label() { Locale::Es => "sobrescrito", Locale::En => "overwritten" });
msg!(written_label() { Locale::Es => "queda", Locale::En => "written" });
pub fn lost_heading(locale: Locale, total: u64) -> String {
    match (locale, total) {
        (Locale::Es, 1) => "1 commit que pierde el lado sobrescrito".to_string(),
        (Locale::En, 1) => "1 commit the overwritten side loses".to_string(),
        (Locale::Es, _) => format!("{total} commits que pierde el lado sobrescrito"),
        (Locale::En, _) => format!("{total} commits the overwritten side loses"),
    }
}
msg!(lost_more(more: u64) { Locale::Es => "y {more} más", Locale::En => "and {more} more" });
msg!(lost_none() {
    Locale::Es => "el lado sobrescrito no pierde ningún commit propio",
    Locale::En => "the overwritten side loses no commit of its own",
});
msg!(not_comparable() {
    Locale::Es => "uno de los lados apunta a un árbol o un blob: no hay commits que listar",
    Locale::En => "one side points at a tree or a blob: there are no commits to list",
});
msg!(head_warning() {
    Locale::Es => "es la rama por defecto de este repo: hay que confirmarlo aparte",
    Locale::En => "this is this repo's default branch: it needs its own confirmation",
});
msg!(head_checkbox() {
    Locale::Es => "confirmo que se fuerza la rama por defecto",
    Locale::En => "I confirm forcing the default branch",
});
msg!(type_ref_label(ref_name: &str) {
    Locale::Es => "escribe {ref_name} para confirmar",
    Locale::En => "type {ref_name} to confirm",
});
msg!(confirm_button() { Locale::Es => "forzar", Locale::En => "force" });
msg!(previewed() {
    Locale::Es => "vista previa calculada; no se ha cambiado nada.",
    Locale::En => "preview computed; nothing was changed.",
});
msg!(forced_flash(ref_name: &str) {
    Locale::Es => "{ref_name} forzado; el sha sobrescrito se puede restaurar desde la lista de sobrescrituras.",
    Locale::En => "{ref_name} forced; the overwritten sha can be restored from the list of overwrites.",
});
msg!(invalid_request() {
    Locale::Es => "petición de forzado no válida",
    Locale::En => "invalid force request",
});
msg!(refused_not_previewed() {
    Locale::Es => "forzar necesita los dos shas de su vista previa: vuelve a pedirla",
    Locale::En => "forcing needs the two shas of its preview: ask for it again",
});
msg!(refused_in_sync() {
    Locale::Es => "los dos lados ya tienen el mismo sha: no hay nada que forzar",
    Locale::En => "both sides already hold the same sha: there is nothing to force",
});
msg!(refused_not_diverged() {
    Locale::Es => "un lado solo va por delante del otro, no han divergido: la próxima sincronización lo avanza sin forzar",
    Locale::En => "one side is only ahead of the other, not diverged: the next sync fast-forwards it without a force",
});
msg!(refused_direction() {
    Locale::Es => "la dirección de este mirror no puede escribir ese lado",
    Locale::En => "this mirror's direction can't write that side",
});
msg!(refused_protected() {
    Locale::Es => "una rama o un tag protegido nunca se fuerza",
    Locale::En => "a protected branch or tag is never forced",
});
msg!(refused_head() {
    Locale::Es => "la rama por defecto necesita su propia confirmación",
    Locale::En => "the default branch needs its own confirmation",
});
msg!(refused_mismatch() {
    Locale::Es => "el nombre escrito no es el nombre completo del ref: no se ha forzado nada",
    Locale::En => "the typed name isn't the ref's full name: nothing was forced",
});
msg!(refused_capped(cap: usize) {
    Locale::Es => "este mirror ya ha forzado {cap} refs en las últimas 24 horas: no se fuerzan más por ahora",
    Locale::En => "this mirror already forced {cap} refs in the last 24 hours: no more are forced for now",
});
msg!(refused_policy(reason: &str) {
    Locale::Es => "la política de este repo lo rechaza: {reason}",
    Locale::En => "this repo's own policy refuses it: {reason}",
});
msg!(records_heading() { Locale::Es => "sobrescrituras forzadas", Locale::En => "forced overwrites" });
msg!(records_none() { Locale::Es => "ninguna", Locale::En => "none" });
msg!(header_ref() { Locale::Es => "ref", Locale::En => "ref" });
msg!(header_side() { Locale::Es => "lado sobrescrito", Locale::En => "overwritten side" });
msg!(header_shas() { Locale::Es => "antes → después", Locale::En => "before → after" });
msg!(header_at() { Locale::Es => "fecha", Locale::En => "when" });
msg!(header_by() { Locale::Es => "por", Locale::En => "by" });
msg!(forced_by_policy(level: &str) {
    Locale::Es => "automático: {level}",
    Locale::En => "automatic: {level}",
});
msg!(restore_button() { Locale::Es => "restaurar", Locale::En => "restore" });
msg!(restored_label(by: &str) { Locale::Es => "restaurado por {by}", Locale::En => "restored by {by}" });
msg!(expired_label() { Locale::Es => "caducado", Locale::En => "expired" });
msg!(former_remote_label() { Locale::Es => "en un remoto anterior", Locale::En => "on a former remote" });
msg!(recovery_hint() {
    Locale::Es => "a mano, desde un clon que aún tenga ese sha:",
    Locale::En => "by hand, from a clone that still has that sha:",
});
msg!(restored_flash(ref_name: &str) {
    Locale::Es => "{ref_name} restaurado al sha que tenía antes de forzarlo.",
    Locale::En => "{ref_name} restored to the sha it had before it was forced.",
});
msg!(restored_already_flash(ref_name: &str) {
    Locale::Es => "{ref_name} ya volvía a tener ese sha; se ha marcado como restaurado.",
    Locale::En => "{ref_name} already held that sha again; marked as restored.",
});
msg!(invalid_restore() {
    Locale::Es => "petición de restauración no válida",
    Locale::En => "invalid restore request",
});
msg!(restore_refused_no_record() {
    Locale::Es => "no hay ninguna sobrescritura de ese ref que se pueda restaurar (ninguna, ya restaurada, caducada o en un remoto anterior)",
    Locale::En => "no forced overwrite of that ref can be restored (none, restored already, expired or on a former remote)",
});
msg!(restore_refused_moved(sha: &str) {
    Locale::Es => "el ref ha cambiado a {sha} desde que se forzó: una restauración nunca lo sobrescribe",
    Locale::En => "the ref moved to {sha} since it was forced: a restore never overwrites that",
});
msg!(restore_refused_gone() {
    Locale::Es => "el ref ya no existe: una restauración nunca lo vuelve a crear",
    Locale::En => "the ref no longer exists: a restore never recreates it",
});
msg!(restore_refused_objects_missing() {
    Locale::Es => "los objetos del sha sobrescrito ya no están en este repo",
    Locale::En => "the overwritten sha's objects are no longer in this repo",
});
