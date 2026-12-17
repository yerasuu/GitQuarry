use super::super::{Locale, msg};

msg!(repo_new_heading() { Locale::Es => "nuevo repo", Locale::En => "new repo" });

msg!(repo_new_intro() {
    Locale::Es => "Crea un repositorio vacio en tu cuenta o en un grupo. Despues puedes subirle codigo con git push.",
    Locale::En => "Creates an empty repository in your account or in a group. Then push code to it with git push.",
});

msg!(repo_new_namespace_label() { Locale::Es => "espacio de nombres", Locale::En => "namespace" });
msg!(repo_new_me_suffix() { Locale::Es => " (yo)", Locale::En => " (me)" });
msg!(repo_new_name_label() { Locale::Es => "nombre", Locale::En => "name" });
msg!(repo_new_name_placeholder() { Locale::Es => "proyecto", Locale::En => "project" });
msg!(repo_new_name_hint() {
    Locale::Es => "cualquier texto vale; la url se genera a partir de este nombre.",
    Locale::En => "any text works; the url is generated from this name."
});
msg!(repo_new_description_label() { Locale::Es => "descripción", Locale::En => "description" });
msg!(repo_new_visibility_label() { Locale::Es => "visibilidad", Locale::En => "visibility" });
msg!(repo_new_visibility_public() { Locale::Es => "público", Locale::En => "public" });
msg!(repo_new_visibility_limited() {
    Locale::Es => "limitado (solo usuarios con sesión iniciada)",
    Locale::En => "limited (logged-in users only)",
});
msg!(repo_new_visibility_private() { Locale::Es => "privado", Locale::En => "private" });
msg!(repo_new_visibility_unlisted() {
    Locale::Es => "oculto (no se lista; lo abre cualquiera con el enlace)",
    Locale::En => "unlisted (not listed; anyone with the link can open it)",
});
msg!(repo_new_visibility_unlisted_hint() {
    Locale::Es => "Oculto no es secreto: el nombre de un repo se puede adivinar, y quien lo conozca puede leerlo y clonarlo sin iniciar sesión. Solo evita que aparezca en el índice, la búsqueda, los perfiles y la federación. Para restringir la lectura, elige privado.",
    Locale::En => "Unlisted is not secret: a repo's name can be guessed, and anyone who knows it can read and clone the repo without signing in. It only keeps the repo off the index, search, profiles and federation. To restrict reading, choose private.",
});
msg!(repo_new_create_button() { Locale::Es => "crear", Locale::En => "create" });
msg!(repo_new_template_label() { Locale::Es => "plantilla", Locale::En => "template" });
msg!(repo_new_template_placeholder() {
    Locale::Es => "namespace/repo (opcional)",
    Locale::En => "namespace/repo (optional)",
});

msg!(repo_new_no_session_error() {
    Locale::Es => "no hay usuario con sesión iniciada — configura OIDC o una contraseña en /_users primero.",
    Locale::En => "no logged-in user — configure OIDC or a password in /_users first.",
});
