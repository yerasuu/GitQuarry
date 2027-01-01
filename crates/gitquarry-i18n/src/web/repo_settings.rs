use super::super::{Locale, msg};

// Reused across several of the page's sub-forms (default branch, protected
// branches/tags, topics, repo conf, the per-row permission grid) — all six
// submit buttons say exactly "save", so one message covers every call site
// instead of six near-identical entries (same dedup the groups.rs catalog
// already uses for its own "remove" button, reused across owner/team rows).
msg!(save_button() { Locale::Es => "guardar", Locale::En => "save" });
msg!(change_perm_confirm(username: &str) {
    Locale::Es => "¿cambiar el acceso de '{username}' a este repo?",
    Locale::En => "change '{username}''s access to this repo?",
});
msg!(save_general_confirm() {
    Locale::Es => "¿guardar los ajustes generales? incluye visibilidad y archivado.",
    Locale::En => "save general settings? this includes visibility and archived state.",
});
msg!(save_protected_branches_confirm() {
    Locale::Es => "¿guardar la lista de ramas protegidas? quitar una entrada le retira la protección.",
    Locale::En => "save the protected branches list? removing an entry unprotects it.",
});
msg!(save_protected_tags_confirm() {
    Locale::Es => "¿guardar la lista de tags protegidos? quitar una entrada le retira la protección.",
    Locale::En => "save the protected tags list? removing an entry unprotects it.",
});
msg!(save_required_reviewers_confirm() {
    Locale::Es => "¿guardar la lista de reviewers requeridos?",
    Locale::En => "save the required reviewers list?",
});
msg!(save_require_signed_commits_confirm() {
    Locale::Es => "¿guardar la lista de ramas con commits firmados requeridos? quitar una entrada le retira el requisito.",
    Locale::En => "save the signed-commits-required branch list? removing an entry drops the requirement.",
});
msg!(save_labels_confirm() {
    Locale::Es => "¿guardar las etiquetas? una etiqueta quitada de la lista se elimina también de las tareas y los MRs existentes.",
    Locale::En => "save labels? a label removed from the list is also removed from existing tasks and MRs.",
});

// Both the delete-repo and move-repo forms end their confirmation prose the
// same way: "... Type the full name (<code>repo</code>) to confirm." — shared
// so the wording only has to agree in one place.
msg!(type_full_name_prefix() { Locale::Es => "Escribe el nombre completo (", Locale::En => "Type the full name (" });
msg!(to_confirm_suffix() { Locale::Es => ") para confirmar.", Locale::En => ") to confirm." });

msg!(restore_repo_label() { Locale::Es => "restaurar repo", Locale::En => "restore repo" });
msg!(restore_repo_hint() {
    Locale::Es => "Restaurar el repo reanuda los mirrors y webhooks que tenía activos.",
    Locale::En => "Restoring the repo resumes the mirrors and webhooks it had active.",
});
pub fn deleted_repo_notice(locale: Locale, days_left: u64) -> String {
    match (locale, days_left) {
        (Locale::Es, 1) => {
            "Este repo fue borrado. Se purgará de forma irreversible en 1 día si no lo restaurás antes.".to_string()
        }
        (Locale::En, 1) => {
            "This repo was deleted. It will be permanently purged in 1 day unless you restore it first.".to_string()
        }
        (Locale::Es, _) => format!(
            "Este repo fue borrado. Se purgará de forma irreversible en {days_left} días si no lo restaurás antes."
        ),
        (Locale::En, _) => format!(
            "This repo was deleted. It will be permanently purged in {days_left} days unless you restore it first."
        ),
    }
}

// Admin-only: skips the rest of the grace window instead of waiting for
// `mirror::deleted_repo_sweep`. Same displayed text for heading and button
// as `delete_repo_label` does for its own form.
msg!(force_purge_label() { Locale::Es => "eliminar ahora (admin)", Locale::En => "delete now (admin)" });
msg!(force_purge_prose() {
    Locale::Es => "Solo administradores: se salta el resto de la ventana de gracia y purga de inmediato, sin posibilidad de restaurar. ",
    Locale::En => "Admins only: skips the rest of the grace window and purges immediately, with no way to restore. ",
});

msg!(default_branch_heading() { Locale::Es => "rama por defecto", Locale::En => "default branch" });

msg!(protected_branches_heading() { Locale::Es => "ramas protegidas", Locale::En => "protected branches" });
msg!(protected_branches_prose(branches: &str) {
    Locale::Es => "Rechaza force-push y borrado. Solo un propietario (del repo o de su grupo propietario) puede pushear directamente. Ramas disponibles: {branches}.",
    Locale::En => "Rejects force-push and deletion. Only an owner (of the repo or its owning group) may push directly. Available branches: {branches}.",
});
msg!(protected_branches_placeholder() { Locale::Es => "main, release/1.0", Locale::En => "main, release/1.0" });

msg!(protected_tags_heading() { Locale::Es => "tags protegidos", Locale::En => "protected tags" });
msg!(protected_tags_prose(tags: &str) {
    Locale::Es => "Rechaza mover o borrar, sea fast-forward o no. Solo un propietario (del repo o de su grupo propietario) puede pushear directamente. Tags disponibles: {tags}.",
    Locale::En => "Rejects moving or deleting, fast-forward or not. Only an owner (of the repo or its owning group) may push directly. Available tags: {tags}.",
});
msg!(protected_tags_placeholder() { Locale::Es => "v1.0, v2.0", Locale::En => "v1.0, v2.0" });

msg!(require_signed_commits_heading() { Locale::Es => "commits firmados", Locale::En => "signed commits" });
msg!(require_signed_commits_prose(branches: &str) {
    Locale::Es => "Rechaza cualquier commit que no venga firmado con una clave GPG registrada en una cuenta con permiso de push (no alcanza con cualquier firma válida). Ramas disponibles: {branches}.",
    Locale::En => "Rejects any commit that doesn't carry a GPG signature from a key registered to an account with push permission (any valid signature isn't enough on its own). Available branches: {branches}.",
});
msg!(require_signed_commits_placeholder() { Locale::Es => "main, release/1.0", Locale::En => "main, release/1.0" });

msg!(topics_heading() { Locale::Es => "temas", Locale::En => "topics" });
msg!(topics_prose() {
    Locale::Es => "Etiquetas libres para categorizar/buscar — normalizadas a minúsculas, solo letras/números/guion. Cada una enlaza a la búsqueda del índice.",
    Locale::En => "Free-form labels for categorizing/searching — normalized to lowercase, letters/numbers/hyphen only. Each one links to the index search.",
});
msg!(topics_placeholder() { Locale::Es => "rust, cli, git", Locale::En => "rust, cli, git" });

msg!(required_reviewers_heading() { Locale::Es => "reviewers requeridos", Locale::En => "required reviewers" });
msg!(required_reviewers_prose() {
    Locale::Es => "Deben aprobar antes de poder mergear un MR, además de lo que pida un CODEOWNERS en la raíz del repo para los archivos que toque.",
    Locale::En => "Must approve before an MR can merge, on top of whatever a CODEOWNERS file at the repo root additionally requires for the files it touches.",
});
msg!(required_reviewers_without_grant(names: &str) {
    Locale::Es => "Ya no tienen acceso concedido en este repo, o solo como guests: {names}. Su aprobación se sigue exigiendo y no cuenta mientras no tengan un rol superior. Tampoco cuenta la de una cuenta nueva con el nombre de la que pediste. Quítalos de la lista para dejar de pedirla; volver a añadir un nombre se la pide a quien lo tiene ahora.",
    Locale::En => "No longer have access granted on this repo, or only as guests: {names}. Their approval is still required and doesn't count while they have no higher role. Nor does that of a new account with the name of the one you asked for. Remove them from the list to stop asking for it; adding a name again asks whoever has it now.",
});
msg!(required_reviewers_placeholder() { Locale::Es => "alice, bob", Locale::En => "alice, bob" });

