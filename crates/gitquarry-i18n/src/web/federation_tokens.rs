//! `/_account/tokens`, rendered by `gitquarry-federation`.

use super::super::{Locale, msg};

msg!(tokens_heading() { Locale::Es => "tokens", Locale::En => "tokens" });
msg!(label_header() { Locale::Es => "etiqueta", Locale::En => "label" });
msg!(repos_header() { Locale::Es => "repositorios", Locale::En => "repos" });
msg!(scope_header() { Locale::Es => "alcance", Locale::En => "scope" });
msg!(created_header() { Locale::Es => "creado", Locale::En => "created" });
msg!(expires_header() { Locale::Es => "caduca", Locale::En => "expires" });
msg!(last_used_header() { Locale::Es => "último uso", Locale::En => "last used" });
msg!(never() { Locale::Es => "nunca", Locale::En => "never" });
msg!(scope_read() { Locale::Es => "solo lectura", Locale::En => "read-only" });
msg!(scope_write() { Locale::Es => "lectura+escritura", Locale::En => "read+write" });
msg!(scope_merge() { Locale::Es => "lectura+fusión", Locale::En => "read+merge" });
msg!(scope_write_merge() { Locale::Es => "lectura+escritura+fusión", Locale::En => "read+write+merge" });
msg!(token_ownerless() {
    Locale::Es => "ya no funciona: créalo de nuevo",
    Locale::En => "no longer works: create it again",
});
msg!(no_tokens() { Locale::Es => "aún no hay tokens.", Locale::En => "no tokens yet." });
msg!(revoke_button() { Locale::Es => "revocar", Locale::En => "revoke" });

msg!(create_heading() { Locale::Es => "crear un token", Locale::En => "create a token" });
msg!(repos_field() { Locale::Es => "repositorios (separados por comas)", Locale::En => "repos (comma-separated)" });
msg!(write_box() {
    Locale::Es => "lectura+escritura (push, abrir merge requests, comentar)",
    Locale::En => "read+write (push, open merge requests, comment)",
});
msg!(merge_box() {
    Locale::Es => "fusionar (aceptar merge requests; lectura+escritura por sí sola no lo permite)",
    Locale::En => "merge (land merge requests; read+write alone doesn't)",
});
msg!(expires_field(default: u32) {
    Locale::Es => "caduca en días (por defecto {default})",
    Locale::En => "expires in days (default {default})",
});
msg!(expires_field_up_to(max: u32, default: u32) {
    Locale::Es => "caduca en días (1-{max}, por defecto {default})",
    Locale::En => "expires in days (1-{max}, default {default})",
});
msg!(create_button() { Locale::Es => "crear", Locale::En => "create" });

msg!(credentials_heading() { Locale::Es => "credenciales de pares enlazadas", Locale::En => "linked peer credentials" });
msg!(peer_header() { Locale::Es => "par", Locale::En => "peer" });
msg!(linked_header() { Locale::Es => "enlazada", Locale::En => "linked" });
msg!(no_credentials() {
    Locale::Es => "aún no hay credenciales de pares enlazadas.",
    Locale::En => "no linked peer credentials yet.",
});
msg!(unlink_button() { Locale::Es => "desenlazar", Locale::En => "unlink" });
msg!(link_heading() { Locale::Es => "enlazar una credencial de un par", Locale::En => "link a peer credential" });
msg!(secret_field() { Locale::Es => "secreto", Locale::En => "secret" });
msg!(link_button() { Locale::Es => "enlazar", Locale::En => "link" });
msg!(no_peers() {
    Locale::Es => "esta instancia aún no tiene pares enlazados.",
    Locale::En => "no peers linked on this instance yet.",
});

msg!(new_token_heading() { Locale::Es => "tu token nuevo", Locale::En => "your new token" });
msg!(shown_once() { Locale::Es => "solo se muestra una vez, cópialo ahora:", Locale::En => "shown once, copy it now:" });
msg!(unreadable() {
    Locale::Es => "ahora mismo no se pueden leer tus tokens y credenciales, inténtalo más tarde.",
    Locale::En => "your tokens and credentials can't be read right now, try again later.",
});

