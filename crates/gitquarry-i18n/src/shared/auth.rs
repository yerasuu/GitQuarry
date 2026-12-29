//! Auth-domain messages: user/group/session/security/TOTP/preferences —
//! reused across `auth::domain::{user,group}` and `webui::auth::web::*`.

use super::super::{Locale, msg};

msg!(
    /// A username that doesn't resolve to any existing `User` — confirmed
    /// duplicated verbatim across `auth::domain::group`/`auth::domain::user`/
    /// `domain::repo`/`auth::web::favorites`.
    user_not_found(username: &str) {
        Locale::Es => "usuario '{username}' no existe",
        Locale::En => "user '{username}' doesn't exist",
    }
);

msg!(
    /// `auth::domain::user::check_named_user`: the actor named too many
    /// accounts that don't exist. Never names the username, since the answer
    /// must be the same for one that does.
    too_many_unknown_users() {
        Locale::Es => "demasiados nombres de usuario inexistentes: espera un minuto y vuelve a intentarlo",
        Locale::En => "too many usernames that don't exist: wait a minute and try again",
    }
);

msg!(
    /// Placeholder for a uid-keyed reference (`Group::owners`/
    /// `Team::members`) whose `User` no longer resolves — confirmed
    /// duplicated verbatim across `auth::web::groups`'s member list
    /// (`render_group`) and `auth::web::users`'s own rows.
    user_deleted() {
        Locale::Es => "(usuario eliminado)",
        Locale::En => "(deleted user)",
    }
);

msg!(
    /// `auth::domain::user::add_pubkey`: the fingerprint is already claimed.
    /// Never says by whom, not even that it is someone else, since whoever
    /// tries another person's key would learn that they have an account here.
    key_already_associated() {
        Locale::Es => "esa clave no se puede añadir: comprueba que sea tuya y que no esté ya en uso",
        Locale::En => "that key can't be added: check that it is yours and not already in use",
    }
);

msg!(
    /// `auth::domain::user::reject_if_claimed_as_secondary`: the address is
    /// already this same account's additional email, so claiming it as its
    /// primary would put it in two indexes at once. Another account's gets
    /// [`email_already_associated`] instead.
    email_claimed_as_secondary() {
        Locale::Es => "esa dirección ya figura como correo adicional de esta cuenta; quítala de ahí primero",
        Locale::En => "that address is already this account's additional email; remove it there first",
    }
);

msg!(
    /// `auth::domain::user::{set_email,add_secondary_email}`: the email is
    /// already claimed, as a primary or an additional one. Never says by
    /// whom, for the reason [`key_already_associated`] gives.
    email_already_associated() {
        Locale::Es => "ese email no se puede usar: comprueba que sea tuyo y que no esté ya en uso",
        Locale::En => "that email can't be used: check that it is yours and not already in use",
    }
);

msg!(
    /// `auth::domain::user::remove_pubkey`: nothing to remove.
    no_such_ssh_key() {
        Locale::Es => "la cuenta no tiene ninguna clave ssh con esa huella",
        Locale::En => "the account has no ssh key with that fingerprint",
    }
);

msg!(
    /// `auth::domain::user::remove_gpg_key`: nothing to remove.
    no_such_gpg_key() {
        Locale::Es => "la cuenta no tiene ninguna clave GPG con esa huella",
        Locale::En => "the account has no GPG key with that fingerprint",
    }
);

msg!(
    /// `auth::domain::user::add_gpg_key`: a private key, or no key at all.
    not_a_public_gpg_key() {
        Locale::Es => "eso no es una clave pública OpenPGP en formato ASCII, como la que escribe `gpg --armor --export`; no se ha cambiado nada",
        Locale::En => "that is not an armored OpenPGP public key, as `gpg --armor --export` writes it; nothing was changed",
    }
);

