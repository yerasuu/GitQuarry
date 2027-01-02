//! The permissions of the token form, and where they are held.

use super::super::super::{Locale, msg};

/// What the permission `name` lets a token do, in one sentence; the name alone
/// for one this catalogue doesn't know.
pub fn sentence(locale: Locale, name: &str) -> String {
    match (locale, name) {
        (Locale::Es, "contents:read") => "Lee el repositorio, su código, historial y búsqueda.",
        (Locale::En, "contents:read") => "Reads the repo, its code, history and search.",
        (Locale::Es, "contents:write") => "Además, hace commits, salvo en la rama por defecto y las protegidas.",
        (Locale::En, "contents:write") => "Also commits, except to the default branch and protected ones.",
        (Locale::Es, "refs:write") => "Crea y borra ramas y etiquetas.",
        (Locale::En, "refs:write") => "Creates and deletes branches and tags.",
        (Locale::Es, "merge_requests:read") => "Lee las merge requests.",
        (Locale::En, "merge_requests:read") => "Reads merge requests.",
        (Locale::Es, "merge_requests:write") => "Además, las abre, edita, comenta y revisa. No fusiona.",
        (Locale::En, "merge_requests:write") => "Also opens, edits, comments on and reviews them. Never merges.",
        (Locale::Es, "merge:write") => "Fusiona merge requests.",
        (Locale::En, "merge:write") => "Merges merge requests.",
        (Locale::Es, "releases:read") => "Ve y descarga las releases.",
        (Locale::En, "releases:read") => "Sees and downloads releases.",
        (Locale::Es, "releases:write") => "Además, las publica y borra.",
        (Locale::En, "releases:write") => "Also publishes and deletes them.",
        (Locale::Es, "issues:read") => "Lee tareas, tablero e hitos.",
        (Locale::En, "issues:read") => "Reads issues, the board and milestones.",
        (Locale::Es, "issues:write") => "Además, crea, edita, comenta y mueve tareas.",
        (Locale::En, "issues:write") => "Also creates, edits, comments on and moves issues.",
        (Locale::Es, "confidential_issues:read") => {
            "Junto con issues, ve las tareas confidenciales: todas si eres developer o más y el token puede escribir en el repositorio; si no, solo las que abriste o tienes asignadas. gq mcp rechaza un token que lo tenga."
        }
        (Locale::En, "confidential_issues:read") => {
            "Together with issues, sees confidential issues: all of them if you are a developer or more and the token has write access to the repo; otherwise only those you opened or are assigned to. gq mcp refuses a token that has it."
        }
        (Locale::Es, "confidential_issues:write") => "Además, con issues:write, las crea, cambia y comenta, y marca o desmarca una tarea como confidencial.",
        (Locale::En, "confidential_issues:write") => "Also, with issues:write, creates, changes and comments on them, and marks an issue as confidential or takes the mark off.",
        (Locale::Es, "fork:write") => "Bifurca los repositorios a los que llega.",
        (Locale::En, "fork:write") => "Forks the repos it reaches.",
        (Locale::Es, "settings:write") => "Cambia la descripción, hace privado y archiva el repositorio.",
        (Locale::En, "settings:write") => "Changes the description, makes the repo private and archives it.",
        (Locale::Es, "rules:write") => {
            "Cambia rama por defecto, temas, plantilla, LFS, protecciones, firmas y revisores. Cambiar la rama por defecto y quitar o relajar lo que limita los push y las fusiones exige tope de propietario y ser dueño del repositorio o de su grupo."
        }
        (Locale::En, "rules:write") => {
            "Changes the default branch, topics, template, LFS, protections, signatures and reviewers. Changing the default branch and taking off or loosening what limits pushes and merges needs an owner ceiling and owning the repo or its group."
        }
        (Locale::Es, "tracker_settings:write") => {
            "Cambia etiquetas, estados, prioridades, tipos y columnas; también puede quitarlos. Los estados, prioridades y tipos exigen además issues:write y confidential_issues:write."
        },
        (Locale::En, "tracker_settings:write") => {
            "Changes labels, states, priorities, kinds and columns; can remove them too. States, priorities and kinds also need issues:write and confidential_issues:write."
        },
        (Locale::Es, "webhooks:read") => "Ve los webhooks: de cada destino solo el servidor, nunca el secreto.",
        (Locale::En, "webhooks:read") => "Sees webhooks: of each destination only the host, never the secret.",
        (Locale::Es, "webhooks:write") => "Además, los borra. Crearlos y cambiarlos se hace solo en la web.",
        (Locale::En, "webhooks:write") => "Also deletes them. Creating and changing them is done on the web only.",
        (Locale::Es, "members:read") => "Ve a quién se ha dado acceso al repositorio.",
        (Locale::En, "members:read") => "Sees who was given access to the repo.",
        (Locale::Es, "members:write") => "Además, da, cambia y quita acceso hasta developer. Los maintainer y owner se cambian solo en la web.",
        (Locale::En, "members:write") => "Also gives, changes and takes away access up to developer. Maintainers and owners are changed on the web only.",
        (Locale::Es, "repo:create") => "Crea repositorios vacíos. No lee ni cambia ninguno.",
        (Locale::En, "repo:create") => "Creates empty repos. Reads and changes none.",
        (Locale::Es, "packages:read") => "Descarga paquetes de los espacios que elijas.",
        (Locale::En, "packages:read") => "Downloads packages of the namespaces you choose.",
        (Locale::Es, "packages:write") => "Además, publica y borra paquetes.",
        (Locale::En, "packages:write") => "Also publishes and deletes packages.",
        (Locale::Es, "profile:read") => "Lee tu perfil.",
        (Locale::En, "profile:read") => "Reads your profile.",
        (Locale::Es, "profile:write") => "Además, cambia tus preferencias.",
        (Locale::En, "profile:write") => "Also changes your preferences.",
        (Locale::Es, "tokens:read") => "Lista tus tokens, nunca su secreto.",
        (Locale::En, "tokens:read") => "Lists your tokens, never a secret.",
        (Locale::Es, "tokens:write") => "Además, edita, renueva y revoca tus tokens, hasta donde él mismo llega.",
        (Locale::En, "tokens:write") => "Also edits, renews and revokes your tokens, as far as it reaches itself.",
        (Locale::Es, "groups:read") => "Ve tus grupos.",
        (Locale::En, "groups:read") => "Sees your groups.",
        (Locale::Es, "groups:write") => {
            "Además, cambia subgrupos, descripción y miembros: un miembro nuevo llega a los repositorios del grupo."
        }
        (Locale::En, "groups:write") => {
            "Also changes subgroups, description and members: a new member reaches the group's repos."
        }
        (Locale::Es, "admin_users:read") => "Lee todos los usuarios de la instancia.",
        (Locale::En, "admin_users:read") => "Reads every user of the instance.",
        (Locale::Es, "admin_users:write") => "Además, crea, cambia y borra usuarios.",
        (Locale::En, "admin_users:write") => "Also creates, changes and deletes users.",
        (Locale::Es, "admin_groups:read") => "Lee todos los grupos de la instancia.",
        (Locale::En, "admin_groups:read") => "Reads every group of the instance.",
        (Locale::Es, "admin_groups:write") => "Además, crea, cambia y borra grupos.",
        (Locale::En, "admin_groups:write") => "Also creates, changes and deletes groups.",
        (Locale::Es, "admin_tokens:read") => "Lee los tokens de todos.",
        (Locale::En, "admin_tokens:read") => "Reads everybody's tokens.",
        (Locale::Es, "admin_tokens:write") => "Además, los reduce y revoca.",
        (Locale::En, "admin_tokens:write") => "Also narrows and revokes them.",
        (Locale::Es, "admin_audit:read") => "Lee la auditoría de la instancia.",
        (Locale::En, "admin_audit:read") => "Reads the instance audit log.",
        (_, other) => other,
    }
    .to_string()
}

