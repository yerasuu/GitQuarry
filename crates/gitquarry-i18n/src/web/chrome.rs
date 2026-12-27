//! Labels for `webui::mod`'s shared chrome (topnav, admin/account tab bars,
//! repo header tab bar) — the one place every page routes through. Kept
//! separate from the tab **ids** (`"settings"`, `"groups"`, etc.), which
//! stay plain English string constants forever: those ids are also used as
//! `tabs_bar`'s active-tab match key, and a past sweep silently broke
//! active-tab highlighting by translating a label that doubled as its own
//! match key. Never route an id through here.

use super::super::{Locale, msg};

msg!(settings_tab() { Locale::Es => "ajustes", Locale::En => "settings" });
msg!(users_tab() { Locale::Es => "usuarios", Locale::En => "users" });
msg!(groups_tab() { Locale::Es => "grupos", Locale::En => "groups" });
msg!(peers_tab() { Locale::Es => "instancias", Locale::En => "peers" });
msg!(audit_tab() { Locale::Es => "auditoria", Locale::En => "audit" });

msg!(profile_tab() { Locale::Es => "perfil", Locale::En => "profile" });
msg!(favorites_tab() { Locale::Es => "favoritos", Locale::En => "favorites" });
msg!(keys_tab() { Locale::Es => "claves", Locale::En => "keys" });
msg!(security_tab() { Locale::Es => "seguridad", Locale::En => "security" });
msg!(pat_tab() { Locale::Es => "tokens personales", Locale::En => "personal tokens" });
msg!(tokens_tab() { Locale::Es => "tokens", Locale::En => "tokens" });
msg!(account_settings_tab() { Locale::Es => "ajustes", Locale::En => "settings" });
msg!(
    /// `/_account/profile` sidebar entry — avatar/public-profile-facing
    /// settings, distinct from [`profile_tab`] (the public repo-listing page
    /// itself, never part of the settings sidebar).
    account_profile_section() {
        Locale::Es => "perfil",
        Locale::En => "profile",
    }
);
msg!(account_appearance_section() { Locale::Es => "apariencia", Locale::En => "appearance" });
msg!(settings_sidebar_nav_label() { Locale::Es => "navegacion de ajustes de cuenta", Locale::En => "account settings navigation" });
msg!(repo_settings_sidebar_nav_label() { Locale::Es => "navegacion de ajustes del repositorio", Locale::En => "repo settings navigation" });
msg!(server_settings_sidebar_nav_label() { Locale::Es => "navegacion de ajustes del servidor", Locale::En => "server settings navigation" });

msg!(about_tab() { Locale::Es => "acerca de", Locale::En => "about" });
msg!(summary_tab() { Locale::Es => "resumen", Locale::En => "summary" });
msg!(refs_tab() { Locale::Es => "referencias", Locale::En => "refs" });
msg!(log_tab() { Locale::Es => "historial", Locale::En => "log" });
msg!(tree_tab() { Locale::Es => "arbol", Locale::En => "tree" });
msg!(stats_tab() { Locale::Es => "estadisticas", Locale::En => "stats" });
msg!(releases_tab() { Locale::Es => "lanzamientos", Locale::En => "releases" });
msg!(tracker_tab() { Locale::Es => "tracker", Locale::En => "tracker" });
msg!(issues_tab() { Locale::Es => "issues", Locale::En => "issues" });
msg!(merges_tab() { Locale::Es => "merge requests", Locale::En => "merge requests" });
msg!(board_tab() { Locale::Es => "tablero", Locale::En => "board" });
msg!(milestones_tab() { Locale::Es => "milestones", Locale::En => "milestones" });