msg!(
    /// `auth::domain::user::add_gpg_key`: a key with this fingerprint is stored.
    gpg_key_already_held(fingerprint: &str) {
        Locale::Es => "la cuenta ya tiene la clave GPG {fingerprint}",
        Locale::En => "the account already has the GPG key {fingerprint}",
    }
);

msg!(
    /// `auth::domain::user::remove_secondary_email`: nothing to remove.
    no_such_secondary_email() {
        Locale::Es => "esa no es ninguna de las direcciones adicionales de la cuenta",
        Locale::En => "that is none of the additional addresses of the account",
    }
);

msg!(
    /// A `perm` form field that isn't one of the five
    /// `auth::access::Permission` tier names — confirmed
    /// duplicated verbatim across `auth::domain::group::set_member`,
    /// `auth::domain::user::parse_repos_field`.
    invalid_permission(other: &str) {
        Locale::Es => "permiso inválido '{other}' (usar guest, reporter, developer, maintainer u owner)",
        Locale::En => "invalid permission '{other}' (use guest, reporter, developer, maintainer, or owner)",
    }
);

msg!(
    /// A TOTP code that doesn't verify against the stored secret — confirmed
    /// duplicated verbatim across `auth::domain::user::confirm_totp`,
    /// `auth::web::login`'s post-password TOTP step.
    incorrect_code() {
        Locale::Es => "código incorrecto",
        Locale::En => "incorrect code",
    }
);

msg!(
    /// `enable_totp` called while 2FA is already on — single call site,
    /// converted alongside its sibling [`incorrect_code`] check in the
    /// same file rather than left half-converted.
    totp_already_enabled() {
        Locale::Es => "2FA ya está activo — desactívalo antes de generar un secreto nuevo",
        Locale::En => "2FA is already on — turn it off before generating a new secret",
    }
);

msg!(
    /// `confirm_totp` called with no pending (unconfirmed) secret to check
    /// `code` against — single call site, same file as the two above.
    no_pending_totp_enrollment() {
        Locale::Es => "no hay una inscripción 2FA pendiente",
        Locale::En => "no pending 2FA enrollment",
    }
);

msg!(
    /// A bulk `"repo:perm"` field entry missing its `:` separator — single
    /// call site (`auth::domain::user::parse_repos_field`), converted alongside
    /// its sibling [`invalid_permission`] check in the same function.
    invalid_entry(entry: &str) {
        Locale::Es => "entrada inválida (esperaba 'repo:read' o 'repo:write'): {entry}",
        Locale::En => "invalid entry (expected 'repo:read' or 'repo:write'): {entry}",
    }
);

msg!(
    /// The session's own `User` record vanished between the request's own
    /// login check and a later re-fetch (rare — a concurrent delete) —
    /// confirmed duplicated verbatim across `auth::web::favorites` (x2),
    /// `auth::web::preferences`, `auth::web::security`.
    account_no_longer_exists() {
        Locale::Es => "tu usuario ya no existe",
        Locale::En => "your account no longer exists",
    }
);

msg!(
    /// A username/group name collision at creation time — confirmed
    /// duplicated verbatim across `auth::web::groups`, `auth::web::users`.
    name_already_taken(name: &str) {
        Locale::Es => "'{name}' ya está en uso (usuario, grupo o repo)",
        Locale::En => "'{name}' is already taken (by a user, a group or a repo)",
    }
);

msg!(
    /// A free username or group name whose previous holder, deleted since, left
    /// repos under it.
    repos_left_under_name(name: &str) {
        Locale::Es => "una cuenta o un grupo eliminado dejó repos bajo '{name}/', que pasarían a quien use ese nombre: muévelos o púrgalos antes, o elige otro nombre",
        Locale::En => "a deleted account or group left repos under '{name}/', which would pass to whoever takes the name: move or purge them first, or pick another name",
    }
);

msg!(
    /// A username rate-limited by `LoginAttempts` — confirmed duplicated
    /// verbatim across `auth::web::login`'s password-form and TOTP-step handlers.
    too_many_failed_attempts() {
        Locale::Es => "demasiados intentos fallidos para este usuario — espera unos minutos y vuelve a intentarlo",
        Locale::En => "too many failed attempts for this account — wait a few minutes and try again",
    }
);

