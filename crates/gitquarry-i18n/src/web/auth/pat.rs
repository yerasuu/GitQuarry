use super::super::super::{Locale, msg};

msg!(page_intro() {
    Locale::Es => "Tokens de larga duración con un permiso explícito por repositorio: los de git clonan y hacen push por HTTPS, los de API valen solo en /_api/v1 y en el registro de paquetes (/_packages). Ninguno vale en el otro, y son distintos de los tokens de federación.",
    Locale::En => "Long-lived tokens with an explicit permission per repo: git tokens clone and push over HTTPS, API tokens work only on /_api/v1 and the package registry (/_packages). Neither works on the other, and both are separate from federation's own tokens.",
});
msg!(secret_reveal_warning() {
    Locale::Es => "Copia este token ahora: no se puede volver a ver.",
    Locale::En => "Copy this token now: it can't be shown again.",
});

msg!(label_column_header() { Locale::Es => "etiqueta", Locale::En => "label" });
msg!(repos_label() { Locale::Es => "repositorios", Locale::En => "repositories" });
msg!(expires_column_header() { Locale::Es => "expira", Locale::En => "expires" });
msg!(last_used_column_header() { Locale::Es => "último uso", Locale::En => "last used" });
msg!(no_tokens_yet_hint() { Locale::Es => "(sin tokens todavía)", Locale::En => "(no tokens yet)" });
msg!(revoke_button() { Locale::Es => "revocar", Locale::En => "revoke" });
msg!(revoke_confirm(label: &str) {
    Locale::Es => "¿revocar el token '{label}'? cualquier cosa que lo use dejara de funcionar de inmediato.",
    Locale::En => "revoke token '{label}'? anything using it stops working immediately.",
});

msg!(create_heading() { Locale::Es => "crear token", Locale::En => "create token" });
msg!(label_placeholder() { Locale::Es => "etiqueta (p. ej. \"laptop de trabajo\")", Locale::En => "label (e.g. \"work laptop\")" });
msg!(label_hint(max: usize) {
    Locale::Es => "Un nombre para reconocerlo, de hasta {max} bytes.",
    Locale::En => "A name to recognise it by, up to {max} bytes.",
});
msg!(repos_placeholder() {
    Locale::Es => "alicia/proyecto:developer, equipo/web:reporter",
    Locale::En => "alice/proj:developer, team/web:reporter",
});
msg!(repos_hint() {
    Locale::Es => "Formato: propietario/repositorio:permiso, separados por comas. El permiso es guest, reporter, developer, maintainer u owner, y es lo máximo que el token puede hacer ahí.",
    Locale::En => "Format: owner/repo:permission, separated by commas. The permission is guest, reporter, developer, maintainer or owner, and is the most the token may do there.",
});
msg!(expires_days_placeholder() { Locale::Es => "días (a medida)", Locale::En => "days (custom)" });
msg!(lifetime_label() { Locale::Es => "duración", Locale::En => "lifetime" });
msg!(lifetime_days(days: u32) { Locale::Es => "{days} días", Locale::En => "{days} days" });
msg!(lifetime_max(max: u32) { Locale::Es => "el máximo ({max} días)", Locale::En => "the maximum ({max} days)" });
msg!(lifetime_no_expiry() { Locale::Es => "sin caducidad", Locale::En => "no expiry" });
msg!(lifetime_custom() { Locale::Es => "a medida (días al lado)", Locale::En => "custom (days alongside)" });
msg!(lifetime_hint_max(max: u32) {
    Locale::Es => "Por defecto 90 días, o el máximo si es menor. Esta instancia no deja que un token viva más de {max} días; renovarlo por la API (/_api/v1/tokens/self/renew) lo alarga dentro de ese máximo. A medida, escribe un número entero de días.",
    Locale::En => "90 days by default, or the maximum if lower. This instance lets no token live longer than {max} days; renewing it through the API (/_api/v1/tokens/self/renew) extends it within that maximum. For a custom lifetime, write a whole number of days.",
});
msg!(lifetime_hint_open() {
    Locale::Es => "Por defecto 90 días. Esta instancia no fija un máximo, así que un token también puede no caducar nunca. A medida, escribe un número entero de días.",
    Locale::En => "90 days by default. This instance sets no maximum, so a token may also never expire. For a custom lifetime, write a whole number of days.",
});
msg!(create_button() { Locale::Es => "crear token", Locale::En => "create token" });
msg!(tokens_heading() { Locale::Es => "tus tokens", Locale::En => "your tokens" });

