use super::super::super::{Locale, msg};

// Intro paragraph, split at every inline `code { ... }` boundary — maud
// needs each plain-text run between the `code` elements as its own node, so
// each run gets its own message instead of one giant format string.
msg!(intro_stored_prefix() {
    Locale::Es => "Guardado uno por usuario en ",
    Locale::En => "Stored one per user in ",
});
msg!(intro_bucket_and_keys() {
    Locale::Es => " dentro del bucket. Cada usuario puede tener varias claves SSH (perder una no hace perder los permisos: solo se elimina esa clave), permisos por repo (",
    Locale::En => " inside the bucket. Each user can have several SSH keys (losing one doesn't lose the permissions: only that key gets removed), per-repo permissions (",
});
msg!(intro_perms_default() {
    Locale::Es => " como valor por defecto), y opcionalmente una contraseña para entrar a la interfaz web (",
    Locale::En => " as a default), and optionally a password to log in to the web UI (",
});
msg!(intro_password_login() {
    Locale::Es => ") sin depender de OIDC. ",
    Locale::En => ") without depending on OIDC. ",
});
msg!(intro_admin_grants() {
    Locale::Es => " otorga acceso total: ",
    Locale::En => " grants full access: ",
});
msg!(intro_settings_page() {
    Locale::Es => ", esta página, y cualquier repo ",
    Locale::En => ", this page, and any ",
});
msg!(intro_private_repo() {
    Locale::Es => " sin importar los permisos. Sobre ",
    Locale::En => " repo regardless of permissions. Over ",
});
msg!(intro_ssh_no_password() {
    Locale::Es => " no hay contraseña: la identidad ahí es la clave (",
    Locale::En => " there's still no password: identity there is the key (",
});
msg!(intro_clone_resolved() {
    Locale::Es => "), resuelta al usuario propietario.",
    Locale::En => "), resolved to the owning user.",
});

msg!(users_empty_hint() {
    Locale::Es => "(vacío, aún no se creó ningún usuario)",
    Locale::En => "(empty, no user created yet)",
});
msg!(users_search_placeholder() { Locale::Es => "buscar usuarios", Locale::En => "search users" });
msg!(users_search_button() { Locale::Es => "buscar", Locale::En => "search" });
// An admin's wording of `shared::auth::{email,key}_already_associated`: the
// address or key is another person's to begin with, so there is nothing to
// check about it being theirs.
msg!(email_in_use() {
    Locale::Es => "ese email no se puede usar: ya está en uso",
    Locale::En => "that email can't be used: it is already in use",
});
msg!(key_in_use() {
    Locale::Es => "esa clave no se puede añadir: ya está en uso",
    Locale::En => "that key can't be added: it is already in use",
});
msg!(cannot_delete_own_account() {
    Locale::Es => "no puedes eliminar tu propia cuenta: tiene que hacerlo otro administrador",
    Locale::En => "you can't delete your own account: another administrator has to do it",
});
msg!(add_user_heading() { Locale::Es => "agregar usuario", Locale::En => "add user" });

msg!(username_label() { Locale::Es => "usuario", Locale::En => "username" });
msg!(email_label() { Locale::Es => "correo", Locale::En => "email" });
msg!(password_label() { Locale::Es => "contraseña", Locale::En => "password" });
msg!(admin_label() { Locale::Es => "admin", Locale::En => "admin" });
msg!(pubkey_label() { Locale::Es => "clave publica", Locale::En => "pubkey" });
msg!(user_access_heading() { Locale::Es => "Acceso", Locale::En => "Access" });
msg!(user_account_heading() { Locale::Es => "Cuenta", Locale::En => "Account" });
msg!(repos_label() { Locale::Es => "repos", Locale::En => "repos" });
msg!(repo_label() { Locale::Es => "repo", Locale::En => "repo" });
msg!(permission_label() { Locale::Es => "permiso", Locale::En => "permission" });

