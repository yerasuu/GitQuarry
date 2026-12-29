//! A repo's "webhooks" settings section: the list, the create and edit
//! forms, the secret shown once, why a webhook is refused, and each
//! webhook's deliveries page with its redelivery.

use super::super::{Locale, msg};

msg!(heading() { Locale::Es => "webhooks", Locale::En => "webhooks" });
msg!(prose() {
    Locale::Es => "Cada webhook registra una URL externa que recibirá los eventos elegidos de este repo, firmados con su secreto. El secreto generado se muestra una sola vez, al crearlo o rotarlo: guárdalo entonces en el receptor. Solo se aceptan destinos https:// fuera de redes privadas, salvo que el operador del servidor lo permita.",
    Locale::En => "Each webhook registers an external URL that will receive the chosen events of this repo, signed with its secret. A generated secret is shown only once, when it is created or rotated: store it in the receiver then. Only https:// destinations outside private networks are accepted, unless the server operator allows otherwise.",
});
msg!(none_hint() { Locale::Es => "(sin webhooks)", Locale::En => "(no webhooks yet)" });
msg!(add_heading() { Locale::Es => "nuevo webhook", Locale::En => "new webhook" });
msg!(field_url() { Locale::Es => "URL", Locale::En => "URL" });
msg!(field_new_url() { Locale::Es => "nueva URL", Locale::En => "new URL" });
msg!(url_placeholder() {
    Locale::Es => "en blanco para conservar la actual",
    Locale::En => "blank to keep the current one",
});
msg!(current_url() { Locale::Es => "URL actual", Locale::En => "current URL" });
msg!(field_events() { Locale::Es => "eventos", Locale::En => "events" });
msg!(event_push() { Locale::Es => "push", Locale::En => "push" });
msg!(event_issue() { Locale::Es => "tareas", Locale::En => "tasks" });
msg!(event_merge_request() { Locale::Es => "merge requests", Locale::En => "merge requests" });
msg!(event_merge_request_updated() {
    Locale::Es => "commits nuevos en merge requests",
    Locale::En => "new commits on merge requests",
});
msg!(event_merge_request_comment() {
    Locale::Es => "comentarios de merge requests",
    Locale::En => "merge request comments",
});
msg!(event_merge_request_review() {
    Locale::Es => "revisiones de merge requests",
    Locale::En => "merge request reviews",
});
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
msg!(rotated_copy_left() {
    Locale::Es => "el secreto ha cambiado, pero en el bucket sigue una copia cifrada del de un webhook eliminado, y el nuevo no se puede mostrar: rótalo otra vez. `gitquarry fsck --archived-credentials --apply` borra la copia; el log del servidor dice por qué se quedó.",
    Locale::En => "the secret was replaced, but a sealed copy of a deleted webhook's is still in the bucket, and the new one can't be shown: rotate it again. `gitquarry fsck --archived-credentials --apply` purges the copy; the server log says why it stayed.",
});
msg!(removed_copy_left() {
    Locale::Es => "webhook eliminado, pero en el bucket sigue una copia cifrada de su secreto o del de otro eliminado. `gitquarry fsck --archived-credentials --apply` la borra; el log del servidor dice por qué se quedó.",
    Locale::En => "webhook removed, but a sealed copy of its secret, or of another removed one's, is still in the bucket. `gitquarry fsck --archived-credentials --apply` purges it; the server log says why it stayed.",
});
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
msg!(reason_too_many_failures() { Locale::Es => "demasiadas entregas fallidas", Locale::En => "too many failed deliveries" });
msg!(deliveries_link() { Locale::Es => "entregas", Locale::En => "deliveries" });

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