msg!(
    /// Wrong username or password on the local login form — single call
    /// site, converted alongside its sibling
    /// [`too_many_failed_attempts`] check in the same handler.
    wrong_username_or_password() {
        Locale::Es => "usuario o password incorrectos",
        Locale::En => "wrong username or password",
    }
);

msg!(
    /// `auth::web::groups::apply_groups_action`'s `add_group` permission gate.
    only_admin_creates_groups() {
        Locale::Es => "solo un admin puede crear grupos",
        Locale::En => "only an admin can create groups",
    }
);

msg!(
    /// `auth::web::groups::apply_groups_action`'s `delete_group` permission gate.
    only_admin_deletes_groups() {
        Locale::Es => "solo un admin puede borrar grupos",
        Locale::En => "only an admin can delete groups",
    }
);

msg!(
    /// `auth::web::groups::apply_groups_action`'s `set_storage_quota`
    /// permission gate — same reasoning `auth::web::users`'s whole route
    /// being admin-only already has: an owner shouldn't self-raise their
    /// own allowance.
    only_admin_sets_storage_quota() {
        Locale::Es => "solo un admin puede fijar el límite de almacenamiento",
        Locale::En => "only an admin can set the storage quota",
    }
);

msg!(
    /// `auth::web::groups::apply_groups_action`: `me` isn't an owner of the named
    /// group (nor a global admin) for an action that requires managing it.
    you_dont_manage_group(group: &str) {
        Locale::Es => "no administras el grupo '{group}'",
        Locale::En => "you don't manage the group '{group}'",
    }
);

msg!(
    /// A group name that doesn't resolve to any existing `Group` —
    /// distinct from `user_not_found`/`repo_not_found`, only one call
    /// site (`auth::web::groups`) so no duplicate to collapse here.
    group_not_found(group: &str) {
        Locale::Es => "grupo '{group}' no existe",
        Locale::En => "group '{group}' doesn't exist",
    }
);

msg!(
    /// `auth::web::favorites::handler_favorites_get`: the user doesn't exist
    /// or hasn't opted into `favorites_public`. The wording must fit both,
    /// so that it doesn't confirm an account exists.
    no_public_favorites() {
        Locale::Es => "no hay ninguna lista de favoritos publica con ese nombre",
        Locale::En => "there is no public favorites list under that name",
    }
);

msg!(
    /// `auth::web::security`'s `disable_totp` re-auth gate: neither the account
    /// password nor a live TOTP code matched. Distinct from
    /// `wrong_username_or_password` (login form) — different wording,
    /// different call site, not a verbatim duplicate.
    wrong_password_or_code() {
        Locale::Es => "password o código incorrecto",
        Locale::En => "wrong password or code",
    }
);

msg!(
    /// `auth::web::reauth`: the 2FA code is right, but it already signed in or
    /// confirmed something.
    code_already_used() {
        Locale::Es => "ese código 2FA ya se ha usado y cada uno vale una sola vez: espera al siguiente",
        Locale::En => "that 2FA code has already been used and each one works only once: wait for the next one",
    }
);

msg!(
    /// `settings::web::require_admin`: a logged-in non-admin hit an
    /// admin-only page (`/_settings`, `/_users`, a repo's settings tab).
    account_is_not_admin() {
        Locale::Es => "tu usuario no es admin",
        Locale::En => "your account isn't an admin",
    }
);

msg!(
    /// `settings::web::require_admin_or_federation_moderator`: a logged-in
    /// user who is neither a global admin nor `User::is_federation_moderator`
    /// hit a federation-moderation-only page.
    account_is_not_admin_or_moderator() {
        Locale::Es => "tu usuario no es admin ni moderador de federación",
        Locale::En => "your account is neither an admin nor a federation moderator",
    }
);