msg!(email_placeholder() {
    Locale::Es => "(opcional, para login con OIDC)",
    Locale::En => "(optional, for OIDC login)",
});
msg!(password_placeholder() {
    Locale::Es => "(opcional, para login con contraseña)",
    Locale::En => "(optional, for password login)",
});
msg!(pubkey_optional_placeholder() {
    Locale::Es => "(opcional) ssh-ed25519 AAAA... comentario",
    Locale::En => "(optional) ssh-ed25519 AAAA... comment",
});
msg!(pubkey_key_placeholder() {
    Locale::Es => "ssh-ed25519 AAAA... comentario",
    Locale::En => "ssh-ed25519 AAAA... comment",
});
msg!(repo_field_placeholder() {
    Locale::Es => "proyectoA (o * como valor por defecto)",
    Locale::En => "projectA (or * as default)",
});

msg!(admin_full_access_checkbox() {
    Locale::Es => " acceso total (ajustes/usuarios/repos privados)",
    Locale::En => " full access (settings/users/private repos)",
});

msg!(create_button() { Locale::Es => "crear", Locale::En => "create" });
msg!(delete_button() { Locale::Es => "eliminar", Locale::En => "delete" });
msg!(add_key_button() { Locale::Es => "agregar clave", Locale::En => "add key" });
msg!(add_update_repo_button() { Locale::Es => "agregar/actualizar repo", Locale::En => "add/update repo" });
msg!(change_password_button() { Locale::Es => "cambiar contraseña", Locale::En => "change password" });
msg!(set_password_button() { Locale::Es => "establecer contraseña", Locale::En => "set password" });
msg!(storage_quota_placeholder() { Locale::Es => "50M, 5G... (vacío = sin límite)", Locale::En => "50M, 5G... (empty = unlimited)" });
msg!(storage_quota_current_prefix() { Locale::Es => "límite actual: ", Locale::En => "current limit: " });
msg!(set_storage_quota_button() { Locale::Es => "guardar límite", Locale::En => "save limit" });
msg!(remove_admin_button() { Locale::Es => "quitar admin", Locale::En => "remove admin" });
msg!(make_admin_button() { Locale::Es => "hacer admin", Locale::En => "make admin" });
msg!(remove_federation_moderator_button() {
    Locale::Es => "quitar moderador de federación",
    Locale::En => "remove federation moderator",
});
msg!(make_federation_moderator_button() {
    Locale::Es => "hacer moderador de federación",
    Locale::En => "make federation moderator",
});
msg!(disable_totp_button() {
    Locale::Es => "deshabilitar 2FA (perdí el dispositivo)",
    Locale::En => "disable 2FA (lost the device)",
});
msg!(delete_user_button() { Locale::Es => "eliminar usuario", Locale::En => "delete user" });
msg!(remove_button() { Locale::Es => "quitar", Locale::En => "remove" });