msg!(deliveries_heading(host: &str) {
    Locale::Es => "entregas del webhook de {host}",
    Locale::En => "deliveries of the webhook for {host}",
});
msg!(deliveries_prose(max: usize) {
    Locale::Es => "Las últimas {max} entregas, de la más reciente a la más antigua; las anteriores se borran. Nunca se muestran el cuerpo enviado, la firma, el secreto ni la respuesta del receptor. Una entrega fallida se reintenta a los 10 s, 1 min, 10 min, 1 h y 6 h (6 intentos en total); tras 20 entregas fallidas seguidas el webhook se desactiva. Reenviar pone en cola otra vez una entrega terminada, con el mismo id y el mismo cuerpo, firmada con el secreto actual.",
    Locale::En => "The latest {max} deliveries, newest first; older ones are deleted. The body sent, its signature, the secret and the receiver's answer are never shown. A failed delivery is retried after 10 s, 1 min, 10 min, 1 h and 6 h (6 attempts in all); after 20 failed deliveries in a row the webhook is disabled. Redeliver queues a finished delivery again, with the same id and body, signed with the current secret.",
});
msg!(back_to_webhooks() { Locale::Es => "volver a los webhooks", Locale::En => "back to webhooks" });
msg!(deliveries_none() { Locale::Es => "(sin entregas)", Locale::En => "(no deliveries yet)" });
msg!(column_time() { Locale::Es => "fecha", Locale::En => "time" });
msg!(column_event() { Locale::Es => "evento", Locale::En => "event" });
msg!(column_attempts() { Locale::Es => "intentos", Locale::En => "attempts" });
msg!(column_http_status() { Locale::Es => "código HTTP", Locale::En => "HTTP status" });
msg!(column_duration() { Locale::Es => "duración", Locale::En => "duration" });
msg!(column_error() { Locale::Es => "último error", Locale::En => "last error" });
msg!(column_next_attempt() { Locale::Es => "próximo intento", Locale::En => "next attempt" });
msg!(column_delivery_id() { Locale::Es => "id", Locale::En => "id" });
msg!(duration_ms(ms: u64) { Locale::Es => "{ms} ms", Locale::En => "{ms} ms" });
msg!(delivery_pending() { Locale::Es => "pendiente", Locale::En => "pending" });
msg!(delivery_succeeded() { Locale::Es => "entregada", Locale::En => "succeeded" });
msg!(delivery_failed() { Locale::Es => "fallida", Locale::En => "failed" });
msg!(redelivery_marker() { Locale::Es => "reenvío", Locale::En => "redelivery" });
msg!(failure_destination_refused() {
    Locale::Es => "destino rechazado por la política de webhooks del servidor",
    Locale::En => "destination refused by the server's webhook policy",
});
msg!(failure_dns() { Locale::Es => "el host no resolvió", Locale::En => "the host didn't resolve" });
msg!(failure_connect() { Locale::Es => "no se pudo conectar", Locale::En => "couldn't connect" });
msg!(failure_timeout() { Locale::Es => "se agotó el tiempo de espera", Locale::En => "timed out" });
msg!(failure_redirect() {
    Locale::Es => "respondió con una redirección, que nunca se sigue",
    Locale::En => "answered with a redirect, which is never followed",
});
msg!(failure_http_status() {
    Locale::Es => "respondió con un código fuera de 2xx",
    Locale::En => "answered with a status outside 2xx",
});
msg!(failure_request() {
    Locale::Es => "la petición falló (TLS o una respuesta rota)",
    Locale::En => "the request failed (TLS or a broken response)",
});
msg!(failure_webhook_inactive() {
    Locale::Es => "el webhook estaba desactivado",
    Locale::En => "the webhook was disabled",
});
msg!(failure_event_unsubscribed() {
    Locale::Es => "el webhook ya no estaba suscrito a este evento",
    Locale::En => "the webhook no longer subscribed to this event",
});
msg!(redeliver_button() { Locale::Es => "reenviar", Locale::En => "redeliver" });
msg!(redelivery_queued() { Locale::Es => "entrega en cola de nuevo.", Locale::En => "delivery queued again." });
msg!(redelivery_rate_limited(secs: u64) {
    Locale::Es => "este webhook se reenvió hace un momento; vuelve a intentarlo en {secs} s",
    Locale::En => "this webhook was redelivered moments ago; try again in {secs} s",
});
msg!(redelivery_pending() {
    Locale::Es => "esa entrega aún está pendiente: no hay nada que reenviar",
    Locale::En => "that delivery is still pending: there is nothing to redeliver",
});
msg!(unknown_delivery() { Locale::Es => "esa entrega no existe", Locale::En => "no such delivery" });
msg!(redelivery_failed() {
    Locale::Es => "no se pudo poner la entrega en cola; inténtalo de nuevo",
    Locale::En => "couldn't queue the delivery again; try again",
});
