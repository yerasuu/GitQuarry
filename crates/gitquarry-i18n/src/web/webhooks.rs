//! A repo's "webhooks" settings section: the list, the create and edit
//! forms, the secret shown once, and why a webhook is refused.

use super::super::{Locale, msg};

msg!(heading() { Locale::Es => "webhooks", Locale::En => "webhooks" });
msg!(prose() {
    Locale::Es => "Cada webhook registra una URL externa que recibirá los eventos elegidos de este repo, firmados con su secreto. El secreto generado se muestra una sola vez, al crearlo o rotarlo: guárdalo entonces en el receptor. Solo se aceptan destinos https:// fuera de redes privadas, salvo que el operador del servidor lo permita.",
    Locale::En => "Each webhook registers an external URL that will receive the chosen events of this repo, signed with its secret. A generated secret is shown only once, when it is created or rotated: store it in the receiver then. Only https:// destinations outside private networks are accepted, unless the server operator allows otherwise.",
});
msg!(none_hint() { Locale::Es => "(sin webhooks)", Locale::En => "(no webhooks yet)" });
msg!(add_heading() { Locale::Es => "nuevo webhook", Locale::En => "new webhook" });
msg!(field_url() { Locale::Es => "URL", Locale::En => "URL" });
msg!(field_events() { Locale::Es => "eventos", Locale::En => "events" });
msg!(event_push() { Locale::Es => "push", Locale::En => "push" });
msg!(event_issue() { Locale::Es => "issues", Locale::En => "issues" });
msg!(event_merge_request() { Locale::Es => "merge requests", Locale::En => "merge requests" });
msg!(field_secret() { Locale::Es => "secreto", Locale::En => "secret" });
msg!(secret_placeholder() {
    Locale::Es => "en blanco para generar uno (o 16 a 128 caracteres ASCII imprimibles)",
    Locale::En => "blank to generate one (or 16 to 128 printable ASCII characters)",
});
msg!(field_active() { Locale::Es => "activo", Locale::En => "active" });
msg!(add_button() { Locale::Es => "crear", Locale::En => "create" });
msg!(save_button() { Locale::Es => "guardar", Locale::En => "save" });
msg!(rotate_button() { Locale::Es => "rotar secreto", Locale::En => "rotate secret" });
msg!(rotate_confirm(host: &str) {
    Locale::Es => "¿rotar el secreto del webhook de {host}? El receptor dejará de aceptar el anterior.",
    Locale::En => "rotate the secret of the webhook for {host}? The receiver will stop accepting the old one.",
});
msg!(delete_button() { Locale::Es => "eliminar", Locale::En => "delete" });
msg!(delete_confirm(host: &str) {
    Locale::Es => "¿eliminar el webhook de {host}?",
    Locale::En => "delete the webhook for {host}?",
});
msg!(created() { Locale::Es => "webhook creado.", Locale::En => "webhook created." });
msg!(updated() { Locale::Es => "webhook guardado.", Locale::En => "webhook saved." });
msg!(rotated() { Locale::Es => "secreto rotado.", Locale::En => "secret rotated." });
msg!(removed() { Locale::Es => "webhook eliminado.", Locale::En => "webhook removed." });
msg!(secret_reveal_warning() {
    Locale::Es => "Este es el secreto del webhook. Cópialo ahora: no se volverá a mostrar.",
    Locale::En => "This is the webhook's secret. Copy it now: it won't be shown again.",
});
msg!(column_url() { Locale::Es => "destino", Locale::En => "destination" });
msg!(column_events() { Locale::Es => "eventos", Locale::En => "events" });
msg!(column_status() { Locale::Es => "estado", Locale::En => "status" });
msg!(column_secret() { Locale::Es => "secreto", Locale::En => "secret" });
msg!(column_failures() { Locale::Es => "fallos seguidos", Locale::En => "failures in a row" });
msg!(status_active() { Locale::Es => "activo", Locale::En => "active" });
msg!(status_inactive() { Locale::Es => "inactivo", Locale::En => "inactive" });
msg!(status_disabled(reason: &str) { Locale::Es => "desactivado: {reason}", Locale::En => "disabled: {reason}" });
msg!(secret_configured() { Locale::Es => "configurado", Locale::En => "configured" });

msg!(unknown_webhook() { Locale::Es => "ese webhook no existe", Locale::En => "no such webhook" });
msg!(no_events() { Locale::Es => "un webhook necesita al menos un evento", Locale::En => "a webhook needs at least one event" });
msg!(secret_length(min: usize, max: usize) {
    Locale::Es => "el secreto debe tener de {min} a {max} bytes",
    Locale::En => "the secret must be {min} to {max} bytes long",
});
msg!(secret_characters() {
    Locale::Es => "el secreto solo admite caracteres ASCII imprimibles, sin espacios",
    Locale::En => "the secret may only hold printable ASCII characters, without spaces",
});
msg!(too_many(max: usize) {
    Locale::Es => "un repo admite como mucho {max} webhooks",
    Locale::En => "a repo can have at most {max} webhooks",
});

msg!(url_too_long(max: usize) { Locale::Es => "la URL supera los {max} bytes", Locale::En => "the URL is longer than {max} bytes" });
msg!(url_invalid_character() {
    Locale::Es => "la URL contiene un carácter de control, un espacio, un carácter no ASCII o `\\`",
    Locale::En => "the URL holds a control, whitespace, non-ASCII or `\\` character",
});
msg!(url_unsupported_scheme() { Locale::Es => "la URL debe empezar por https://", Locale::En => "the URL must start with https://" });
msg!(url_http_not_allowed() {
    Locale::Es => "este servidor no admite http://; usa https://",
    Locale::En => "http:// is not allowed on this server; use https://",
});
msg!(url_credentials() { Locale::Es => "la URL no puede llevar credenciales", Locale::En => "credentials in the URL are not accepted" });
msg!(url_fragment() { Locale::Es => "la URL no puede llevar fragmento (#...)", Locale::En => "the URL must not have a fragment (#...)" });
msg!(url_missing_host() { Locale::Es => "la URL no tiene host", Locale::En => "the URL has no host" });
msg!(url_invalid_host() {
    Locale::Es => "el host de la URL no es un nombre ni una dirección válidos",
    Locale::En => "the URL's host is not a valid name or address",
});
msg!(url_odd_ip_literal() {
    Locale::Es => "un host numérico debe ser una IPv4 en cuatro octetos o una IPv6 entre corchetes",
    Locale::En => "a numeric host must be a dotted-quad IPv4 or a bracketed IPv6 address",
});
msg!(url_invalid_port() {
    Locale::Es => "el puerto de la URL debe ser un número de 1 a 65535",
    Locale::En => "the URL's port must be a number from 1 to 65535",
});
msg!(url_lookup_failed() { Locale::Es => "el host no resuelve", Locale::En => "the host doesn't resolve" });
msg!(url_no_addresses() { Locale::Es => "el host no resuelve a ninguna dirección", Locale::En => "the host resolves to no address" });
msg!(url_forbidden(address: &str, class: &str) {
    Locale::Es => "el host resuelve a {address}, una dirección {class} a la que este servidor no entrega",
    Locale::En => "the host resolves to {address}, a {class} address this server doesn't deliver to",
});