msg!(close_issues_heading() { Locale::Es => "cierre de tareas al mergear", Locale::En => "closing tasks on merge" });
msg!(close_issues_prose() {
    Locale::Es => "Un MR mergeado cierra las tareas que su título o descripción nombran con closes #N (o fixes, resolves). Por defecto solo las cierra un merge a la rama por defecto, como en GitHub; un merge a otra rama las deja abiertas.",
    Locale::En => "A merged MR closes the tasks its title or description names with closes #N (or fixes, resolves). By default only a merge into the default branch closes them, as on GitHub; a merge into another branch leaves them open.",
});
msg!(close_issues_default_branch() {
    Locale::Es => "solo merges a la rama por defecto",
    Locale::En => "only merges into the default branch",
});
msg!(close_issues_any_branch() { Locale::Es => "merges a cualquier rama", Locale::En => "merges into any branch" });
msg!(close_issues_saved() { Locale::Es => "cierre de tareas actualizado.", Locale::En => "task closing updated." });
msg!(close_issues_unknown(value: &str) {
    Locale::Es => "regla de cierre de tareas desconocida: {value}",
    Locale::En => "unknown task-closing rule: {value}",
});

msg!(labels_heading() { Locale::Es => "etiquetas", Locale::En => "labels" });
msg!(labels_prose() {
    Locale::Es => "Vocabulario de etiquetas asignables a tareas y merge requests de este repo, formato nombre:#color separado por comas.",
    Locale::En => "This repo's label vocabulary, assignable to tasks and merge requests, name:#color pairs, comma-separated.",
});
msg!(labels_placeholder() { Locale::Es => "bug:#d73a4a, mejora:#a2eeef", Locale::En => "bug:#d73a4a, enhancement:#a2eeef" });

msg!(workflow_heading() { Locale::Es => "flujo de tareas", Locale::En => "task workflow" });
msg!(workflow_prose() {
    Locale::Es => "Estados por los que pasa una tarea, uno por línea y en orden: id | nombre, o id | nombre | terminal para los que la cierran. Una tarea nueva entra en el primer estado no terminal; cerrar lleva al primer terminal. Un estado que usa alguna tarea no se puede borrar ni cambiar entre abierto y terminal.",
    Locale::En => "The states a task moves through, one per line and in order: id | name, or id | name | terminal for those that close it. A new task starts in the first non-terminal state; closing moves it to the first terminal one. A state any task is in can't be deleted or switched between open and terminal.",
});
msg!(save_workflow_confirm() {
    Locale::Es => "¿guardar el flujo de tareas?",
    Locale::En => "save the task workflow?",
});
msg!(workflow_saved() { Locale::Es => "flujo de tareas actualizado.", Locale::En => "task workflow updated." });

msg!(issue_fields_heading() { Locale::Es => "prioridades y tipos", Locale::En => "priorities and kinds" });
msg!(issue_fields_prose() {
    Locale::Es => "Prioridades y tipos que puede llevar una tarea, uno por línea: id | nombre. Las prioridades van de mayor a menor; ordenar por prioridad sigue este orden. Vacío vuelve a los valores por defecto. Una entrada que usa alguna tarea no se puede borrar. Un tipo puede llevar además un nivel: id | nombre | nivel, con 1 como el más alto. Una tarea solo puede colgar de otra cuyo tipo tenga un nivel más alto; un tipo sin nivel vale en cualquier sitio. Cambiar los niveles no toca lo ya guardado.",
    Locale::En => "The priorities and kinds a task can carry, one per line: id | name. Priorities go from highest to lowest; sorting by priority follows this order. Empty goes back to the defaults. An entry any task uses can't be deleted. A kind can also carry a level: id | name | level, with 1 the highest. A task can only sit under one whose kind has a higher level; a kind with no level fits anywhere. Changing the levels leaves what is stored as it is.",
});
msg!(issue_priorities_label() { Locale::Es => "prioridades", Locale::En => "priorities" });
msg!(issue_kinds_label() { Locale::Es => "tipos", Locale::En => "kinds" });
msg!(save_issue_priorities_confirm() {
    Locale::Es => "¿guardar las prioridades de tareas?",
    Locale::En => "save the task priorities?",
});
msg!(save_issue_kinds_confirm() {
    Locale::Es => "¿guardar los tipos de tareas?",
    Locale::En => "save the task kinds?",
});
msg!(issue_priorities_saved() { Locale::Es => "prioridades de tareas actualizadas.", Locale::En => "task priorities updated." });
msg!(issue_kinds_saved() { Locale::Es => "tipos de tareas actualizados.", Locale::En => "task kinds updated." });

msg!(lfs_limit_heading() { Locale::Es => "límite de tamaño (LFS)", Locale::En => "size limit (LFS)" });
msg!(lfs_limit_prose() {
    Locale::Es => "Rechaza un push que introduzca un blob por encima de este tamaño y no convertido a puntero LFS. Vacío: sin límite.",
    Locale::En => "Rejects a push that introduces a blob over this size and not converted to an LFS pointer. Empty: no limit.",
});
msg!(lfs_limit_placeholder() { Locale::Es => "50M (número + B/K/M/G)", Locale::En => "50M (number + B/K/M/G)" });

