use super::super::super::{Locale, msg};

fn day_count(locale: Locale, days: u32) -> String {
    match (locale, days) {
        (Locale::Es, 1) => "1 día".to_string(),
        (Locale::En, 1) => "1 day".to_string(),
        (Locale::Es, _) => format!("{days} días"),
        (Locale::En, _) => format!("{days} days"),
    }
}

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
    Locale::Es => "¿revocar el token '{label}'? cualquier cosa que lo use dejará de funcionar de inmediato.",
    Locale::En => "revoke token '{label}'? anything using it stops working immediately.",
});

msg!(edit_button() { Locale::Es => "editar", Locale::En => "edit" });
msg!(edit_heading(label: &str) { Locale::Es => "editar el token '{label}'", Locale::En => "edit token '{label}'" });
msg!(edit_intro() {
    Locale::Es => "El secreto no cambia, así que lo que ya usa el token sigue funcionando, con lo que guardes aquí. Quitar permisos es inmediato; darle más, o más tiempo, pide confirmar quién eres, porque también lo recibe quien haya copiado el secreto. Si puede haberse filtrado, revócalo.",
    Locale::En => "The secret doesn't change, so whatever uses the token keeps working, with what you save here. Taking permissions away is immediate; giving it more, or more time, asks you to confirm who you are, because anyone who copied the secret gets that too. If it may have leaked, revoke it.",
});
msg!(edit_save_button() { Locale::Es => "guardar cambios", Locale::En => "save changes" });
msg!(edit_cancel() { Locale::Es => "cancelar", Locale::En => "cancel" });
pub fn edit_drop_unseen(locale: Locale, count: usize) -> String {
    match (locale, count) {
        (Locale::Es, 1) => "quitar también el repositorio de este token que ya no puedes ver (1). Si no marcas esto, se queda como está.".to_string(),
        (Locale::En, 1) => "also take off this token's repo that you can no longer see (1). Left unticked, it stays as it is.".to_string(),
        (Locale::Es, _) => format!("quitar también los repositorios de este token que ya no puedes ver ({count}). Si no marcas esto, se quedan como están."),
        (Locale::En, _) => format!("also take off this token's repos that you can no longer see ({count}). Left unticked, they stay as they are."),
    }
}
msg!(edit_identity_hint() {
    Locale::Es => "Solo hace falta para dar más permisos o más tiempo.",
    Locale::En => "Only needed to give more permissions or more time.",
});
msg!(create_identity_hint() {
    Locale::Es => "Siempre hace falta para crear un token.",
    Locale::En => "Always needed to create a token.",
});
msg!(create_asks_identity() {
    Locale::Es => "escribe tu contraseña o un código 2FA en «confirma tu identidad» y crea el token otra vez.",
    Locale::En => "type your password or a 2FA code under \"confirm it is you\" and create the token again.",
});
// For an account with neither a password nor 2FA.
msg!(asks_confirmation() {
    Locale::Es => "falta confirmar que eres tú: usa el botón de «confirma tu identidad».",
    Locale::En => "confirm it is you first, with the button under \"confirm it is you\".",
});
msg!(cannot_confirm() {
    Locale::Es => "esta cuenta no tiene con qué confirmar tu identidad: pide a un administrador que le ponga una contraseña.",
    Locale::En => "this account has nothing to confirm it is you with: ask an administrator to set a password for it.",
});
msg!(confirm_with_passkey_button() {
    Locale::Es => "confirmar con una passkey y guardar",
    Locale::En => "confirm with a passkey and save",
});
msg!(sign_in_again_button() {
    Locale::Es => "volver a entrar con OIDC",
    Locale::En => "sign in again with OIDC",
});
msg!(sign_in_again_hint() {
    Locale::Es => "Si no has entrado con OIDC en los últimos 5 minutos, al guardar te pedirá entrar otra vez. Lo que escribas se conserva.",
    Locale::En => "If you haven't signed in with OIDC in the last 5 minutes, saving asks you to sign in again. What you type is kept.",
});
msg!(sign_in_after_changes_hint() {
    Locale::Es => "Si cambias algo más, guarda otra vez antes de salir.",
    Locale::En => "If you change anything else, save again before you go.",
});
msg!(identity_confirmed() {
    Locale::Es => "identidad confirmada. Aquí está lo que habías escrito: revísalo y guárdalo.",
    Locale::En => "identity confirmed. Here is what you had typed: check it and save it.",
});
msg!(draft_too_long() {
    Locale::Es => "falta confirmar que eres tú, y esto es demasiado largo para conservarlo mientras tanto: cópialo, vuelve a entrar con OIDC y rellénalo en los 5 minutos siguientes.",
    Locale::En => "confirm it is you first. This form is too long to be kept meanwhile: copy it, sign in again with OIDC and fill it in within 5 minutes.",
});
msg!(draft_lost() {
    Locale::Es => "lo que habías escrito ya no está guardado; rellena el formulario otra vez.",
    Locale::En => "what you had typed is no longer kept; fill the form in again.",
});
msg!(edit_asks_identity() {
    Locale::Es => "estos cambios dan al token más permisos o más tiempo. Escribe tu contraseña o un código 2FA en «confirma tu identidad» y guarda otra vez.",
    Locale::En => "these changes give the token more permissions or more time. Type your password or a 2FA code under \"confirm it is you\" and save again.",
});
msg!(edit_gone() {
    Locale::Es => "ese token no existe, o no es tuyo.",
    Locale::En => "that token doesn't exist, or isn't yours.",
});
msg!(edit_expired() {
    Locale::Es => "ese token ha caducado y ya no se puede editar. Crea uno nuevo.",
    Locale::En => "that token has expired and can't be edited any more. Create a new one.",
});
pub fn edit_past_cap(locale: Locale, cap: &str, max: u32) -> String {
    let max = day_count(locale, max);
    match locale {
        Locale::Es => format!(
            "duración: este token no puede pasar del {cap}, {max} después de crearlo. Elige menos días o crea otro."
        ),
        Locale::En => format!(
            "lifetime: this token can't last past {cap}, {max} after it was created. Choose fewer days or create another."
        ),
    }
}
pub fn above_risk_max(locale: Locale, max: u32) -> String {
    let max = day_count(locale, max);
    match locale {
        Locale::Es => format!("duración: un token con estos permisos dura como mucho {max} en esta instancia."),
        Locale::En => format!("lifetime: a token with permissions like these lives at most {max} on this instance."),
    }
}
msg!(edit_past_cut(until: &str) {
    Locale::Es => "duración: una edición dejó este token hasta el {until} como mucho.",
    Locale::En => "lifetime: an edit left this token until {until} at most.",
});
msg!(edit_no_creation_time() {
    Locale::Es => "duración: no consta cuándo se creó este token, así que no se puede alargar. Crea otro.",
    Locale::En => "lifetime: there is no record of when this token was created, so it can't be extended. Create another.",
});
msg!(lifetime_kept(at: &str) { Locale::Es => "no cambiarla (hasta {at})", Locale::En => "leave it (until {at})" });
msg!(lifetime_kept_never() { Locale::Es => "no cambiarla (sin caducidad)", Locale::En => "leave it (no expiry)" });
/// What a lifetime chosen for a token that administers something is held to.
fn risk_maxima(locale: Locale, sensitive: u32, admin: u32) -> String {
    let (sensitive, admin) = (day_count(locale, sensitive), day_count(locale, admin));
    match locale {
        Locale::Es => format!(
            "Uno que administra repositorios o grupos (repo:admin) o los crea (repo:create) dura como mucho {sensitive}, y uno que administra la instancia (admin:read, admin:write), {admin}."
        ),
        Locale::En => format!(
            "One that administers repos or groups (repo:admin) or creates them (repo:create) lives at most {sensitive}, and one that administers the instance (admin:read, admin:write), {admin}."
        ),
    }
}
pub fn edit_lifetime_hint_max(locale: Locale, max: u32, sensitive: u32, admin: u32) -> String {
    let (max, risky) = (day_count(locale, max), risk_maxima(locale, sensitive, admin));
    match locale {
        Locale::Es => format!(
            "Los días cuentan desde ahora. Ningún token pasa de {max} desde que se creó. {risky} Si le das más a un token que dura más que eso, se acorta."
        ),
        Locale::En => format!(
            "Days count from now. No token lasts past {max} from its creation. {risky} Giving more to a token that lasts longer than that shortens it."
        ),
    }
}
pub fn edit_lifetime_hint_open(locale: Locale, sensitive: u32, admin: u32) -> String {
    let risky = risk_maxima(locale, sensitive, admin);
    match locale {
        Locale::Es => {
            format!("Los días cuentan desde ahora. {risky} Si le das más a un token que dura más que eso, se acorta.")
        }
        Locale::En => {
            format!("Days count from now. {risky} Giving more to a token that lasts longer than that shortens it.")
        }
    }
}
msg!(summary_asks_identity() {
    Locale::Es => "Esto le da más de lo que tiene ahora: para guardarlo tendrás que confirmar tu identidad.",
    Locale::En => "This gives it more than it has now: saving it will ask you to confirm it is you.",
});
msg!(token_edited() { Locale::Es => "token guardado; su secreto es el mismo.", Locale::En => "token saved; its secret is the same." });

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
    Locale::Es => "Formato: propietario/repositorio:permiso, separados por comas. El permiso es reporter, developer, maintainer u owner, y es lo máximo que el token puede hacer ahí. Para un repositorio que también esté en la lista, vale lo escrito aquí.",
    Locale::En => "Format: owner/repo:permission, separated by commas. The permission is reporter, developer, maintainer or owner, and is the most the token may do there. For a repo also set in the list, what is written here counts.",
});
msg!(expires_days_placeholder() { Locale::Es => "días (a medida)", Locale::En => "days (custom)" });
msg!(expires_days_label() { Locale::Es => "duración a medida, en días", Locale::En => "custom lifetime in days" });
msg!(lifetime_label() { Locale::Es => "duración", Locale::En => "lifetime" });
pub fn lifetime_default(locale: Locale, days: u32) -> String {
    let days = day_count(locale, days);
    match locale {
        Locale::Es => format!("por defecto ({days})"),
        Locale::En => format!("default ({days})"),
    }
}
pub fn lifetime_default_admin(locale: Locale, days: u32, admin: u32) -> String {
    let days = day_count(locale, days);
    match locale {
        Locale::Es => format!("por defecto ({days}, {admin} con scopes de administración)"),
        Locale::En => format!("default ({days}, {admin} with admin scopes)"),
    }
}
pub fn lifetime_days(locale: Locale, days: u32) -> String {
    day_count(locale, days)
}
pub fn lifetime_max(locale: Locale, max: u32) -> String {
    let max = day_count(locale, max);
    match locale {
        Locale::Es => format!("el máximo ({max})"),
        Locale::En => format!("the maximum ({max})"),
    }
}
msg!(lifetime_no_expiry() { Locale::Es => "sin caducidad", Locale::En => "no expiry" });
msg!(lifetime_custom() { Locale::Es => "a medida (días al lado)", Locale::En => "custom (days alongside)" });
pub fn lifetime_hint_max(locale: Locale, max: u32, sensitive: u32, admin: u32) -> String {
    let (max, risky) = (day_count(locale, max), risk_maxima(locale, sensitive, admin));
    match locale {
        Locale::Es => format!(
            "Por defecto 90 días (30 con repo:admin, repo:create, admin:read o admin:write), o el máximo si es menor. Esta instancia no deja que un token viva más de {max}. {risky} Renovarlo por la API (/_api/v1/tokens/self/renew) lo alarga dentro de su máximo, contado desde que se creó. A medida, escribe un número entero de días."
        ),
        Locale::En => format!(
            "90 days by default (30 with repo:admin, repo:create, admin:read or admin:write), or the maximum if lower. This instance lets no token live longer than {max}. {risky} Renewing it through the API (/_api/v1/tokens/self/renew) extends it within its maximum, counted from its creation. For a custom lifetime, write a whole number of days."
        ),
    }
}
pub fn lifetime_hint_open(locale: Locale, sensitive: u32, admin: u32) -> String {
    let risky = risk_maxima(locale, sensitive, admin);
    match locale {
        Locale::Es => format!(
            "Por defecto 90 días (30 con repo:admin, repo:create, admin:read o admin:write). Esta instancia no fija un máximo para los demás, que también pueden no caducar nunca. {risky} A medida, escribe un número entero de días."
        ),
        Locale::En => format!(
            "90 days by default (30 with repo:admin, repo:create, admin:read or admin:write). This instance sets no maximum for the others, which may also never expire. {risky} For a custom lifetime, write a whole number of days."
        ),
    }
}
msg!(create_button() { Locale::Es => "crear token", Locale::En => "create token" });
msg!(tokens_heading() { Locale::Es => "tus tokens", Locale::En => "your tokens" });