msg!(repos_nav() { Locale::Es => "explorar", Locale::En => "explore" });
msg!(admin_nav() { Locale::Es => "administracion", Locale::En => "admin" });
msg!(my_repos_nav() { Locale::Es => "mis repos", Locale::En => "my repos" });
msg!(error_title_not_found() { Locale::Es => "No hemos encontrado esa pagina", Locale::En => "We couldn't find that page" });
msg!(error_title_problem() { Locale::Es => "Algo ha salido mal", Locale::En => "Something went wrong" });
msg!(error_title_bad_request() { Locale::Es => "Esa peticion no es valida", Locale::En => "That request wasn't valid" });
msg!(error_title_forbidden() { Locale::Es => "No tienes acceso a esto", Locale::En => "You don't have access to this" });
msg!(error_title_archived() { Locale::Es => "Este repositorio esta archivado", Locale::En => "This repository is archived" });
msg!(error_title_rate_limited() { Locale::Es => "Demasiados intentos", Locale::En => "Too many attempts" });
msg!(too_many_requests() { Locale::Es => "demasiadas peticiones seguidas, espera un minuto y vuelve a intentarlo", Locale::En => "too many requests in a row, wait a minute and try again" });
msg!(error_title_unavailable() { Locale::Es => "Servicio no disponible ahora", Locale::En => "Service unavailable right now" });
msg!(error_hint_not_found() { Locale::Es => "Puede que el enlace este mal escrito, que el repositorio se haya movido o que no tengas permiso para verlo.", Locale::En => "The link may be mistyped, the repository may have moved, or you may not have permission to see it." });
msg!(error_hint_bad_request() { Locale::Es => "Revisa lo que has escrito y vuelve a intentarlo.", Locale::En => "Check what you entered and try again." });
msg!(error_hint_forbidden() { Locale::Es => "Si crees que deberias tenerlo, inicia sesion o pide acceso a quien administra el repositorio.", Locale::En => "If you think you should, sign in or ask whoever administers the repository for access." });
msg!(error_hint_forbidden_signed_in() { Locale::Es => "Si crees que deberias tenerlo, pide acceso a quien administra el repositorio.", Locale::En => "If you think you should, ask whoever administers the repository for access." });
msg!(error_hint_archived() { Locale::Es => "Es de solo lectura hasta que quien lo administra lo desarchive.", Locale::En => "It is read-only until someone who manages it unarchives it." });
msg!(error_hint_rate_limited() { Locale::Es => "Espera un par de minutos y vuelve a intentarlo.", Locale::En => "Wait a couple of minutes and try again." });
msg!(error_hint_unavailable() { Locale::Es => "Vuelve a intentarlo en unos instantes.", Locale::En => "Try again in a moment." });
msg!(error_hint_problem() { Locale::Es => "El fallo ya esta registrado en el servidor. Si se repite, avisa a quien administra esta instancia.", Locale::En => "The failure is logged on the server. If it keeps happening, tell whoever runs this instance." });
msg!(error_sign_in() { Locale::Es => "Iniciar sesion", Locale::En => "Sign in" });
msg!(error_go_home() { Locale::Es => "Ir al inicio", Locale::En => "Go to the home page" });
msg!(new_repo_nav() { Locale::Es => "nuevo repo", Locale::En => "new repo" });
msg!(skip_to_content() { Locale::Es => "saltar al contenido", Locale::En => "skip to content" });
msg!(menu_toggle_label() { Locale::Es => "menu", Locale::En => "menu" });
msg!(page_tabs_nav_label() { Locale::Es => "secciones de la pagina", Locale::En => "page sections" });
msg!(page_tabs_toggle_label() { Locale::Es => "menu de secciones de la pagina", Locale::En => "page sections menu" });
msg!(project_subnav_label() { Locale::Es => "secciones de gestion", Locale::En => "project sections" });
msg!(breadcrumb_nav_label() { Locale::Es => "ruta", Locale::En => "breadcrumb" });

msg!(archived_notice() {
    Locale::Es => "archivado",
    Locale::En => "archived",
});
msg!(archived_notice_detail() {
    Locale::Es => "de solo lectura: no admite pushes ni cambios en ramas, etiquetas, releases o merge requests",
    Locale::En => "read-only: takes no pushes and no changes to branches, tags, releases or merge requests",
});
msg!(owner_label() { Locale::Es => "propietario", Locale::En => "owner" });

msg!(
    /// Generic client-side failure toast for `app.js`'s `data-async` forms
    /// (star/watch, theme/text-size toggles, MR close, etc.) -- read from
    /// `<body data-error-generic>` (see `page_chrome::layout`) rather than
    /// hardcoded in JS, same reasoning as `data-confirm`'s messages: it's
    /// user-facing text and this crate is the only place `Locale` is known.
    async_request_failed() {
        Locale::Es => "algo fallo, intenta de nuevo",
        Locale::En => "something went wrong, try again",
    }
);

msg!(limited_visibility_badge() { Locale::Es => "limitado", Locale::En => "limited" });
msg!(private_visibility_badge() { Locale::Es => "privado", Locale::En => "private" });
msg!(unlisted_visibility_badge() { Locale::Es => "oculto", Locale::En => "unlisted" });
msg!(changelog_nav() { Locale::Es => "changelog", Locale::En => "changelog" });
msg!(source_nav() { Locale::Es => "codigo fuente", Locale::En => "source" });
msg!(changelog_heading() { Locale::Es => "cambios", Locale::En => "changelog" });
msg!(changelog_running_version(version: &str) {
    Locale::Es => "Esta instancia ejecuta la version {version}. Estas notas son las de ese binario, no las de la ultima publicada.",
    Locale::En => "This instance runs version {version}. These notes are that binary's own, not the latest published ones.",
});
msg!(footer_copyright(year: &str, holder: &str) {
    Locale::Es => "© {year} {holder}",
    Locale::En => "© {year} {holder}",
});
msg!(license_heading() { Locale::Es => "licencia", Locale::En => "license" });