msg!(repo_conf_heading() { Locale::Es => "ajustes del repo", Locale::En => "repo settings" });
// Prose is split around the `<code>repo/.conf/config.json</code>` element —
// the path itself stays untranslated (a literal S3 key, not language-bound).
msg!(repo_conf_prose_prefix() { Locale::Es => "Se guarda en ", Locale::En => "Stored in " });
msg!(repo_conf_prose_suffix() {
    Locale::Es => " dentro del bucket. Privado: solo quien tiene permiso sobre el lo ve y lo lee, por la web, HTTP y ssh://; para los demas no existe (404).",
    Locale::En => " inside the bucket. Private: only those with a permission on it see and read it, over the web, HTTP and ssh://; to everyone else it doesn't exist (404).",
});
msg!(field_label_description() { Locale::Es => "descripción", Locale::En => "description" });
msg!(field_label_owner() { Locale::Es => "propietario", Locale::En => "owner" });
msg!(field_label_visibility() { Locale::Es => "visibilidad", Locale::En => "visibility" });
msg!(field_label_archived() { Locale::Es => "archivado", Locale::En => "archived" });
msg!(owner_option_none() { Locale::Es => "(ninguno)", Locale::En => "(none)" });
msg!(owner_derived_from_namespace_hint() {
    Locale::Es => "(según el namespace del repo; para cambiarlo, mueve el repo más abajo)",
    Locale::En => "(from the repo's own namespace; to change it, move the repo below)",
});
msg!(visibility_public_option() { Locale::Es => "público", Locale::En => "public" });
msg!(visibility_limited_option() {
    Locale::Es => "limitado (solo usuarios con sesión iniciada)",
    Locale::En => "limited (logged-in users only)",
});
msg!(visibility_private_option() { Locale::Es => "privado", Locale::En => "private" });
msg!(visibility_unlisted_option() {
    Locale::Es => "oculto (no se lista; lo abre cualquiera con el enlace)",
    Locale::En => "unlisted (not listed; anyone with the link can open it)",
});
msg!(visibility_unlisted_hint() {
    Locale::Es => "Oculto no es secreto: el nombre de un repo se puede adivinar, y quien lo conozca puede leerlo y clonarlo sin iniciar sesión. Solo evita que aparezca en el índice, la búsqueda, los perfiles y la federación. Para restringir la lectura, elige privado.",
    Locale::En => "Unlisted is not secret: a repo's name can be guessed, and anyone who knows it can read and clone the repo without signing in. It only keeps the repo off the index, search, profiles and federation. To restrict reading, choose private.",
});
msg!(general_confirm_hint() {
    Locale::Es => "Solo hace falta para cambiar la visibilidad o desarchivar el repo, que reanuda sus mirrors.",
    Locale::En => "Only needed to change the visibility or to unarchive the repo, which resumes its mirrors.",
});
msg!(archived_checkbox_hint() {
    Locale::Es => "rechaza pushes y cambios en ramas, etiquetas, releases y merge requests, se mantiene visible/clonable",
    Locale::En => "rejects pushes and changes to branches, tags, releases and merge requests, stays visible/clonable",
});
msg!(field_label_is_template() { Locale::Es => "plantilla", Locale::En => "template" });
msg!(is_template_checkbox_hint() {
    Locale::Es => "otros pueden crear repos nuevos a partir de este",
    Locale::En => "others can create new repos from this one",
});

// Used for both the heading and the button — same displayed text either way.
msg!(delete_repo_label() { Locale::Es => "eliminar repo", Locale::En => "delete repo" });
msg!(delete_repo_prose_intro() { Locale::Es => "Irreversible: elimina ", Locale::En => "Irreversible: deletes " });
msg!(delete_repo_prose_pack_note() {
    Locale::Es => ", y cada pack de este repo en el bucket. ",
    Locale::En => ", and every pack of this repo in the bucket. ",
});

msg!(move_repo_heading() { Locale::Es => "mover repo", Locale::En => "move repo" });
msg!(move_repo_prose_intro() {
    Locale::Es => "Cambia el nombre/namespace público del repo. El almacenamiento interno no se mueve (es solo un cambio de metadato, ningún objeto se recopia), pero cada URL de clonado de la ruta actual deja de resolver de inmediato. ",
    Locale::En => "Changes the repo's public name/namespace. The internal storage doesn't move (it's just a metadata change, no object gets re-copied), but every clone URL of the current path stops resolving immediately. ",
});
msg!(new_namespace_label() { Locale::Es => "nuevo namespace", Locale::En => "new namespace" });
msg!(new_name_label() { Locale::Es => "nuevo nombre", Locale::En => "new name" });
msg!(new_name_placeholder() { Locale::Es => "proyecto", Locale::En => "project" });
msg!(new_name_hint() {
    Locale::Es => "cualquier texto vale; la url se genera a partir de este nombre.",
    Locale::En => "any text works; the url is generated from this name."
});
msg!(move_drop_grants_label() {
    Locale::Es => "retirar también todos los permisos dados a usuarios en este repo, incluido el tuyo; no se puede deshacer. Lo que conceda el namespace de destino se mantiene.",
    Locale::En => "also remove every permission given to users on this repo, yours included; this can't be undone. What the destination namespace grants stays.",
});
msg!(
    /// The repo is at `new_name`, with grants that were to go still on it.
    move_grants_left(new_name: &str) {
        Locale::Es => "el repo se movió a {new_name}, pero no se pudieron retirar todos sus permisos; quítalos en su sección de permisos",
        Locale::En => "the repo moved to {new_name}, but not every permission on it could be removed; remove them in its permissions section",
    }
);
msg!(confirm_label() { Locale::Es => "confirmar", Locale::En => "confirm" });
msg!(move_button() { Locale::Es => "mover", Locale::En => "move" });

msg!(perm_grid_heading() { Locale::Es => "permisos por usuario", Locale::En => "permissions by user" });
/// `count` users with a permission of their own on the repo can't be read.
pub fn unreadable_grants_warning(locale: Locale, count: usize) -> String {
    match (locale, count) {
        (Locale::Es, 1) => "falta un permiso en esta lista: 1 usuario con permiso propio en este repo no se puede leer; el log del servidor dice cuál".to_string(),
        (Locale::En, 1) => "a permission is missing from this list: 1 user with one of their own on this repo can't be read; the server log says which".to_string(),
        (Locale::Es, _) => format!("faltan permisos en esta lista: {count} usuarios con permiso propio en este repo no se pueden leer; el log del servidor dice cuáles"),
        (Locale::En, _) => format!("some permissions are missing from this list: {count} users with one of their own on this repo can't be read; the server log says which"),
    }
}
// Prose is split around two `<code>` elements (`*`, `visibility`) and the
// `/_users` link text.
msg!(perm_grid_prose_1() {
    Locale::Es => "Sin marcar (\"none\"): recae en el permiso por defecto (",
    Locale::En => "Unchecked (\"none\"): falls back to that user's ",
});
msg!(perm_grid_prose_2() {
    Locale::Es => ") de ese usuario si tiene uno (editable en ",
    Locale::En => " default if they have one (editable in ",
});
msg!(perm_grid_prose_3() {
    Locale::Es => "), si no, sin acceso. Valen para ssh://, git por HTTP, la web y la API.",
    Locale::En => "), otherwise no access. They apply to ssh://, git over HTTP, the web UI and the API.",
});
msg!(no_explicit_permissions_hint() {
    Locale::Es => "(sin permisos explícitos en este repo todavía)",
    Locale::En => "(no explicit permissions on this repo yet)",
});
msg!(table_header_user() { Locale::Es => "usuario", Locale::En => "user" });
msg!(table_header_access() { Locale::Es => "acceso", Locale::En => "access" });
msg!(radio_none_label() { Locale::Es => "ninguno", Locale::En => "none" });
msg!(radio_guest_label() { Locale::Es => "invitado", Locale::En => "guest" });
msg!(radio_reporter_label() { Locale::Es => "lector", Locale::En => "reporter" });
msg!(radio_developer_label() { Locale::Es => "desarrollador", Locale::En => "developer" });
msg!(radio_maintainer_label() { Locale::Es => "mantenedor", Locale::En => "maintainer" });
msg!(radio_owner_label() { Locale::Es => "propietario", Locale::En => "owner" });
msg!(add_access_heading() { Locale::Es => "agregar acceso", Locale::En => "add access" });
msg!(username_placeholder() { Locale::Es => "usuario", Locale::En => "username" });
msg!(add_button() { Locale::Es => "agregar", Locale::En => "add" });
msg!(permissions_heading() { Locale::Es => "permisos por usuario", Locale::En => "per-user permissions" });