msg!(token_created() { Locale::Es => "token creado.", Locale::En => "token created." });
msg!(token_revoked() { Locale::Es => "revocado.", Locale::En => "revoked." });
msg!(no_such_token() { Locale::Es => "ese token no existe.", Locale::En => "no such token." });
msg!(credential_linked() { Locale::Es => "credencial enlazada.", Locale::En => "credential linked." });
msg!(credential_unlinked() { Locale::Es => "credencial desenlazada.", Locale::En => "credential unlinked." });

msg!(needs_a_repo() {
    Locale::Es => "un token necesita al menos un repositorio.",
    Locale::En => "a token needs at least one repo.",
});
msg!(too_many_repos(max: usize) {
    Locale::Es => "un token nombra como mucho {max} repositorios.",
    Locale::En => "a token names at most {max} repos.",
});
msg!(too_many_tokens() {
    Locale::Es => "se han creado demasiados tokens en poco tiempo, inténtalo más tarde.",
    Locale::En => "too many tokens created in a short time, try again later.",
});
msg!(bad_lifetime(max: u32) {
    Locale::Es => "la duración debe ser un número entero de días entre 1 y {max}.",
    Locale::En => "the lifetime must be a whole number of days from 1 to {max}.",
});
msg!(repo_not_found(name: &str) {
    Locale::Es => "el repositorio no existe: {name}",
    Locale::En => "repo doesn't exist: {name}",
});
msg!(core_unavailable() {
    Locale::Es => "no se ha podido comprobar el token con este servidor, inténtalo más tarde.",
    Locale::En => "couldn't check the token with this server, try again later.",
});
msg!(invalid_label(max: usize) {
    Locale::Es => "la etiqueta del token no puede estar vacía, pasar de {max} bytes ni llevar caracteres de control.",
    Locale::En => "a token label can't be empty, longer than {max} bytes or hold control characters.",
});
msg!(invalid_credential() {
    Locale::Es => "secreto vacío o demasiado largo, etiqueta demasiado larga o caracteres de control.",
    Locale::En => "empty or too-long secret, too-long label or control characters.",
});
msg!(no_such_peer(name: &str) {
    Locale::Es => "no hay ningún par enlazado con ese nombre: {name}",
    Locale::En => "no such linked peer: {name}",
});
msg!(id_collision() {
    Locale::Es => "el identificador del token ha colisionado, inténtalo de nuevo.",
    Locale::En => "token id collided, try again.",
});

msg!(revoking_failed() {
    Locale::Es => "no se ha podido revocar el token, inténtalo más tarde",
    Locale::En => "revoking the token failed, try again later",
});
msg!(creating_failed() {
    Locale::Es => "no se ha podido crear el token, inténtalo más tarde",
    Locale::En => "creating the token failed, try again later",
});
msg!(linking_failed() {
    Locale::Es => "no se ha podido enlazar la credencial, inténtalo más tarde",
    Locale::En => "linking the credential failed, try again later",
});
msg!(unlinking_failed() {
    Locale::Es => "no se ha podido desenlazar la credencial, inténtalo más tarde",
    Locale::En => "unlinking the credential failed, try again later",
});

msg!(credential_kept_changing() {
    Locale::Es => "la credencial no dejaba de cambiar al mismo tiempo, vuelve a enlazarla",
    Locale::En => "the credential kept changing at the same time, link it again",
});
msg!(token_still_active() {
    Locale::Es => "no se ha podido borrar el token, sigue activo",
    Locale::En => "couldn't delete the token, it is still active",
});
msg!(token_hash_left() {
    Locale::Es => "token revocado, pero no se ha podido liberar el índice de su hash",
    Locale::En => "token revoked, but releasing its hash index failed",
});
msg!(token_copy_left() {
    Locale::Es => "token revocado, pero en el bucket queda una copia sellada de su hash o del de otro token revocado",
    Locale::En => "token revoked, but a sealed copy of its hash, or of another revoked token's, is still in the bucket",
});
msg!(credential_still_linked() {
    Locale::Es => "no se ha podido borrar la credencial, sigue enlazada",
    Locale::En => "couldn't delete the credential, it is still linked",
});
msg!(credential_copy_left() {
    Locale::Es => "credencial desenlazada, pero en el bucket queda una copia sellada de su secreto o del de otra ya desenlazada",
    Locale::En => "credential unlinked, but a sealed copy of its secret, or of another unlinked one's, is still in the bucket",
});