msg!(permissions_label() {
    Locale::Es => "permisos",
    Locale::En => "permissions",
});
msg!(permissions_hint() {
    Locale::Es => "Elige solo lo que vaya a usar; nada viene marcado. Un token nunca da más de lo que tú puedes hacer, ni más que el acceso puesto a cada repositorio.",
    Locale::En => "Choose only what it will use; nothing comes chosen. A token never gives more than you can do, nor more than the access set on each repo.",
});
msg!(unused() {
    Locale::Es => "Ninguna petición lo usa todavía y no se puede dar a un token. Este lo conserva hasta que lo quites.",
    Locale::En => "No request uses this yet and no token can be given it. This one keeps it until you take it off.",
});
msg!(level_create() {
    Locale::Es => "crear",
    Locale::En => "create",
});
msg!(level_write() {
    Locale::Es => "lectura y escritura",
    Locale::En => "read and write",
});
msg!(risk_normal() {
    Locale::Es => "normal",
    Locale::En => "normal",
});
msg!(risk_sensitive() {
    Locale::Es => "delicado",
    Locale::En => "sensitive",
});
msg!(risk_administration() {
    Locale::Es => "administración",
    Locale::En => "administration",
});
msg!(tier_guest() {
    Locale::Es => "guest (no abre nada)",
    Locale::En => "guest (opens nothing)",
});
msg!(tier_reporter() {
    Locale::Es => "leer (reporter)",
    Locale::En => "read (reporter)",
});
msg!(tier_developer() {
    Locale::Es => "leer y escribir (developer)",
    Locale::En => "read and write (developer)",
});
msg!(tier_maintainer() {
    Locale::Es => "maintainer",
    Locale::En => "maintainer",
});
msg!(tier_owner() {
    Locale::Es => "owner",
    Locale::En => "owner",
});
msg!(access_auto() {
    Locale::Es => "lo que pidan los permisos",
    Locale::En => "what the permissions need",
});
msg!(places_label() {
    Locale::Es => "grupos y espacio personal",
    Locale::En => "groups and personal space",
});
msg!(places_hint() {
    Locale::Es => "Todos los repositorios de un grupo, subgrupos incluidos, o de tu espacio personal, hasta el nivel que elijas.",
    Locale::En => "Every repo of a group, subgroups included, or of your personal space, up to the level you choose.",
});
msg!(personal_space() {
    Locale::Es => "(tu espacio personal)",
    Locale::En => "(your personal space)",
});
msg!(future_repos() {
    Locale::Es => "Incluye los repositorios que se creen después.",
    Locale::En => "This includes repositories created later.",
});
msg!(create_in_instance() {
    Locale::Es => "en cualquier espacio de la instancia, mientras la administres",
    Locale::En => "in any namespace of the instance, while you administer it",
});
msg!(groups_in_label() {
    Locale::Es => "permisos sobre grupos",
    Locale::En => "permissions on groups",
});
msg!(groups_in_own() {
    Locale::Es => "en todos mis grupos, también los que vengan",
    Locale::En => "over all my groups, those to come included",
});
