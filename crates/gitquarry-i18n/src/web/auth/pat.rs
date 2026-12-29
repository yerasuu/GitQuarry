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
msg!(lifetime_default(days: u32) { Locale::Es => "por defecto ({days} días)", Locale::En => "default ({days} days)" });
msg!(lifetime_default_admin(days: u32, admin: u32) {
    Locale::Es => "por defecto ({days} días, {admin} con scopes de administración)",
    Locale::En => "default ({days} days, {admin} with admin scopes)",
});
msg!(lifetime_days(days: u32) { Locale::Es => "{days} días", Locale::En => "{days} days" });
msg!(lifetime_max(max: u32) { Locale::Es => "el máximo ({max} días)", Locale::En => "the maximum ({max} days)" });
msg!(lifetime_no_expiry() { Locale::Es => "sin caducidad", Locale::En => "no expiry" });
msg!(lifetime_custom() { Locale::Es => "a medida (días al lado)", Locale::En => "custom (days alongside)" });
msg!(lifetime_hint_max(max: u32) {
    Locale::Es => "Por defecto 90 días (30 con admin:read o admin:write), o el máximo si es menor. Esta instancia no deja que un token viva más de {max} días; renovarlo por la API (/_api/v1/tokens/self/renew) lo alarga dentro de ese máximo. A medida, escribe un número entero de días.",
    Locale::En => "90 days by default (30 with admin:read or admin:write), or the maximum if lower. This instance lets no token live longer than {max} days; renewing it through the API (/_api/v1/tokens/self/renew) extends it within that maximum. For a custom lifetime, write a whole number of days.",
});
msg!(lifetime_hint_open() {
    Locale::Es => "Por defecto 90 días (30 con admin:read o admin:write). Esta instancia no fija un máximo, así que un token también puede no caducar nunca. A medida, escribe un número entero de días.",
    Locale::En => "90 days by default (30 with admin:read or admin:write). This instance sets no maximum, so a token may also never expire. For a custom lifetime, write a whole number of days.",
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
msg!(admin_scopes_warning() {
    Locale::Es => "Con admin:read o admin:write, quien tenga este token llega a todos los usuarios, grupos y tokens de la instancia mientras seas administrador. Dale la duración más corta que te sirva.",
    Locale::En => "With admin:read or admin:write, whoever holds this token reaches every user, group and token of the instance while you are an admin. Give it the shortest lifetime that works for you.",
});
msg!(admin_token_expires(expires: &str) {
    Locale::Es => "Este token administra la instancia y vale hasta {expires}. Revócalo en cuanto dejes de necesitarlo.",
    Locale::En => "This token administers the instance and is valid until {expires}. Revoke it as soon as you no longer need it.",
});
msg!(admin_token_never_expires() {
    Locale::Es => "Este token administra la instancia y no caduca nunca. Revócalo en cuanto dejes de necesitarlo.",
    Locale::En => "This token administers the instance and never expires. Revoke it as soon as you no longer need it.",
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
    Locale::Es => "repositorios: entrada no válida: {entry}. El formato es propietario/repositorio:permiso, p. ej. alicia/proyecto:developer.",
    Locale::En => "repositories: invalid entry: {entry}. The format is owner/repo:permission, e.g. alice/proj:developer.",
});
msg!(invalid_permission(permission: &str) {
    Locale::Es => "repositorios: permiso no válido: {permission}. Tiene que ser guest, reporter, developer, maintainer u owner.",
    Locale::En => "repositories: invalid permission: {permission}. It has to be guest, reporter, developer, maintainer or owner.",
});
msg!(no_wildcard() {
    Locale::Es => "repositorios: un token de acceso personal no puede abarcar todos los repositorios. Nómbralos uno a uno, como propietario/repositorio:permiso.",
    Locale::En => "repositories: a personal access token can't scope to all repos. List them one by one, as owner/repo:permission.",
});
msg!(repo_not_found(repo: &str) {
    Locale::Es => "repositorios: el repositorio '{repo}' no existe. El formato es propietario/repositorio:permiso.",
    Locale::En => "repositories: repo '{repo}' doesn't exist. The format is owner/repo:permission.",
});
msg!(path_repo_not_found(repo: &str) {
    Locale::Es => "rutas: el repositorio '{repo}' no existe. El formato es propietario/repositorio:directorio.",
    Locale::En => "paths: repo '{repo}' doesn't exist. The format is owner/repo:directory.",
});
msg!(invalid_path_entry(line: &str) {
    Locale::Es => "rutas: entrada no válida: {line}. El formato es propietario/repositorio:directorio, p. ej. alicia/proyecto:servicios/api. Para dar el repositorio entero, ponlo en el campo de repositorios y deja las rutas vacías.",
    Locale::En => "paths: invalid entry: {line}. The format is owner/repo:directory, e.g. alice/proj:services/api. To give the whole repo, name it in the repositories field and leave paths empty.",
});
msg!(invalid_path(path: &str) {
    Locale::Es => "rutas: ruta no válida: {path}. Tiene que ser un directorio desde la raíz del repositorio, sin / al principio ni .., p. ej. servicios/api.",
    Locale::En => "paths: invalid path: {path}. It has to be a directory from the repo root, with no leading / and no .., e.g. services/api.",
});
msg!(paths_on_git_token() {
    Locale::Es => "las rutas solo valen para tokens de API: un clon de git siempre lleva el repositorio entero. Deja las rutas vacías o elige el tipo API.",
    Locale::En => "paths apply only to API tokens: a git clone always carries the whole repo. Leave paths empty or choose the API kind.",
});
msg!(try_again() {
    Locale::Es => "inténtalo de nuevo.",
    Locale::En => "try again.",
});
msg!(invalid_days(raw: &str) {
    Locale::Es => "duración: número de días no válido: {raw}. Escribe un número entero, p. ej. 30.",
    Locale::En => "lifetime: invalid number of days: {raw}. Write a whole number, e.g. 30.",
});
msg!(enter_days() {
    Locale::Es => "duración: escribe la duración del token en días. Un número entero, p. ej. 30.",
    Locale::En => "lifetime: enter the token's lifetime in days, a whole number, e.g. 30.",
});
msg!(no_maximum() {
    Locale::Es => "duración: esta instancia no fija una duración máxima. Elige un número de días.",
    Locale::En => "lifetime: this instance sets no maximum. Choose a number of days.",
});
msg!(zero_days() {
    Locale::Es => "duración: un token vive al menos 1 día.",
    Locale::En => "lifetime: a token lives at least 1 day.",
});
msg!(above_max(max: u32, requested: u32) {
    Locale::Es => "duración: un token vive como mucho {max} días en esta instancia, no {requested}.",
    Locale::En => "lifetime: a token lives at most {max} days on this instance, not {requested}.",
});
msg!(expiry_required(max: u32) {
    Locale::Es => "duración: un token tiene que caducar en esta instancia, en un plazo de {max} días.",
    Locale::En => "lifetime: a token must expire on this instance, within {max} days.",
});
msg!(invalid_label(max: usize) {
    Locale::Es => "la etiqueta no puede estar vacía, pasar de {max} bytes ni llevar caracteres de control.",
    Locale::En => "a label can't be empty, longer than {max} bytes or hold control characters.",
});
msg!(no_repo_scope() {
    Locale::Es => "repositorios: un token necesita al menos un repositorio. Escríbelo como propietario/repositorio:permiso.",
    Locale::En => "repositories: a token needs at least one repo. Write it as owner/repo:permission.",
});
msg!(no_api_scope() {
    Locale::Es => "scopes de la API: un token de API necesita al menos un scope. Marca al menos una casilla.",
    Locale::En => "API scopes: an API token needs at least one scope. Tick at least one box.",
});
msg!(no_repo_for_scope() {
    Locale::Es => "repositorios: un token con scopes de repositorio o de tracker necesita al menos un repositorio. Escríbelo como propietario/repositorio:permiso.",
    Locale::En => "repositories: a token with repo or tracker scopes needs at least one repo. Write it as owner/repo:permission.",
});
msg!(path_repo_not_named() {
    Locale::Es => "rutas: una línea nombra un repositorio que el token no incluye. Añádelo al campo de repositorios como propietario/repositorio:permiso.",
    Locale::En => "paths: a line names a repo the token does not. Add it to the repositories field as owner/repo:permission.",
});
msg!(path_count(max: usize) {
    Locale::Es => "rutas: la lista de rutas de un repositorio lleva de 1 a {max} rutas.",
    Locale::En => "paths: a repo's path list needs 1 to {max} paths.",
});
msg!(root_path() {
    Locale::Es => "rutas: una lista de rutas no puede llevar la raíz del repositorio. Escribe un directorio tras los dos puntos, o quita la línea para dar el repositorio entero.",
    Locale::En => "paths: a path list can't hold the repo root. Write a directory after the colon, or remove the line to give the whole repo.",
});