msg!(mirrors_heading() { Locale::Es => "espejos externos", Locale::En => "external mirrors" });
msg!(mirrors_prose() {
    Locale::Es => "Sincroniza refs (ramas/tags) con un repo en GitHub, GitLab, Gitea o Forgejo (Codeberg) vía git plano — sin API de proveedor, solo push/pull por https con un token embebido en la URL. Barrido periódico, más \"sincronizar ahora\" por mirror.",
    Locale::En => "Syncs refs (branches/tags) with a repo on GitHub, GitLab, Gitea, or Forgejo (Codeberg) over plain git — no provider API, just push/pull over https with a token embedded in the URL. Periodic sweep, plus a per-mirror \"sync now\".",
});
msg!(mirrors_on_replica() {
    Locale::Es => "Este bucket es la réplica de un backup (.conf/replica.json): sus espejos, tanto externos como de publicación, no se sincronizan solos. «Sincronizar ahora» y «publicar ahora» sí funcionan, y llegan al remoto real, que el origen de la réplica puede seguir sincronizando.",
    Locale::En => "This bucket is a backup's replica (.conf/replica.json): its mirrors, external and publish ones, don't sync on their own. \"Sync now\" and \"publish now\" still work, and reach the real remote, which the replica's source may still be syncing.",
});
msg!(no_mirrors_hint() { Locale::Es => "(sin espejos configurados todavía)", Locale::En => "(no mirrors configured yet)" });
msg!(mirror_table_header_label() { Locale::Es => "etiqueta", Locale::En => "label" });
msg!(mirror_table_header_provider() { Locale::Es => "proveedor", Locale::En => "provider" });
msg!(mirror_table_header_direction() { Locale::Es => "dirección", Locale::En => "direction" });
msg!(mirror_table_header_status() { Locale::Es => "estado por ref", Locale::En => "status by ref" });
msg!(mirror_table_header_actions() { Locale::Es => "acciones", Locale::En => "actions" });
msg!(mirror_field_label_url() { Locale::Es => "url remota", Locale::En => "remote url" });
msg!(mirror_url_placeholder() { Locale::Es => "https://github.com/duenio/repo.git", Locale::En => "https://github.com/owner/repo.git" });
msg!(mirror_field_label_token() { Locale::Es => "token", Locale::En => "token" });
msg!(mirror_token_placeholder_new() { Locale::Es => "token de acceso personal", Locale::En => "personal access token" });
msg!(mirror_token_placeholder_unchanged() {
    Locale::Es => "sin cambios (dejar en blanco)",
    Locale::En => "unchanged (leave blank)",
});
msg!(mirror_field_label_provider() { Locale::Es => "proveedor", Locale::En => "provider" });
msg!(mirror_field_label_direction() { Locale::Es => "dirección", Locale::En => "direction" });
msg!(mirror_field_label_label() { Locale::Es => "etiqueta", Locale::En => "label" });
msg!(mirror_label_placeholder() { Locale::Es => "backup en github", Locale::En => "github backup" });
msg!(mirror_field_label_enabled() { Locale::Es => "habilitado", Locale::En => "enabled" });
msg!(direction_push_only_option() { Locale::Es => "solo push", Locale::En => "push only" });
msg!(direction_pull_only_option() { Locale::Es => "solo pull", Locale::En => "pull only" });
msg!(direction_bidirectional_option() { Locale::Es => "bidireccional", Locale::En => "bidirectional" });
msg!(direction_push_only_label() { Locale::Es => "push", Locale::En => "push" });
msg!(direction_pull_only_label() { Locale::Es => "pull", Locale::En => "pull" });
msg!(direction_bidirectional_label() { Locale::Es => "push+pull", Locale::En => "push+pull" });
msg!(ref_status_in_sync() { Locale::Es => "al día", Locale::En => "in sync" });
msg!(ref_status_diverged() { Locale::Es => "divergido", Locale::En => "diverged" });
msg!(ref_status_error() { Locale::Es => "error", Locale::En => "error" });
msg!(mirror_last_error() { Locale::Es => "sync fallido", Locale::En => "sync failed" });
msg!(mirror_held_back() { Locale::Es => "retenido", Locale::En => "held back" });
msg!(notice_diverged(refs: &str) {
    Locale::Es => "divergen y no se sincronizan (ningún lado es ancestro del otro, o un tag apunta a otro sitio): {refs}",
    Locale::En => "diverged and not synced (neither side is an ancestor of the other, or a tag points elsewhere): {refs}",
});
msg!(notice_resolutions_capped(max: usize, refs: &str) {
    Locale::Es => "la resolución automática de conflictos ya ha forzado {max} refs en 24 horas; siguen divergiendo: {refs}",
    Locale::En => "automatic conflict resolution already forced {max} refs in 24 hours; still diverged: {refs}",
});
msg!(notice_deletions_capped(cap: u32, refs: &str) {
    Locale::Es => "los borrados superan el tope de {cap} por ejecución, no se ha borrado nada; sube el máximo de borrados o bórralos a mano: {refs}",
    Locale::En => "the deletions are over the cap of {cap} per run, nothing was deleted; raise the maximum or delete them by hand: {refs}",
});
msg!(notice_deletions_remote_empty(refs: &str) {
    Locale::Es => "el remoto no lista ningún ref (URL errónea, repo vacío o token sin acceso), no se ha borrado nada: {refs}",
    Locale::En => "the remote lists no refs (wrong URL, empty repository or a token that sees nothing), nothing was deleted: {refs}",
});
msg!(notice_refs_unrecorded(refs: &str) {
    Locale::Es => "el registro de este espejo está lleno y no recuerda haber sincronizado estos refs: si borras uno en un lado, puede volver desde el otro; déjalos fuera con los patrones de ramas o tags, o borra en los dos lados los refs que sobren: {refs}",
    Locale::En => "this mirror's record is full and doesn't remember syncing these refs: one you delete on one side may come back from the other; leave them out with the branch or tag patterns, or delete refs you no longer need on both sides: {refs}",
});
msg!(notice_release_first_run(list: &str) {
    Locale::Es => "la primera sincronización con borrados no borra releases; la siguiente puede hacerlo: {list}",
    Locale::En => "the first sync with deletions deletes no releases; the next one may: {list}",
});
msg!(notice_release_vanished(vanished: usize, linked: usize, list: &str) {
    Locale::Es => "faltan a la vez {vanished} de los {linked} releases enlazados, no se ha borrado nada; revisa el token: {list}",
    Locale::En => "{vanished} of the {linked} linked releases are missing at once, nothing was deleted; check the token: {list}",
});
pub fn notice_release_capped(locale: Locale, left: u32, list: &str) -> String {
    match (locale, left) {
        (Locale::Es, 1) => {
            format!("los releases superan el único borrado que quedaba del tope, no se ha borrado nada: {list}")
        }
        (Locale::En, 1) => {
            format!("the releases are more than the 1 deletion left of the cap, nothing was deleted: {list}")
        }
        (Locale::Es, _) => {
            format!("los releases superan los {left} borrados que quedaban del tope, no se ha borrado nada: {list}")
        }
        (Locale::En, _) => {
            format!("the releases are more than the {left} deletions left of the cap, nothing was deleted: {list}")
        }
    }
}
msg!(notice_release_queue_full(count: usize) {
    Locale::Es => "la cola de borrados de releases está llena, {count} sin encolar; aprueba o descarta los que esperan",
    Locale::En => "the release deletion queue is full, {count} not queued; approve or discard queued ones",
});
msg!(notice_release_conflicts(list: &str) {
    Locale::Es => "releases cambiados en los dos lados desde la última sincronización: {list}",
    Locale::En => "releases changed on both sides since the last sync: {list}",
});
msg!(notice_asset_conflicts(list: &str) {
    Locale::Es => "assets cambiados en los dos lados desde la última sincronización: {list}",
    Locale::En => "assets changed on both sides since the last sync: {list}",
});
msg!(notice_rate_limited(until: &str) {
    Locale::Es => "el límite de peticiones de la forja aplaza la sincronización hasta {until}",
    Locale::En => "the forge's rate limit postpones the sync until {until}",
});
msg!(notice_archived() {
    Locale::Es => "el repo está archivado: el mirror no se sincroniza hasta desarchivarlo",
    Locale::En => "the repo is archived: the mirror isn't synced until it is unarchived",
});
msg!(notice_deleted() {
    Locale::Es => "el repo está borrado: el mirror no se sincroniza hasta restaurarlo",
    Locale::En => "the repo is deleted: the mirror isn't synced until it is restored",
});
msg!(notice_mirror_changed() {
    Locale::Es => "el mirror se cambió o se desactivó durante la sincronización: lo que faltaba espera a la siguiente",
    Locale::En => "the mirror was changed or disabled during the sync: what was left waits for the next one",
});
msg!(refused_mirror_changed() {
    Locale::Es => "el mirror se ha cambiado, desactivado o borrado entretanto: no se ha escrito nada, revísalo antes de repetirlo",
    Locale::En => "the mirror was changed, disabled or deleted meanwhile: nothing was written, check it before trying again",
});
msg!(notice_and_more(list: &str, more: usize) {
    Locale::Es => "{list} y {more} más",
    Locale::En => "{list} and {more} more",
});
msg!(add_mirror_heading() { Locale::Es => "agregar espejo", Locale::En => "add mirror" });
msg!(sync_now_button() { Locale::Es => "sincronizar ahora", Locale::En => "sync now" });
msg!(delete_mirror_button() { Locale::Es => "eliminar", Locale::En => "delete" });
msg!(delete_mirror_confirm(label: &str) {
    Locale::Es => "¿eliminar el espejo '{label}'? no se puede deshacer.",
    Locale::En => "delete mirror '{label}'? this cannot be undone.",
});
msg!(delete_mirror_purge_heading(label: &str) {
    Locale::Es => "Eliminar el espejo '{label}' y sus registros",
    Locale::En => "Delete mirror '{label}' and its records",
});
pub fn delete_mirror_purge_warning(locale: Locale, deletions: usize, forces: usize, pending: usize) -> String {
    let deleted = match (locale, deletions) {
        (Locale::Es, 1) => "1 borrado aplicado".to_string(),
        (Locale::En, 1) => "1 applied deletion".to_string(),
        (Locale::Es, _) => format!("{deletions} borrados aplicados"),
        (Locale::En, _) => format!("{deletions} applied deletions"),
    };
    let forced = match (locale, forces) {
        (Locale::Es, 1) => "1 sobrescritura forzada".to_string(),
        (Locale::En, 1) => "1 forced overwrite".to_string(),
        (Locale::Es, _) => format!("{forces} sobrescrituras forzadas"),
        (Locale::En, _) => format!("{forces} forced overwrites"),
    };
    let queued = match (locale, pending) {
        (Locale::Es, 1) => "1 borrado en cola".to_string(),
        (Locale::En, 1) => "1 queued deletion".to_string(),
        (Locale::Es, _) => format!("{pending} borrados en cola"),
        (Locale::En, _) => format!("{pending} queued deletions"),
    };
    match locale {
        Locale::Es => format!(
            "Este espejo aún tiene {deleted} y {forced} que se pueden restaurar, y {queued}. Al eliminarlo se purgan todos sus registros y sus merge requests vinculados: ya no se podrá restaurar ninguno de esos refs, y gitquarry repack --apply dejará de conservar sus objetos."
        ),
        Locale::En => format!(
            "This mirror still has {deleted} and {forced} that can be restored, and {queued}. Deleting it purges all its records and linked merge requests: none of those refs can be restored any more, and gitquarry repack --apply stops keeping their objects."
        ),
    }
}
msg!(delete_mirror_purge_button() {
    Locale::Es => "eliminar y purgar los registros",
    Locale::En => "delete and purge the records",
});
msg!(delete_mirror_needs_confirmation() {
    Locale::Es => "este espejo tiene registros que aún se pueden restaurar: confirma abajo para eliminarlo.",
    Locale::En => "this mirror has records that can still be restored: confirm below to delete it.",
});
msg!(unfinished_mirror_deletion(id: &str) {
    Locale::Es => "en el bucket quedan copias del espejo eliminado {id}, con su token: elimínalas y, si no se dejan, revoca el token en el forge.",
    Locale::En => "copies of the deleted mirror {id}, token included, are still in the bucket: delete them, and if they stay, revoke the token on the forge.",
});
pub fn mirror_removed(locale: Locale, purged: usize) -> String {
    match (locale, purged) {
        (Locale::Es, 1) => "espejo eliminado; 1 registro purgado.".to_string(),
        (Locale::En, 1) => "mirror removed; 1 record purged.".to_string(),
        (Locale::Es, _) => format!("espejo eliminado; {purged} registros purgados."),
        (Locale::En, _) => format!("mirror removed; {purged} records purged."),
    }
}
msg!(add_mirror_button() { Locale::Es => "agregar espejo", Locale::En => "add mirror" });
msg!(save_mirror_button() { Locale::Es => "guardar espejo", Locale::En => "save mirror" });
msg!(mirror_added_token_saved() {
    Locale::Es => "espejo agregado; token guardado.",
    Locale::En => "mirror added; token saved.",
});
msg!(mirror_updated() { Locale::Es => "espejo actualizado.", Locale::En => "mirror updated." });
msg!(mirror_sync_triggered() { Locale::Es => "sincronización lanzada.", Locale::En => "sync triggered." });
msg!(mirror_updated_token_saved() {
    Locale::Es => "espejo actualizado; token guardado.",
    Locale::En => "mirror updated; token saved.",
});
msg!(mirror_field_label_sync_merge_requests() {
    Locale::Es => "sincronizar merge requests",
    Locale::En => "sync merge requests",
});
msg!(mirror_field_label_sync_releases() {
    Locale::Es => "sincronizar releases",
    Locale::En => "sync releases",
});
msg!(mirror_field_label_branch_patterns() {
    Locale::Es => "patrones de rama",
    Locale::En => "branch patterns",
});
msg!(mirror_branch_patterns_placeholder() {
    Locale::Es => "release/*, main (vacío = todas las ramas)",
    Locale::En => "release/*, main (empty = every branch)",
});
msg!(mirror_field_label_tag_patterns() {
    Locale::Es => "patrones de tag",
    Locale::En => "tag patterns",
});
msg!(mirror_tag_patterns_placeholder() {
    Locale::Es => "v*, release/** (vacío = todos los tags)",
    Locale::En => "v*, release/** (empty = every tag)",
});
msg!(mirror_field_label_move_tags() {
    Locale::Es => "mover tags que se movieron en un lado (nunca los protegidos)",
    Locale::En => "move tags that moved on one side (never protected ones)",
});
msg!(mirror_field_label_deletions() { Locale::Es => "borrados", Locale::En => "deletions" });
msg!(deletions_off_option() { Locale::Es => "desactivados", Locale::En => "off" });
msg!(deletions_confirm_option() { Locale::Es => "con confirmación", Locale::En => "confirm each" });
msg!(deletions_auto_option() { Locale::Es => "automáticos", Locale::En => "automatic" });
msg!(mirror_deletions_hint() {
    Locale::Es => "Desactivados por defecto: un ref borrado en un lado se deja en el otro. «Con confirmación» pone cada borrado en una cola para aprobarlo; «automáticos» lo aplica en la siguiente sincronización. Los borrados se muestran antes de aplicarse, tienen un tope por ejecución y nunca tocan refs protegidos ni la rama por defecto.",
    Locale::En => "Off by default: a ref deleted on one side is left on the other. \"Confirm each\" queues every deletion for approval; \"automatic\" applies it on the next sync. Deletions are previewed before they apply, capped per run and never touch protected refs or the default branch.",
});
msg!(mirror_field_label_max_deletions() {
    Locale::Es => "borrados máximos por ejecución",
    Locale::En => "max deletions per run",
});
msg!(mirror_max_deletions_placeholder() {
    Locale::Es => "vacío = 5 o el 10 % de los refs sincronizados, el menor",
    Locale::En => "empty = 5 or 10% of synced refs, whichever is smaller",
});
msg!(mirror_invalid_max_deletions() {
    Locale::Es => "los borrados máximos por ejecución deben ser un número entre 1 y 1000.",
    Locale::En => "max deletions per run must be a number between 1 and 1000.",
});
msg!(mirror_on_diverge_heading() {
    Locale::Es => "si los dos lados divergen",
    Locale::En => "when both sides diverge",
});
msg!(on_diverge_class_branches() { Locale::Es => "ramas", Locale::En => "branches" });
msg!(on_diverge_class_tags() { Locale::Es => "tags", Locale::En => "tags" });
msg!(on_diverge_class_releases() { Locale::Es => "releases", Locale::En => "releases" });
msg!(on_diverge_class_assets() { Locale::Es => "adjuntos de releases", Locale::En => "release assets" });
msg!(on_diverge_manual_option() { Locale::Es => "manual", Locale::En => "manual" });
msg!(on_diverge_local_wins_option() { Locale::Es => "gana el local", Locale::En => "local wins" });
msg!(on_diverge_remote_wins_option() { Locale::Es => "gana el remoto", Locale::En => "remote wins" });
msg!(on_diverge_newest_wins_option() { Locale::Es => "gana el más reciente", Locale::En => "newest wins" });
msg!(mirror_on_diverge_hint() {
    Locale::Es => "Manual por defecto: no se toca ningún lado, se marca como divergido y lo resuelves tú con el diff. Los demás niveles sobrescriben automáticamente el lado que pierde en el barrido periódico y en «sincronizar ahora», por la misma vía que el forzado a mano: dejan un registro recuperable, comparten su tope de 10 sobrescrituras por espejo cada 24 horas y nunca tocan refs protegidos ni la rama por defecto. «Gana el local» necesita push, «gana el remoto» necesita pull y «gana el más reciente», las dos direcciones; este último compara la fecha del committer (o del tagger en un tag anotado) y deja el ref divergido si empatan o si una fecha está en el futuro.",
    Locale::En => "Manual by default: neither side is touched, the object is marked diverged and you resolve it with the diff. The other levels overwrite the losing side automatically in the periodic sweep and on \"sync now\", the same way a manual force does: they keep a recoverable record, share its cap of 10 overwrites per mirror every 24 hours and never touch protected refs or the default branch. \"Local wins\" needs push, \"remote wins\" needs pull and \"newest wins\" both directions; the latter compares the committer date (the tagger date for an annotated tag) and leaves the ref diverged on a tie or when a date is in the future.",
});
msg!(on_diverge_releases_hint() {
    Locale::Es => "En releases, el nivel decide qué título, notas y marcas se quedan cuando los dos lados editaron la misma release. La versión sobrescrita se guarda en el registro del espejo para esa release (las 3 últimas) y queda en la auditoría; no cuenta para el tope de los refs ni tiene botón de restaurar: se recupera editando la release a mano. Antes de sobrescribir la del foro se vuelve a leer y, si cambió desde el listado, no se toca. «Gana el más reciente» compara cuándo se creó o publicó cada release, solo decide si se llevan más de 10 minutos y nunca en una release que copió un espejo; si no, deja el conflicto.",
    Locale::En => "For releases, the level decides whose title, notes and flags stay when both sides edited the same release. The overwritten version is saved in the mirror's record of that release (the last 3) and audited; it doesn't count towards the refs' cap and has no restore button: you get it back by editing the release by hand. The forge's release is read again before it is overwritten and left alone if it changed since the listing. \"Newest wins\" compares when each release was created or published, decides only when they are more than 10 minutes apart and never for a release a mirror copied, and otherwise leaves the conflict.",
});
msg!(on_diverge_no_effect_yet() {
    Locale::Es => "(se guarda, pero aún no tiene efecto: un conflicto en un adjunto sigue siendo manual)",
    Locale::En => "(stored, but no effect yet: an asset conflict stays manual)",
});
msg!(on_diverge_auto_warning() {
    Locale::Es => "Atención: con un nivel automático en ramas, tags o releases, la siguiente sincronización puede sobrescribir un lado sin pedir confirmación. Cada sobrescritura de un ref se puede restaurar desde la lista de sobrescrituras forzadas mientras dure la retención; la versión que pierde una release se guarda en el registro del espejo para esa release.",
    Locale::En => "Warning: with an automatic level for branches, tags or releases, the next sync may overwrite one side without asking. Each ref overwrite can be restored from the list of forced overwrites for as long as the retention lasts; the version a release loses is saved in the mirror's record of that release.",
});
msg!(mirror_field_label_sync_priority() {
    Locale::Es => "prioridad (0-100)",
    Locale::En => "priority (0-100)",
});
msg!(mirror_sync_priority_hint() {
    Locale::Es => "Solo ordena los espejos de este repo en cada barrido (primero el más alto) y desempata cuando dos espejos discrepan; nunca sobrescribe nada por sí sola. Vacío = 50.",
    Locale::En => "Only orders this repo's mirrors within a sweep (highest first) and breaks ties when two mirrors disagree; it never overwrites anything by itself. Empty = 50.",
});
msg!(mirror_invalid_sync_priority() {
    Locale::Es => "la prioridad debe ser un número entre 0 y 100.",
    Locale::En => "priority must be a number between 0 and 100.",
});
msg!(linked_mrs_heading() { Locale::Es => "merge requests vinculados", Locale::En => "linked merge requests" });
msg!(no_linked_mrs_hint() { Locale::Es => "(sin merge requests vinculados todavía)", Locale::En => "(no linked merge requests yet)" });
msg!(mr_link_table_header_local() { Locale::Es => "local", Locale::En => "local" });
msg!(mr_link_table_header_external() { Locale::Es => "externa", Locale::En => "external" });
msg!(mr_link_table_header_cursor() { Locale::Es => "último sync", Locale::En => "last synced" });
msg!(permission_saved() { Locale::Es => "permiso guardado.", Locale::En => "permission saved." });
msg!(labels_saved() {
    Locale::Es => "etiquetas actualizadas.",
    Locale::En => "labels updated.",
});
msg!(topics_saved() {
    Locale::Es => "temas actualizados.",
    Locale::En => "topics updated.",
});
msg!(default_branch_saved() {
    Locale::Es => "rama por defecto actualizada.",
    Locale::En => "default branch updated.",
});
msg!(protected_branches_saved() {
    Locale::Es => "ramas protegidas actualizadas.",
    Locale::En => "protected branches updated.",
});
msg!(protected_tags_saved() {
    Locale::Es => "tags protegidos actualizados.",
    Locale::En => "protected tags updated.",
});
msg!(required_reviewers_saved() {
    Locale::Es => "revisores obligatorios actualizados.",
    Locale::En => "required reviewers updated.",
});
msg!(lfs_limit_saved() {
    Locale::Es => "límite de tamaño de LFS actualizado.",
    Locale::En => "LFS size limit updated.",
});
msg!(signed_commits_saved() {
    Locale::Es => "exigencia de commits firmados actualizada.",
    Locale::En => "signed-commit requirement updated.",
});