msg!(remove_pubkey_confirm(username: &str) {
    Locale::Es => "¿quitar esta clave SSH de '{username}'? no podrá usarla para push/clone por ssh.",
    Locale::En => "remove this SSH key from '{username}'? they lose ssh push/clone access with it.",
});
msg!(set_email_confirm(username: &str) {
    Locale::Es => "¿cambiar el correo de '{username}'?",
    Locale::En => "change '{username}''s email?",
});
msg!(set_password_confirm(username: &str) {
    Locale::Es => "¿cambiar la contraseña de '{username}'? la anterior deja de funcionar de inmediato.",
    Locale::En => "change '{username}''s password? the old one stops working immediately.",
});
msg!(make_admin_confirm(username: &str) {
    Locale::Es => "¿dar a '{username}' acceso total de admin (ajustes/usuarios/repos privados)? sus tokens antiguos con repo:admin dejan de crear repositorios y conservan lo demás.",
    Locale::En => "grant '{username}' full admin access (settings/users/private repos)? their older repo:admin tokens stop creating repos and keep the rest.",
});
msg!(remove_admin_confirm(username: &str) {
    Locale::Es => "¿quitar el acceso de admin a '{username}'? sus tokens con algún permiso admin_*, o que crean repositorios en cualquier espacio de la instancia, se revocan enteros y no se pueden recuperar.",
    Locale::En => "remove admin access from '{username}'? their tokens with any admin_* permission, or that create repos in any namespace, are revoked whole, for good.",
});
msg!(admin_tokens_kept(username: &str) {
    Locale::Es => "'{username}' no es admin, pero no se han podido revocar o limitar todos sus tokens con permisos admin_* o que crean repositorios en cualquier espacio de la instancia. Mientras tanto eso no les vale; repite el cambio para volver a intentarlo.",
    Locale::En => "'{username}' is not an admin, but not all of their tokens with admin_* permissions, or that create repos in any namespace, could be revoked or limited. Neither works meanwhile; make the change again to retry.",
});
msg!(disable_totp_confirm(username: &str) {
    Locale::Es => "¿desactivar 2FA de '{username}'? su cuenta quedara protegida solo por la contraseña.",
    Locale::En => "disable 2FA for '{username}'? their account is then protected by password alone.",
});
msg!(delete_user_confirm(username: &str) {
    Locale::Es => "¿eliminar la cuenta de '{username}'? no se puede deshacer.",
    Locale::En => "delete '{username}''s account? this cannot be undone.",
});
msg!(archived_credentials_kept(username: &str) {
    Locale::Es => "'{username}' se ha eliminado, pero en el bucket sigue una copia cifrada de credenciales eliminadas. `gitquarry fsck --archived-credentials --apply` la borra; el log del servidor dice por qué se quedó.",
    Locale::En => "'{username}' was deleted, but a sealed copy of deleted credentials is still in the bucket. `gitquarry fsck --archived-credentials --apply` purges it; the server log says why it stayed.",
});
msg!(avatar_image_kept(username: &str) {
    Locale::Es => "'{username}' se ha eliminado, pero la imagen de su avatar sigue en el bucket. `gitquarry fsck --apply` la borra; el log del servidor dice por qué se quedó.",
    Locale::En => "'{username}' was deleted, but their avatar image is still in the bucket. `gitquarry fsck --apply` deletes it; the server log says why it stayed.",
});
msg!(remove_repo_perm_confirm(username: &str) {
    Locale::Es => "¿quitar este acceso a repo de '{username}'?",
    Locale::En => "remove this repo access from '{username}'?",
});

msg!(password_no_changes_placeholder() { Locale::Es => "(sin cambios)", Locale::En => "(no changes)" });
msg!(password_none_placeholder() { Locale::Es => "(sin contraseña)", Locale::En => "(no password)" });

msg!(no_keys_hint() { Locale::Es => "(sin claves todavía)", Locale::En => "(no keys yet)" });
msg!(no_repos_hint_before_star() {
    Locale::Es => "(sin repos todavía — ",
    Locale::En => "(no repos yet — ",
});
msg!(no_repos_hint_after_star() {
    Locale::Es => " es el valor por defecto para quien no este listado)",
    Locale::En => " is the default for anyone not listed)",
});

msg!(permission_guest_label() { Locale::Es => "invitado", Locale::En => "guest" });
msg!(permission_reporter_label() { Locale::Es => "lector", Locale::En => "reporter" });
msg!(permission_developer_label() { Locale::Es => "desarrollador", Locale::En => "developer" });
msg!(permission_maintainer_label() { Locale::Es => "mantenedor", Locale::En => "maintainer" });
msg!(permission_owner_label() { Locale::Es => "propietario", Locale::En => "owner" });

// Admin-only primary-email field -- see
// `gitquarry_core::auth::domain::user::set_email` on why this is admin-only
// and not part of `/_account/security`.
msg!(set_email_button() { Locale::Es => "guardar correo", Locale::En => "save email" });
msg!(set_email_placeholder() {
    Locale::Es => "correo (vacío = ninguno)",
    Locale::En => "email (empty = none)",
});
/// `count` stored users can't be read: they are missing from the page, or
/// shown on it as deleted.
pub fn unreadable_users_warning(locale: Locale, count: usize) -> String {
    match (locale, count) {
        (Locale::Es, 1) => {
            "falta un usuario en esta página, o sale como eliminado: 1 no se puede leer; el log del servidor dice cuál"
                .to_string()
        }
        (Locale::En, 1) => {
            "a user is missing from this page, or shown as deleted: 1 can't be read; the server log says which"
                .to_string()
        }
        (Locale::Es, _) => format!(
            "faltan usuarios en esta página, o salen como eliminados: {count} no se pueden leer; el log del servidor dice cuáles"
        ),
        (Locale::En, _) => format!(
            "some users are missing from this page, or shown as deleted: {count} can't be read; the server log says which"
        ),
    }
}
