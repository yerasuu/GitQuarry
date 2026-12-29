//! The release trash block of the mirrors tab: what an external mirror's
//! release deletions left recoverable, with its restore and purge buttons.

use super::super::{Locale, msg};

msg!(heading() { Locale::Es => "papelera de releases", Locale::En => "release trash" });
msg!(prose() {
    Locale::Es => "Releases y assets que un mirror o un usuario borró y que aún se pueden restaurar. Purgar los borra para siempre; lo que borró un mirror se purga solo al cumplir los días de papelera de ese mirror (30 si no se cambian).",
    Locale::En => "Releases and assets that a mirror or a user deleted and that can still be restored. Purging deletes them for good; what a mirror deleted is purged by itself after that mirror's days in the trash (30 unless changed).",
});
msg!(none() { Locale::Es => "La papelera está vacía.", Locale::En => "The trash is empty." });
msg!(header_tag() { Locale::Es => "tag", Locale::En => "tag" });
msg!(header_what() { Locale::Es => "contenido", Locale::En => "content" });
msg!(header_by() { Locale::Es => "borrado por", Locale::En => "deleted by" });
msg!(header_at() { Locale::Es => "fecha", Locale::En => "when" });
msg!(header_cause() { Locale::Es => "causa", Locale::En => "cause" });
msg!(header_status() { Locale::Es => "estado", Locale::En => "state" });
pub fn kind_release(locale: Locale, assets: usize) -> String {
    match (locale, assets) {
        (Locale::Es, 1) => "release completa (1 asset)".to_string(),
        (Locale::En, 1) => "whole release (1 asset)".to_string(),
        (Locale::Es, _) => format!("release completa ({assets} assets)"),
        (Locale::En, _) => format!("whole release ({assets} assets)"),
    }
}
msg!(kind_asset(filename: &str) { Locale::Es => "asset {filename}", Locale::En => "asset {filename}" });
msg!(kind_unknown() { Locale::Es => "desconocido", Locale::En => "unknown" });
msg!(status_trashed() { Locale::Es => "en la papelera", Locale::En => "trashed" });
msg!(status_restored() { Locale::Es => "restaurada", Locale::En => "restored" });
msg!(status_restoring() {
    Locale::Es => "restaurando (en curso)",
    Locale::En => "restoring (in progress)",
});
msg!(status_purging() {
    Locale::Es => "purgando (en curso)",
    Locale::En => "purging (in progress)",
});
msg!(status_unknown() {
    Locale::Es => "escrita por una versión más nueva",
    Locale::En => "written by a newer version",
});
msg!(restore_button() { Locale::Es => "restaurar", Locale::En => "restore" });
msg!(purge_button() { Locale::Es => "purgar", Locale::En => "purge" });
msg!(purge_confirm_label() {
    Locale::Es => "para purgar, escribe el id del registro",
    Locale::En => "to purge, type the record id",
});
msg!(restore_confirm() {
    Locale::Es => "¿restaurar este registro de la papelera?",
    Locale::En => "restore this trash record?",
});
msg!(restored_flash(tag: &str) { Locale::Es => "{tag} restaurado.", Locale::En => "{tag} restored." });
msg!(purged_flash(tag: &str) {
    Locale::Es => "{tag} purgado: sus bytes se borraron.",
    Locale::En => "{tag} purged: its bytes were deleted.",
});
msg!(invalid_id() {
    Locale::Es => "el id del registro de la papelera no es válido.",
    Locale::En => "the trash record id is not valid.",
});
msg!(purge_not_confirmed() {
    Locale::Es => "la confirmación no coincide con el id del registro: no se purgó nada.",
    Locale::En => "the confirmation doesn't match the record id: nothing was purged.",
});
msg!(wrong_repo() {
    Locale::Es => "ese registro no pertenece a este repo.",
    Locale::En => "that record doesn't belong to this repo.",
});
msg!(refused_no_release(tag: &str) {
    Locale::Es => "la release {tag} no existe.",
    Locale::En => "release {tag} doesn't exist.",
});
msg!(refused_no_asset(tag: &str, filename: &str) {
    Locale::Es => "la release {tag} no tiene el asset {filename}.",
    Locale::En => "release {tag} has no asset {filename}.",
});
msg!(refused_no_record() {
    Locale::Es => "ese registro ya no existe en la papelera.",
    Locale::En => "that record is no longer in the trash.",
});
msg!(refused_not_trashed() {
    Locale::Es => "ese registro ya se restauró, otra operación lo tiene en curso o lo escribió una versión más nueva.",
    Locale::En => "that record was restored already, another operation holds it, or a newer version wrote it.",
});
msg!(refused_busy(tag: &str) {
    Locale::Es => "la release {tag} cambió sin parar: vuelve a intentarlo.",
    Locale::En => "release {tag} kept changing: retry.",
});
msg!(refused_changed(tag: &str) {
    Locale::Es => "la release {tag} cambió desde que se leyó: vuelve a intentarlo.",
    Locale::En => "release {tag} changed since it was read: retry.",
});
msg!(restore_conflict(tag: &str) {
    Locale::Es => "no se restauró: el tag {tag} ya tiene una release o ese asset ya existe. Bórrala o renómbralo y restaura de nuevo.",
    Locale::En => "not restored: tag {tag} has a release again or that asset already exists. Delete or rename it and restore again.",
});