msg!(mirror_field_label_retention_days() {
    Locale::Es => "días que se guarda un borrado aplicado (para restaurarlo)",
    Locale::En => "days an applied deletion stays restorable",
});
msg!(mirror_retention_days_placeholder() { Locale::Es => "vacío = 30", Locale::En => "empty = 30" });
msg!(mirror_invalid_retention_days() {
    Locale::Es => "los días de retención deben ser un número entre 1 y 365.",
    Locale::En => "retention days must be a number between 1 and 365.",
});
msg!(mirror_field_label_release_trash_retention() {
    Locale::Es => "días en la papelera de una release o asset que borró este mirror, antes de purgarse para siempre (0 = nunca)",
    Locale::En => "days a release or asset this mirror deleted stays in the trash before it is purged for good (0 = never)",
});
msg!(mirror_invalid_release_trash_retention() {
    Locale::Es => "los días en la papelera deben ser un número entre 0 (nunca se purga) y 365.",
    Locale::En => "days in the trash must be a number between 0 (never purged) and 365.",
});
msg!(deletions_auto_warning() {
    Locale::Es => "Atención: con borrados automáticos la siguiente sincronización puede borrar refs locales (ramas y tags) sin pedir confirmación. Cada borrado se puede restaurar mientras dure la retención.",
    Locale::En => "Warning: with automatic deletions the next sync may delete local refs (branches and tags) without asking. Each deletion can be restored for as long as the retention lasts.",
});
msg!(mirror_branches_heading() { Locale::Es => "ramas", Locale::En => "branches" });
msg!(mirror_tags_heading() { Locale::Es => "tags", Locale::En => "tags" });
msg!(ref_reason_tag_moved() {
    Locale::Es => "el tag apunta a otro sitio en un lado y no se movió",
    Locale::En => "the tag points elsewhere on one side and was not moved",
});
msg!(ref_reason_protected() {
    Locale::Es => "protegido: un mirror nunca lo mueve ni lo borra",
    Locale::En => "protected: a mirror never moves or deletes it",
});
msg!(ref_reason_not_a_commit() {
    Locale::Es => "el tag apunta a un árbol o un blob, no se puede ordenar",
    Locale::En => "the tag names a tree or a blob, which can't be ordered",
});
msg!(ref_reason_deleted_one_side() {
    Locale::Es => "borrado en un lado y dejado en el otro",
    Locale::En => "deleted on one side and left on the other",
});
msg!(ref_reason_delete_conflict() {
    Locale::Es => "borrado en un lado y cambiado en el otro",
    Locale::En => "deleted on one side and changed on the other",
});
msg!(ref_reason_deletion_pending() {
    Locale::Es => "borrado a la espera de aprobación",
    Locale::En => "deletion waiting for approval",
});
msg!(ref_reason_deletion_capped() {
    Locale::Es => "más borrados que el tope por ejecución: no se aplicó ninguno",
    Locale::En => "more deletions than the per-run cap: none was applied",
});
msg!(ref_reason_remote_empty() {
    Locale::Es => "el remoto no listó ningún ref: no se borró nada",
    Locale::En => "the remote listed no refs: nothing was deleted",
});
msg!(ref_reason_unknown() { Locale::Es => "motivo desconocido", Locale::En => "unknown reason" });
msg!(deletions_pending_heading() { Locale::Es => "borrados pendientes", Locale::En => "pending deletions" });
msg!(deletions_pending_none() { Locale::Es => "ningún borrado en cola.", Locale::En => "no deletion queued." });
msg!(deletions_header_ref() { Locale::Es => "ref", Locale::En => "ref" });
msg!(deletions_header_side() { Locale::Es => "se borra en", Locale::En => "deleted on" });
msg!(deletions_header_sha() { Locale::Es => "commit", Locale::En => "commit" });
msg!(deletions_header_status() { Locale::Es => "estado", Locale::En => "status" });
msg!(deletions_release_label(tag: &str) { Locale::Es => "release {tag}", Locale::En => "release {tag}" });
msg!(deletions_asset_label(tag: &str, asset: &str) {
    Locale::Es => "release {tag}, adjunto {asset}",
    Locale::En => "release {tag}, asset {asset}",
});
msg!(deletions_side_local() { Locale::Es => "este repo", Locale::En => "this repo" });
msg!(deletions_side_remote() { Locale::Es => "el remoto", Locale::En => "the remote" });
msg!(deletions_status_pending() { Locale::Es => "pendiente", Locale::En => "pending" });
msg!(deletions_status_approved() { Locale::Es => "aprobado", Locale::En => "approved" });
msg!(deletions_status_cancelled() { Locale::Es => "descartado", Locale::En => "discarded" });
msg!(deletions_approve_button() { Locale::Es => "aprobar borrados", Locale::En => "approve deletions" });
msg!(deletions_discard_button() { Locale::Es => "descartar", Locale::En => "discard" });
msg!(deletions_preview_button() { Locale::Es => "vista previa de la próxima ejecución", Locale::En => "preview the next run" });
msg!(deletions_applied_heading() { Locale::Es => "borrados aplicados", Locale::En => "applied deletions" });
msg!(deletions_applied_none() { Locale::Es => "ningún borrado aplicado todavía.", Locale::En => "no deletion applied yet." });
msg!(deletions_header_deleted_at() { Locale::Es => "borrado", Locale::En => "deleted" });
msg!(deletions_header_by() { Locale::Es => "por", Locale::En => "by" });
msg!(deletions_restore_button() { Locale::Es => "restaurar", Locale::En => "restore" });
msg!(deletions_restore_as_label() { Locale::Es => "con otro nombre (opcional)", Locale::En => "under another name (optional)" });
msg!(deletions_restored_label(by: &str) { Locale::Es => "restaurado por {by}", Locale::En => "restored by {by}" });
msg!(deletions_expired_label() { Locale::Es => "retención vencida", Locale::En => "retention over" });
msg!(deletions_former_remote_label() { Locale::Es => "en un remoto anterior", Locale::En => "on a former remote" });
pub fn deletions_approved_flash(locale: Locale, count: usize) -> String {
    match (locale, count) {
        (Locale::Es, 1) => "1 borrado aprobado: se aplica en la siguiente sincronización.".to_string(),
        (Locale::En, 1) => "1 deletion approved: applied on the next sync.".to_string(),
        (Locale::Es, _) => format!("{count} borrados aprobados: se aplican en la siguiente sincronización."),
        (Locale::En, _) => format!("{count} deletions approved: applied on the next sync."),
    }
}
pub fn deletions_discarded_flash(locale: Locale, count: usize) -> String {
    match (locale, count) {
        (Locale::Es, 1) => "1 borrado descartado.".to_string(),
        (Locale::En, 1) => "1 deletion discarded.".to_string(),
        (Locale::Es, _) => format!("{count} borrados descartados."),
        (Locale::En, _) => format!("{count} deletions discarded."),
    }
}
msg!(deletions_nothing_selected() {
    Locale::Es => "no hay borrados pendientes que decidir.",
    Locale::En => "no pending deletion to decide on.",
});
msg!(deletions_invalid_entry() {
    Locale::Es => "la lista de borrados enviada no es válida; recarga la página.",
    Locale::En => "the submitted deletion list is not valid; reload the page.",
});
msg!(deletions_invalid_restore() {
    Locale::Es => "el borrado a restaurar no es válido; recarga la página.",
    Locale::En => "the deletion to restore is not valid; reload the page.",
});
msg!(deletions_invalid_new_name() {
    Locale::Es => "el nombre con el que restaurar no es válido para una rama o un tag.",
    Locale::En => "the name to restore under is not valid for a branch or tag.",
});
msg!(deletions_refused_not_found() {
    Locale::Es => "ese borrado ya no está en la cola.",
    Locale::En => "that deletion is no longer queued.",
});
msg!(deletions_refused_sha_changed() {
    Locale::Es => "el ref cambió desde que se planeó el borrado; revísalo otra vez.",
    Locale::En => "the ref changed since the deletion was planned; review it again.",
});
msg!(deletions_refused_release_changed() {
    Locale::Es => "la release cambió desde que se planeó el borrado; revísala otra vez.",
    Locale::En => "the release changed since the deletion was planned; review it again.",
});
msg!(deletions_refused_cancelled() {
    Locale::Es => "ese borrado fue descartado.",
    Locale::En => "that deletion was discarded.",
});
msg!(deletions_restored_flash(ref_name: &str) { Locale::Es => "ref {ref_name} restaurado.", Locale::En => "ref {ref_name} restored." });
msg!(deletions_restored_already_flash(ref_name: &str) {
    Locale::Es => "{ref_name} ya existe en ese commit: solo se marcó el registro como restaurado.",
    Locale::En => "{ref_name} already exists at that commit: the record was only marked restored.",
});
msg!(restore_refused_no_record() {
    Locale::Es => "ningún borrado de ese ref se puede restaurar (no hay, ya se restauró, venció o fue en un remoto anterior).",
    Locale::En => "no deletion of that ref can be restored (none, restored already, expired or on a former remote).",
});
msg!(restore_refused_ref_exists(sha: &str) {
    Locale::Es => "ya existe un ref con ese nombre en {sha}; una restauración nunca lo sobrescribe: restáuralo con otro nombre.",
    Locale::En => "a ref of that name exists at {sha}; a restore never overwrites it: restore it under another name.",
});
msg!(restore_refused_other_kind() {
    Locale::Es => "una rama solo se restaura como rama y un tag, como tag.",
    Locale::En => "a branch is only restored as a branch, and a tag as a tag.",
});
msg!(restore_refused_nested(other: &str) {
    Locale::Es => "el ref no cabe junto a {other}: git no admite un ref dentro del nombre de otro.",
    Locale::En => "the ref doesn't fit next to {other}: git can't keep one ref inside the name of another.",
});
msg!(restore_refused_objects_missing() {
    Locale::Es => "los objetos del ref borrado ya no están en este repo.",
    Locale::En => "the deleted ref's objects are no longer in this repo.",
});
msg!(restore_refused_policy(reason: &str) {
    Locale::Es => "la política de este repo lo rechaza: {reason}",
    Locale::En => "refused by this repo's policy: {reason}",
});
msg!(deletions_preview_nothing() { Locale::Es => "la próxima ejecución no borraría nada.", Locale::En => "the next run would delete nothing." });
msg!(deletions_preview_archived() {
    Locale::Es => "el repo está archivado: no se borra nada en ningún lado hasta desarchivarlo.",
    Locale::En => "the repo is archived: nothing is deleted on either side until it is unarchived.",
});
msg!(deletions_preview_first_run(refs: &str) {
    Locale::Es => "la primera ejecución con borrados no borra ni encola nada; la siguiente puede con: {refs}",
    Locale::En => "the first run with deletions on deletes and queues nothing; the one after may: {refs}",
});
msg!(deletions_preview_queue(refs: &str) {
    Locale::Es => "la próxima ejecución pondría en cola para aprobar: {refs}",
    Locale::En => "the next run would queue for approval: {refs}",
});
msg!(deletions_preview_apply(refs: &str) {
    Locale::Es => "la próxima ejecución borraría: {refs}",
    Locale::En => "the next run would delete: {refs}",
});
msg!(deletions_preview_capped(cap: u32, refs: &str) {
    Locale::Es => "son más que el tope de {cap} por ejecución, no se borraría ninguno: {refs}",
    Locale::En => "more than the cap of {cap} per run, none would be deleted: {refs}",
});
msg!(deletions_preview_on_side(what: &str, side: &str) {
    Locale::Es => "{what} (en {side})",
    Locale::En => "{what} (on {side})",
});
msg!(deletions_preview_releases_queue(list: &str) {
    Locale::Es => "de los releases, pondría en cola para aprobar: {list}",
    Locale::En => "of the releases, it would queue for approval: {list}",
});
msg!(deletions_preview_releases_apply(list: &str) {
    Locale::Es => "de los releases, borraría: {list}",
    Locale::En => "of the releases, it would delete: {list}",
});
msg!(deletions_preview_releases_first_run(list: &str) {
    Locale::Es => "la primera ejecución con borrados no borra releases; quedarían para la siguiente: {list}",
    Locale::En => "the first run with deletions on deletes no releases; the one after may: {list}",
});
msg!(deletions_preview_releases_vanished(vanished: usize, linked: usize, list: &str) {
    Locale::Es => "faltan a la vez {vanished} de los {linked} releases enlazados, no se borraría ninguno: {list}",
    Locale::En => "{vanished} of the {linked} linked releases are missing at once, none would be deleted: {list}",
});
pub fn deletions_preview_releases_capped(locale: Locale, left: u32, list: &str) -> String {
    match (locale, left) {
        (Locale::Es, 1) => format!(
            "los releases superan el único borrado que queda del tope por ejecución, no se borraría ninguno: {list}"
        ),
        (Locale::En, 1) => {
            format!("the releases are more than the 1 deletion left of the cap per run, none would be deleted: {list}")
        }
        (Locale::Es, _) => format!(
            "los releases superan los {left} borrados que quedan del tope por ejecución, no se borraría ninguno: {list}"
        ),
        (Locale::En, _) => format!(
            "the releases are more than the {left} deletions left of the cap per run, none would be deleted: {list}"
        ),
    }
}
msg!(deletions_preview_remote_empty(refs: &str) {
    Locale::Es => "el remoto no listó ningún ref, no se borraría nada: {refs}",
    Locale::En => "the remote listed no refs, nothing would be deleted: {refs}",
});