msg!(
    /// `auth::domain::user::set_own_email` refusing while OIDC is
    /// configured — the address is a login identity there, so only an admin
    /// assigns it.
    primary_email_is_admin_managed() {
        Locale::Es => "con OIDC configurado, el correo principal solo lo puede cambiar un admin",
        Locale::En => "with OIDC configured, only an admin can change the primary email",
    }
);

msg!(
    /// `auth::web::users::apply_users_action`'s `add_repo_perm`: the `repo` field
    /// was submitted empty.
    missing_repo() {
        Locale::Es => "falta el repo",
        Locale::En => "missing repo",
    }
);

msg!(
    /// `auth::web::preferences::handler_preferences_post`'s `set_text_size_pref`:
    /// `TextSize::parse` rejected the submitted value.
    invalid_size(value: &str) {
        Locale::Es => "tamaño inválido: {value}",
        Locale::En => "invalid size: {value}",
    }
);

msg!(
    /// `auth::web::preferences::handler_preferences_post`'s `set_theme_pref`: not
    /// one of the 3 accepted values (`""`/`"dark"`/`"light"`).
    invalid_theme(value: &str) {
        Locale::Es => "tema inválido: {value}",
        Locale::En => "invalid theme: {value}",
    }
);

msg!(
    /// `auth::web::preferences::handler_preferences_post`'s `set_density_pref`:
    /// not one of the 3 accepted values (`""`/`"dense"`/`"airy"`).
    invalid_density(value: &str) {
        Locale::Es => "densidad inválida: {value}",
        Locale::En => "invalid density: {value}",
    }
);

msg!(
    /// `auth::web::appearance::handler_appearance_post`'s `set_locale_pref`:
    /// not one of the 3 accepted values (`""`/`"es"`/`"en"`, the same set
    /// `gitquarry_i18n::Locale::parse` plus the empty "no pick yet" sentinel
    /// accepts).
    invalid_locale(value: &str) {
        Locale::Es => "idioma inválido: {value}",
        Locale::En => "invalid locale: {value}",
    }
);

msg!(
    /// `auth::domain::user::save_filter`: the name is empty, too long or has a control character.
    invalid_filter_name(max: usize) {
        Locale::Es => "el nombre del filtro debe tener entre 1 y {max} caracteres, sin caracteres de control",
        Locale::En => "the filter name must be 1 to {max} characters, with no control characters",
    }
);

msg!(
    /// `auth::domain::user::save_filter`: the query is empty, too long or doesn't parse.
    invalid_filter_query() {
        Locale::Es => "la consulta del filtro no es válida",
        Locale::En => "the filter query is not valid",
    }
);

msg!(
    /// `auth::domain::user::save_filter`: the user is at the cap of saved filters.
    too_many_filters(max: usize) {
        Locale::Es => "ya tienes {max} filtros guardados; borra alguno antes de guardar otro",
        Locale::En => "you already have {max} saved filters; delete one before saving another",
    }
);

msg!(
    /// `auth::web::login`: a session/pending-totp/oidc-flow cookie's `HeaderValue`
    /// failed to parse — confirmed duplicated verbatim across 5 sites
    /// (`handler_login_local` x2, `handler_login_totp_post` x2,
    /// `handler_login_oidc`, `handler_callback` x2 — 7 total call sites).
    building_set_cookie() {
        Locale::Es => "armando Set-Cookie",
        Locale::En => "building Set-Cookie",
    }
);

msg!(
    /// `auth::web::login::handler_login_totp_post`: no `pending-totp` cookie at
    /// all (expired, or navigated to `/_login_totp` directly).
    no_totp_login_in_progress() {
        Locale::Es => "no hay un login en curso (cookie vencida) — volvé a /_login",
        Locale::En => "no login in progress (expired cookie) — go back to /_login",
    }
);

msg!(
    /// `auth::web::login::handler_login_totp_post`: the `pending-totp` cookie's
    /// base64 didn't decode.
    invalid_totp_cookie() {
        Locale::Es => "cookie inválida",
        Locale::En => "invalid cookie",
    }
);

