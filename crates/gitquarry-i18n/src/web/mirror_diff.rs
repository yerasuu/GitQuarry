//! The "view difference" panel of the mirrors tab: a diverged ref against
//! its counterpart on the mirror's remote (#295).

use super::super::{Locale, msg};

msg!(view_button() { Locale::Es => "ver diferencia", Locale::En => "view difference" });
msg!(heading(ref_name: &str, label: &str) {
    Locale::Es => "diferencia de {ref_name} con «{label}»",
    Locale::En => "difference of {ref_name} with '{label}'",
});
msg!(prose() {
    Locale::Es => "Solo lectura: el ref remoto se trae a un repositorio temporal propio de esta vista, que se borra al terminar. Nada se mueve, se publica ni se empuja, y el ref traído nunca aparece como rama o tag de este repo.",
    Locale::En => "Read-only: the remote ref is fetched into a temporary repository of this view's own, deleted when it ends. Nothing is moved, published or pushed, and the fetched ref never shows up as a branch or tag of this repo.",
});
msg!(computed() {
    Locale::Es => "diferencia calculada; no se ha cambiado nada.",
    Locale::En => "difference computed; nothing was changed.",
});
msg!(side_local() { Locale::Es => "lado local", Locale::En => "local side" });
msg!(side_remote() { Locale::Es => "lado remoto", Locale::En => "remote side" });
msg!(merge_base(sha: &str) { Locale::Es => "base común: {sha}", Locale::En => "common base: {sha}" });
msg!(no_merge_base() {
    Locale::Es => "sin base común: las dos historias no tienen relación; los ficheros se cuentan desde un árbol vacío",
    Locale::En => "no common base: the two histories are unrelated; files are counted from an empty tree",
});
msg!(not_comparable() {
    Locale::Es => "uno de los lados apunta a un árbol o un blob: no hay commits que comparar",
    Locale::En => "one side points at a tree or a blob: there are no commits to compare",
});
pub fn commits_heading(locale: Locale, total: u64) -> String {
    match (locale, total) {
        (Locale::Es, 1) => "1 commit solo en este lado".to_string(),
        (Locale::En, 1) => "1 commit only on this side".to_string(),
        (Locale::Es, _) => format!("{total} commits solo en este lado"),
        (Locale::En, _) => format!("{total} commits only on this side"),
    }
}
msg!(commits_range(from: usize, to: usize, total: u64) {
    Locale::Es => "commits {from}-{to} de {total}",
    Locale::En => "commits {from}-{to} of {total}",
});
msg!(more_commits() { Locale::Es => "más commits", Locale::En => "more commits" });
msg!(first_commits() { Locale::Es => "volver al principio", Locale::En => "back to the start" });
msg!(remote_unlinked_hint() {
    Locale::Es => "los commits remotos no están en este repo: se muestran como texto, sin enlace",
    Locale::En => "remote commits are not in this repo: they are shown as text, without links",
});
msg!(none() { Locale::Es => "ninguno", Locale::En => "none" });
msg!(files_heading() {
    Locale::Es => "ficheros cambiados desde la base",
    Locale::En => "files changed since the base",
});
msg!(files_truncated(max: usize) {
    Locale::Es => "solo se muestran los primeros {max} ficheros",
    Locale::En => "only the first {max} files are shown",
});
msg!(view_file_button() { Locale::Es => "ver diff", Locale::En => "view diff" });
msg!(file_heading(side: &str) { Locale::Es => "diff del fichero, {side}", Locale::En => "file diff, {side}" });
msg!(file_binary() { Locale::Es => "fichero binario: no se muestra el diff", Locale::En => "binary file: no diff shown" });
msg!(file_too_large(bytes: u64) {
    Locale::Es => "fichero demasiado grande para mostrarlo ({bytes} bytes)",
    Locale::En => "file too large to show ({bytes} bytes)",
});
msg!(file_truncated() { Locale::Es => "diff recortado al límite de tamaño", Locale::En => "diff cut at the size limit" });
msg!(file_unchanged() {
    Locale::Es => "este lado no cambió ese fichero",
    Locale::En => "this side didn't change that file",
});
msg!(tag_lightweight() { Locale::Es => "tag ligero", Locale::En => "lightweight tag" });
msg!(tag_annotated() { Locale::Es => "tag anotado", Locale::En => "annotated tag" });
msg!(tag_signed() {
    Locale::Es => "tag firmado (firma sin verificar)",
    Locale::En => "signed tag (signature not verified)",
});
msg!(tag_target(target_type: &str, sha: &str) {
    Locale::Es => "apunta a {target_type} {sha}",
    Locale::En => "points at {target_type} {sha}",
});
msg!(tag_message_truncated() { Locale::Es => "(mensaje recortado)", Locale::En => "(message cut)" });
msg!(invalid_request() {
    Locale::Es => "petición de diferencia no válida",
    Locale::En => "invalid difference request",
});
msg!(refused_out_of_scope() {
    Locale::Es => "ese ref no está entre los que sincroniza este mirror",
    Locale::En => "that ref is not one this mirror syncs",
});
msg!(refused_missing_local() { Locale::Es => "este repo no tiene ese ref", Locale::En => "this repo has no such ref" });
msg!(refused_missing_remote() { Locale::Es => "el remoto no tiene ese ref", Locale::En => "the remote has no such ref" });
msg!(refused_moved_local() {
    Locale::Es => "el lado local ha cambiado desde que se mostró: vuelve a pedir la diferencia",
    Locale::En => "the local side changed since it was shown: ask for the difference again",
});
msg!(refused_moved_remote() {
    Locale::Es => "el lado remoto ha cambiado desde que se mostró: vuelve a pedir la diferencia",
    Locale::En => "the remote side changed since it was shown: ask for the difference again",
});
msg!(refused_too_large() {
    Locale::Es => "traer el ref remoto necesita más datos de los que permite el límite",
    Locale::En => "fetching the remote ref needs more data than the limit allows",
});
msg!(refused_timed_out() {
    Locale::Es => "traer el ref remoto ha tardado más de lo permitido",
    Locale::En => "fetching the remote ref took longer than allowed",
});