msg!(kind_column_header() { Locale::Es => "tipo", Locale::En => "kind" });
msg!(kind_git() { Locale::Es => "git (HTTPS)", Locale::En => "git (HTTPS)" });
msg!(kind_api() { Locale::Es => "API", Locale::En => "API" });
msg!(api_scopes_label() { Locale::Es => "scopes de la API", Locale::En => "API scopes" });
msg!(api_scopes_hint() {
    Locale::Es => "Solo para tokens de API. Nunca dan más de lo que tú puedes hacer ni más que el permiso puesto a cada repositorio. repo:write hace commits y abre merge requests, pero no los fusiona: para eso hace falta repo:merge (o repo:admin). packages:read y packages:write valen para los paquetes de los namespaces donde tienes permiso, no para repositorios: un token solo con ellos no necesita repositorio. account:read y account:write valen para tu cuenta, tus tokens y tus grupos; admin:read y admin:write para administrar la instancia, y solo mientras eres administrador. Ninguno de los cuatro necesita repositorio.",
    Locale::En => "API tokens only. They never give more than you can do, nor more than the permission set on each repo. repo:write commits and opens merge requests but does not merge them: that takes repo:merge (or repo:admin). packages:read and packages:write cover the packages of the namespaces you have access to, not repos: a token with only those needs no repo. account:read and account:write cover your account, your tokens and your groups; admin:read and admin:write cover instance administration, and only while you are an admin. None of the four needs a repo.",
});
msg!(paths_label() { Locale::Es => "rutas dentro de un repositorio (opcional)", Locale::En => "paths inside a repo (optional)" });
msg!(paths_placeholder() {
    Locale::Es => "alicia/proyecto:servicios/api",
    Locale::En => "alice/proj:services/api",
});
msg!(paths_hint() {
    Locale::Es => "Formato: propietario/repositorio:directorio, una por línea. Solo para tokens de API: limita a esos directorios un repositorio que ya esté en el campo de repositorios. Un repositorio sin rutas queda entero.",
    Locale::En => "Format: owner/repo:directory, one per line. API tokens only: confines a repo already named in the repositories field to those directories. A repo with no paths stays open in full.",
});

msg!(token_created() {
    Locale::Es => "token creado.",
    Locale::En => "token created.",
});
msg!(token_revoked() {
    Locale::Es => "revocado.",
    Locale::En => "revoked.",
});
msg!(revoke_failed() {
    Locale::Es => "no se ha podido revocar el token, sigue activo.",
    Locale::En => "couldn't delete the token, it is still active.",
});
msg!(revoke_copy_left() {
    Locale::Es => "token revocado, pero en el bucket queda una copia sellada de su hash o del de otro token revocado.",
    Locale::En => "token revoked, but a sealed copy of its hash, or of another revoked token's, is still in the bucket.",
});
msg!(invalid_entry(entry: &str) {
    Locale::Es => "entrada no válida: {entry}",
    Locale::En => "invalid entry: {entry}",
});
msg!(invalid_permission(permission: &str) {
    Locale::Es => "permiso no válido: {permission}",
    Locale::En => "invalid permission: {permission}",
});
msg!(no_wildcard() {
    Locale::Es => "un token de acceso personal no puede abarcar todos los repositorios: nómbralos uno a uno.",
    Locale::En => "a personal access token can't scope to all repos — list them explicitly",
});
msg!(invalid_path_entry(line: &str) {
    Locale::Es => "entrada de rutas no válida: {line}",
    Locale::En => "invalid path entry: {line}",
});
msg!(invalid_path(path: &str) {
    Locale::Es => "ruta no válida: {path}",
    Locale::En => "invalid path: {path}",
});
msg!(paths_on_git_token() {
    Locale::Es => "las rutas solo valen para tokens de API: un clon de git siempre lleva el repositorio entero.",
    Locale::En => "paths apply only to API tokens: a git clone always carries the whole repo",
});
msg!(try_again() {
    Locale::Es => "inténtalo de nuevo.",
    Locale::En => "try again.",
});
msg!(invalid_days(raw: &str) {
    Locale::Es => "número de días no válido: {raw}",
    Locale::En => "invalid number of days: {raw}",
});
msg!(enter_days() {
    Locale::Es => "escribe la duración del token en días.",
    Locale::En => "enter the token's lifetime in days.",
});
msg!(no_maximum() {
    Locale::Es => "esta instancia no fija una duración máxima.",
    Locale::En => "this instance sets no maximum lifetime.",
});
msg!(zero_days() {
    Locale::Es => "un token vive al menos 1 día.",
    Locale::En => "a token lives at least 1 day",
});
msg!(above_max(max: u32, requested: u32) {
    Locale::Es => "un token vive como mucho {max} días en esta instancia, no {requested}.",
    Locale::En => "a token lives at most {max} days on this instance, not {requested}",
});
msg!(expiry_required(max: u32) {
    Locale::Es => "un token tiene que caducar en esta instancia, en un plazo de {max} días.",
    Locale::En => "a token must expire on this instance, within {max} days",
});
msg!(invalid_label(max: usize) {
    Locale::Es => "la etiqueta no puede estar vacía, pasar de {max} bytes ni llevar caracteres de control.",
    Locale::En => "a label can't be empty, longer than {max} bytes or hold control characters.",
});
msg!(no_repo_scope() {
    Locale::Es => "un token necesita al menos un repositorio.",
    Locale::En => "a token needs at least one repo scope",
});
msg!(no_api_scope() {
    Locale::Es => "un token de API necesita al menos un scope.",
    Locale::En => "an API token needs at least one scope",
});
msg!(no_repo_for_scope() {
    Locale::Es => "un token con scopes de repositorio o de tracker necesita al menos un repositorio.",
    Locale::En => "a token with repo or tracker scopes needs at least one repo",
});
msg!(path_repo_not_named() {
    Locale::Es => "una lista de rutas nombra un repositorio que el token no incluye.",
    Locale::En => "a path list names a repo the token does not",
});
msg!(path_count(max: usize) {
    Locale::Es => "la lista de rutas de un repositorio lleva de 1 a {max} rutas.",
    Locale::En => "a repo's path list needs 1 to {max} paths",
});
msg!(root_path() {
    Locale::Es => "una lista de rutas no puede llevar la raíz del repositorio: deja ese repositorio fuera de la lista.",
    Locale::En => "a path list can't hold the repo root; leave the repo out of it instead",
});