msg!(
    /// `auth::web::login::handler_login_totp_post`: the decrypted `pending-totp`
    /// cookie didn't deserialize.
    corrupt_totp_cookie() {
        Locale::Es => "cookie corrupta",
        Locale::En => "corrupt cookie",
    }
);

msg!(
    /// A subgroup that would nest past `access::MAX_GROUP_DEPTH` — single
    /// call site (`auth::domain::group::create`), rejected there because
    /// `ancestor_group_names` would stop short of the new group and silently
    /// drop its members from every permission check on its repos.
    group_nesting_too_deep(max: usize) {
        Locale::Es => "grupos anidados demasiado profundo (máximo {max} niveles)",
        Locale::En => "groups nested too deep (max {max} levels)",
    }
);

msg!(
    /// A subgroup of a group whose path has a part ending in `.json` —
    /// `auth::domain::group::full_name`.
    no_subgroups_under_json_name(parent: &str) {
        Locale::Es => "'{parent}' no puede tener subgrupos: una parte de su nombre acaba en '.json'",
        Locale::En => "'{parent}' can't have subgroups: a part of its name ends in '.json'",
    }
);

/// Deleting a group that still has subgroups — single call site
/// (`auth::domain::group::delete`); their names are paths under this
/// one, so freeing the namespace would let someone else claim it and
/// inherit membership over them.
pub fn group_still_has_subgroups(locale: Locale, count: usize) -> String {
    match (locale, count) {
        (Locale::Es, 1) => "el grupo todavía tiene 1 subgrupo — elimínalo primero".to_string(),
        (Locale::En, 1) => "this group still has 1 subgroup — delete it first".to_string(),
        (Locale::Es, _) => format!("el grupo todavía tiene {count} subgrupos — elimínalos primero"),
        (Locale::En, _) => format!("this group still has {count} subgroups — delete those first"),
    }
}

msg!(
    /// A passkey route reached while passkeys are off (no public URL) —
    /// `auth::web::passkey` answers 404 with this.
    passkeys_off() {
        Locale::Es => "las passkeys no están activas en esta instancia",
        Locale::En => "passkeys aren't enabled on this instance",
    }
);

msg!(
    /// A passkey finish step whose `passkey-challenge` cookie is missing,
    /// expired, already spent, or issued for another ceremony or account.
    no_passkey_ceremony_in_progress() {
        Locale::Es => "no hay ninguna operación con passkey en curso; vuelve a empezar",
        Locale::En => "no passkey operation in progress; start again",
    }
);

msg!(
    /// A passkey request body that isn't the JSON `style/passkey.js` sends.
    malformed_passkey_request() {
        Locale::Es => "petición de passkey mal formada",
        Locale::En => "malformed passkey request",
    }
);

msg!(
    /// `webauthn::verify_registration` refused the browser's response; the
    /// precise reason goes to the log, not to the page.
    passkey_not_registered() {
        Locale::Es => "no se pudo registrar la passkey",
        Locale::En => "the passkey couldn't be registered",
    }
);

msg!(
    /// A passkey label `access::validate_passkey_label` refuses.
    invalid_passkey_label() {
        Locale::Es => "nombre de passkey vacío, demasiado largo (máximo 64) o con caracteres de control",
        Locale::En => "empty, too long (max 64) or control-character passkey name",
    }
);

msg!(
    /// Removing a passkey that isn't the caller's (or no longer exists).
    passkey_not_found() {
        Locale::Es => "esa passkey no existe",
        Locale::En => "that passkey doesn't exist",
    }
);

msg!(
    /// Any refused passkey sign-in or second factor. Deliberately one
    /// sentence for every `PasskeyRefusal`: which check tripped is for the
    /// log, not for whoever is trying keys.
    passkey_did_not_work() {
        Locale::Es => "esa passkey no ha funcionado",
        Locale::En => "that passkey didn't work",
    }
);