msg!(kind_column_header() { Locale::Es => "tipo", Locale::En => "kind" });
msg!(kind_git() { Locale::Es => "git (HTTPS)", Locale::En => "git (HTTPS)" });
msg!(kind_api() { Locale::Es => "API", Locale::En => "API" });
msg!(api_scopes_label() { Locale::Es => "scopes de la API", Locale::En => "API scopes" });
msg!(api_scopes_hint() {
    Locale::Es => "Marca solo lo que vaya a usar. Nunca dan más de lo que tú puedes hacer, ni más que el acceso puesto a cada repositorio.",
    Locale::En => "Tick only what it will use. They never give more than you can do, nor more than the access set on each repo.",
});
msg!(scope_repo_read() {
    Locale::Es => "Lee código, historial, merge requests y releases.",
    Locale::En => "Reads code, history, merge requests and releases.",
});
msg!(scope_repo_write() {
    Locale::Es => "Lo anterior, y además hace commits (salvo en la rama por defecto y las protegidas), abre merge requests, comenta, revisa, hace forks y publica releases. No fusiona.",
    Locale::En => "All of that, and also commits (except to the default branch and protected ones), opens merge requests, comments, reviews, forks and publishes releases. It does not merge.",
});
msg!(scope_repo_merge() {
    Locale::Es => "Lee el repositorio y fusiona merge requests. No hace commits ni comenta.",
    Locale::En => "Reads the repo and merges merge requests. It does not commit or comment.",
});
msg!(scope_repo_create() {
    Locale::Es => "Crea repositorios vacíos en tu espacio personal y en los grupos de los que eres owner. No lee ni cambia nada, tampoco lo que crea.",
    Locale::En => "Creates empty repos in your personal namespace and in the groups you own. It reads and changes nothing, not even what it creates.",
});
msg!(create_in_label() { Locale::Es => "crear repositorios", Locale::En => "creating repos" });
msg!(create_in_where() { Locale::Es => "dónde", Locale::En => "where" });
msg!(create_in_own() {
    Locale::Es => "en mi espacio personal y en todos los grupos de los que soy owner, también los que vengan",
    Locale::En => "in my personal namespace and every group I own, those to come included",
});
msg!(create_in_listed() { Locale::Es => "solo en estos", Locale::En => "only in these" });
msg!(create_namespaces_label() { Locale::Es => "solo en", Locale::En => "only in" });
msg!(create_namespaces_hint() {
    Locale::Es => "Tu nombre de usuario o grupos de los que eres owner, separados por comas. Un grupo incluye sus subgrupos. Si escribes algo aquí, el token no crea en ningún otro sitio.",
    Locale::En => "Your username or groups you own, separated by commas. A group includes its subgroups. With anything written here, the token creates nowhere else.",
});
msg!(create_namespaces_placeholder() { Locale::Es => "equipo, equipo/web", Locale::En => "team, team/web" });
msg!(adds_created_label() {
    Locale::Es => "Puede añadirse los repositorios que cree, para usar en ellos sus otros permisos.",
    Locale::En => "It may add the repos it creates to itself, to use its other permissions on them.",
});
msg!(creates_in_some(places: usize) {
    Locale::Es => "sitios donde crea: {places}",
    Locale::En => "places it creates in: {places}",
});
msg!(packages_in_label() { Locale::Es => "paquetes", Locale::En => "packages" });
msg!(packages_in_unsaid() { Locale::Es => "elige dónde", Locale::En => "choose where" });
msg!(packages_in_own() {
    Locale::Es => "en mi espacio personal y en todos mis grupos, también los que vengan",
    Locale::En => "in my personal namespace and all my groups, those to come included",
});
msg!(package_namespaces_hint() {
    Locale::Es => "Tu nombre de usuario o grupos de los que eres miembro, separados por comas. Un grupo incluye sus subgrupos. Si escribes algo aquí, el token no llega a los paquetes de ningún otro sitio.",
    Locale::En => "Your username or groups you are a member of, separated by commas. A group includes its subgroups. With anything written here, the token reaches no packages anywhere else.",
});
msg!(packages_in_some(places: usize) {
    Locale::Es => "sitios con paquetes: {places}",
    Locale::En => "places with packages: {places}",
});
msg!(scope_repo_admin() {
    Locale::Es => "Todo lo del repositorio: leer, escribir, fusionar y cambiar sus ajustes. Mientras administres la instancia, también crea repositorios en cualquier sitio. Para los ajustes, da al repositorio maintainer u owner escribiéndolo a mano.",
    Locale::En => "Everything in the repo: reading, writing, merging and changing its settings. While you are an instance admin, it creates repos anywhere too. For settings, give the repo maintainer or owner by writing it by hand.",
});
msg!(scope_tracker_read() {
    Locale::Es => "Lee tareas, tablero e hitos.",
    Locale::En => "Reads tasks, the board and milestones.",
});
msg!(scope_tracker_write() {
    Locale::Es => "Lo anterior, y además crea, edita, comenta y mueve tareas.",
    Locale::En => "All of that, and also creates, edits, comments on and moves tasks.",
});
msg!(scope_packages_read() {
    Locale::Es => "Descarga paquetes de los espacios que elijas, entre los que puedas leer. No necesita repositorio.",
    Locale::En => "Downloads packages of the namespaces you choose, among those you may read. Needs no repo.",
});
msg!(scope_packages_write() {
    Locale::Es => "Lo anterior, y además publica paquetes y los borra, hasta donde llegue tu permiso en cada espacio. No necesita repositorio.",
    Locale::En => "All of that, and also publishes packages and deletes them, as far as your permission in each namespace goes. Needs no repo.",
});
msg!(scope_account_read() {
    Locale::Es => "Lee tu perfil, la lista de tus tokens (nunca su secreto) y tus grupos. No necesita repositorio.",
    Locale::En => "Reads your profile, the list of your tokens (never a secret) and your groups. Needs no repo.",
});
msg!(scope_account_write() {
    Locale::Es => "Lo anterior, y además cambia tus preferencias y edita, renueva y revoca tus tokens. No gestiona tus grupos. No necesita repositorio.",
    Locale::En => "All of that, and also changes your preferences and edits, renews and revokes your tokens. It does not manage your groups. Needs no repo.",
});
msg!(scope_admin_read() {
    Locale::Es => "Lee todos los usuarios, grupos y tokens de la instancia. Solo mientras eres administrador. No necesita repositorio.",
    Locale::En => "Reads every user, group and token of the instance. Only while you are an admin. Needs no repo.",
});
msg!(scope_admin_write() {
    Locale::Es => "Lo anterior, y además crea, cambia y borra usuarios y grupos, y revoca tokens. Solo mientras eres administrador. No necesita repositorio.",
    Locale::En => "All of that, and also creates, changes and deletes users and groups, and revokes tokens. Only while you are an admin. Needs no repo.",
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

msg!(presets_label() { Locale::Es => "¿para qué lo quieres?", Locale::En => "what is it for?" });
msg!(presets_hint() {
    Locale::Es => "Rellena el formulario por ti; después puedes cambiarlo. Pulsar uno empieza de nuevo.",
    Locale::En => "Fills the form in for you; you can change it afterwards. Picking one starts over.",
});
msg!(preset_clone() { Locale::Es => "clonar y hacer push", Locale::En => "clone and push" });
msg!(preset_ci() { Locale::Es => "CI de solo lectura", Locale::En => "read-only CI" });
msg!(preset_gq() { Locale::Es => "gq (línea de comandos)", Locale::En => "gq (command line)" });
msg!(preset_create() { Locale::Es => "crear repositorios", Locale::En => "create repos" });
msg!(preset_packages() { Locale::Es => "publicar paquetes", Locale::En => "publish packages" });
msg!(preset_wants_read() {
    Locale::Es => "Para este uso basta con dar «leer» a cada repositorio que necesite.",
    Locale::En => "For this use, \"read\" on each repo it needs is enough.",
});
msg!(preset_wants_write() {
    Locale::Es => "Para este uso, da «leer y escribir» a cada repositorio que necesite.",
    Locale::En => "For this use, give \"read and write\" on each repo it needs.",
});
msg!(preset_wants_none() {
    Locale::Es => "Para este uso no hace falta ningún repositorio.",
    Locale::En => "This use needs no repo.",
});

msg!(kind_git_hint() {
    Locale::Es => "Clonar, hacer pull y push con git. Se escribe donde git pide la contraseña.",
    Locale::En => "Clone, pull and push with git. Type it where git asks for a password.",
});
msg!(kind_api_hint() {
    Locale::Es => "Para gq, scripts, agentes y el registro de paquetes. No vale para clonar.",
    Locale::En => "For gq, scripts, agents and the package registry. It can't clone.",
});

msg!(repo_picker_label() { Locale::Es => "elegir repositorios", Locale::En => "choose repositories" });
msg!(repo_picker_hint() {
    Locale::Es => "Da acceso solo a los que necesite. Los tokens de paquetes, cuenta y administración no necesitan ninguno.",
    Locale::En => "Give access only to the ones it needs. Package, account and admin tokens need none.",
});
msg!(repo_picker_empty() {
    Locale::Es => "No tienes permiso propio en ningún repositorio todavía.",
    Locale::En => "You hold no permission of your own on any repo yet.",
});
msg!(repo_picker_truncated(shown: usize) {
    Locale::Es => "Solo se muestran {shown}. Los demás se escriben a mano, debajo.",
    Locale::En => "Only {shown} are shown. Write any other by hand, below.",
});
msg!(repo_filter() { Locale::Es => "buscar un repositorio", Locale::En => "search for a repo" });
msg!(access_none() { Locale::Es => "sin acceso", Locale::En => "no access" });
msg!(access_read() { Locale::Es => "leer", Locale::En => "read" });
msg!(access_write() { Locale::Es => "leer y escribir", Locale::En => "read and write" });
msg!(repos_by_hand() {
    Locale::Es => "escribir repositorios a mano (otros permisos, o uno que no sale en la lista)",
    Locale::En => "write repositories by hand (other permissions, or one not in the list)",
});

msg!(path_picker_label() {
    Locale::Es => "limitar a una parte de un repositorio (opcional)",
    Locale::En => "confine to part of a repo (optional)",
});
msg!(path_picker_hint() {
    Locale::Es => "Elige un repositorio al que ya hayas dado acceso y escribe la ruta desde su raíz, sin / al principio. Directorio: servicios/api (con todo lo que contiene). Archivo: docs/index.md (solo ese). Sin rutas, el token llega al repositorio entero.",
    Locale::En => "Pick a repo you already gave access to and write the path from its root, with no leading /. Directory: services/api (and all it holds). File: docs/index.md (only that one). With no paths, the token reaches the whole repo.",
});
msg!(path_kind_label() { Locale::Es => "tipo de ruta", Locale::En => "kind of path" });
msg!(path_kind_directory() { Locale::Es => "directorio", Locale::En => "directory" });
msg!(path_kind_file() { Locale::Es => "archivo", Locale::En => "file" });
msg!(path_repo_label() { Locale::Es => "repositorio de la ruta", Locale::En => "repo of the path" });
msg!(path_repo_choose() { Locale::Es => "(repositorio)", Locale::En => "(repo)" });
msg!(path_label() { Locale::Es => "ruta", Locale::En => "path" });
msg!(path_example() { Locale::Es => "servicios/api", Locale::En => "services/api" });
msg!(path_add() { Locale::Es => "añadir otra ruta", Locale::En => "add another path" });
msg!(paths_by_hand() { Locale::Es => "escribir rutas a mano", Locale::En => "write paths by hand" });
msg!(path_row_incomplete() {
    Locale::Es => "rutas: cada fila necesita un repositorio y una ruta. Rellena los dos o deja los dos vacíos.",
    Locale::En => "paths: each row needs both a repo and a path. Fill in both or leave both empty.",
});
msg!(path_is_directory(path: &str) {
    Locale::Es => "rutas: {path} termina en /, así que es un directorio y no un archivo. Elige directorio o quita la /.",
    Locale::En => "paths: {path} ends in /, so it is a directory and not a file. Choose directory or remove the /.",
});

msg!(preview_button() { Locale::Es => "ver qué podrá hacer", Locale::En => "see what it will do" });
msg!(summary_heading() { Locale::Es => "lo que podrá hacer este token", Locale::En => "what this token will be able to do" });
msg!(summary_empty() {
    Locale::Es => "Aquí se explica antes de guardarlo, según lo que elijas.",
    Locale::En => "It is spelled out here before you save it, from what you choose.",
});
msg!(summary_incomplete(reason: &str) {
    Locale::Es => "Falta algo o no es válido. {reason}",
    Locale::En => "Something is missing or not valid. {reason}",
});
msg!(summary_git() {
    Locale::Es => "Usa git por HTTPS. No vale para gq, la API ni los paquetes.",
    Locale::En => "Uses git over HTTPS. It doesn't work for gq, the API or packages.",
});
msg!(summary_api() {
    Locale::Es => "Usa la API, gq y el registro de paquetes. No clona ni hace push con git.",
    Locale::En => "Uses the API, gq and the package registry. It can't clone or push with git.",
});
msg!(summary_creates_own() {
    Locale::Es => "Crea repositorios en tu espacio personal y en los grupos de los que seas owner.",
    Locale::En => "Creates repos in your personal namespace and in the groups you own.",
});
msg!(summary_creates_only_in() { Locale::Es => "Crea repositorios solo en", Locale::En => "Creates repos only in" });
msg!(summary_adds_created() {
    Locale::Es => "Puede añadirse los que cree y usar en ellos sus otros permisos.",
    Locale::En => "It may add those it creates to itself, and use its other permissions on them.",
});
msg!(summary_leaves_created() {
    Locale::Es => "No llega a los que crea, salvo que se los des tú.",
    Locale::En => "It doesn't reach those it creates, unless you give them to it.",
});
msg!(summary_packages_own() {
    Locale::Es => "Llega a los paquetes de tu espacio personal y de todos tus grupos, también los que vengan.",
    Locale::En => "It reaches the packages of your personal namespace and all your groups, those to come included.",
});
msg!(summary_packages_only_in() { Locale::Es => "Llega a los paquetes solo en", Locale::En => "It reaches packages only in" });
msg!(summary_repos() { Locale::Es => "Solo en estos repositorios:", Locale::En => "Only in these repos:" });
msg!(summary_no_repos() { Locale::Es => "No llega a ningún repositorio.", Locale::En => "It reaches no repo." });
msg!(summary_level_none() {
    Locale::Es => "nada, porque ese permiso, o el que tienes tú ahí, no da acceso",
    Locale::En => "nothing, because that permission, or the one you hold there, gives no access",
});
msg!(summary_level_read() { Locale::Es => "como mucho, leer", Locale::En => "at most, read" });
msg!(summary_level_write() { Locale::Es => "como mucho, leer y escribir", Locale::En => "at most, read and write" });
msg!(summary_level_maintain() {
    Locale::Es => "como mucho, leer, escribir y cambiar ajustes",
    Locale::En => "at most, read, write and change settings",
});
msg!(summary_only_paths() { Locale::Es => "solo dentro de", Locale::En => "only inside" });
msg!(summary_level_too_low() {
    Locale::Es => "Hay permisos marcados que piden escribir y aquí no podrán.",
    Locale::En => "Some of the ticked permissions need to write, and can't here.",
});
msg!(summary_expires(at: &str) { Locale::Es => "Deja de funcionar el {at}.", Locale::En => "Stops working on {at}." });
msg!(summary_never_expires() {
    Locale::Es => "No caduca nunca: vale hasta que lo revoques.",
    Locale::En => "Never expires: it works until you revoke it.",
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
    Locale::Es => "repositorios: permiso no válido: {permission}. Tiene que ser reporter, developer, maintainer u owner.",
    Locale::En => "repositories: invalid permission: {permission}. It has to be reporter, developer, maintainer or owner.",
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
pub fn above_max(locale: Locale, max: u32, requested: u32) -> String {
    let max = day_count(locale, max);
    match locale {
        Locale::Es => format!("duración: un token vive como mucho {max} en esta instancia, no {requested}."),
        Locale::En => format!("lifetime: a token lives at most {max} on this instance, not {requested}."),
    }
}
pub fn expiry_required(locale: Locale, max: u32) -> String {
    let max = day_count(locale, max);
    match locale {
        Locale::Es => format!("duración: un token tiene que caducar en esta instancia, en un plazo de {max}."),
        Locale::En => format!("lifetime: a token must expire on this instance, within {max}."),
    }
}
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
msg!(path_repo_in_place() {
    Locale::Es => "rutas: el token llega a un grupo o espacio personal entero que contiene ese repositorio, así que una lista de rutas no lo limitaría. Quita la línea.",
    Locale::En => "paths: the token reaches a whole group or personal namespace holding that repo, so a path list would not confine it. Remove the line.",
});
msg!(create_namespace_not_owned(name: &str) {
    Locale::Es => "crear repositorios: no eres owner de ningún espacio llamado «{name}».",
    Locale::En => "creating repos: you own no namespace called \"{name}\".",
});
msg!(no_place_to_create() {
    Locale::Es => "crear repositorios: has elegido «solo en estos» sin escribir ninguno.",
    Locale::En => "creating repos: \"only in these\" is chosen and none is written.",
});
msg!(no_place_for_packages() {
    Locale::Es => "paquetes: elige dónde valen, en todos tus espacios o solo en los que escribas.",
    Locale::En => "packages: choose where they are held, in all your namespaces or only in those you write.",
});
msg!(package_namespace_not_found(name: &str) {
    Locale::Es => "paquetes: no eres miembro de ningún espacio llamado «{name}».",
    Locale::En => "packages: you are in no namespace called \"{name}\".",
});
msg!(no_place_held() {
    Locale::Es => "un permiso sobre grupos o paquetes necesita al menos un sitio donde valer.",
    Locale::En => "a permission on groups or packages needs at least one place it is held over.",
});
msg!(unknown_place_to_create() {
    Locale::Es => "un token solo crea repositorios en tu espacio personal y en grupos de los que eres owner.",
    Locale::En => "a token only creates repos in your personal namespace and in groups you own.",
});
msg!(owner_not_admin() {
    Locale::Es => "solo los tokens de un administrador de la instancia pueden llevar permisos de administración o crear repositorios en cualquier espacio.",
    Locale::En => "only an instance admin's tokens may have administration permissions or create repos in any namespace.",
});
msg!(unknown_place() {
    Locale::Es => "un token solo llega a grupos de los que eres miembro y a tu espacio personal.",
    Locale::En => "a token only reaches groups you are a member of and your personal namespace.",
});
msg!(place_count(max: usize) {
    Locale::Es => "un token nombra como mucho {max} grupos y espacios personales.",
    Locale::En => "a token names at most {max} groups and personal namespaces.",
});
msg!(place_ceiling() {
    Locale::Es => "el permiso sobre un grupo o espacio personal es como mínimo reporter.",
    Locale::En => "the permission on a group or personal namespace is reporter at least.",
});
msg!(repo_ceiling() {
    Locale::Es => "repositorios: el permiso sobre un repositorio es como mínimo reporter.",
    Locale::En => "repositories: the permission on a repo is reporter at least.",
});
msg!(lower_inside() {
    Locale::Es => "un subgrupo no puede llevar un permiso menor que el del grupo que lo contiene, si el token nombra los dos.",
    Locale::En => "a subgroup can't have a lower permission than the group it is in, when the token names both.",
});
msg!(path_count(max: usize) {
    Locale::Es => "rutas: la lista de rutas de un repositorio lleva de 1 a {max} rutas.",
    Locale::En => "paths: a repo's path list needs 1 to {max} paths.",
});
msg!(root_path() {
    Locale::Es => "rutas: una lista de rutas no puede llevar la raíz del repositorio. Escribe un directorio tras los dos puntos, o quita la línea para dar el repositorio entero.",
    Locale::En => "paths: a path list can't hold the repo root. Write a directory after the colon, or remove the line to give the whole repo.",
});
