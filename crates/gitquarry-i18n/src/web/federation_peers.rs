//! `/_peers`, rendered by `gitquarry-federation`, and the refusals its
//! actions can answer with.

use super::super::{Locale, msg};

msg!(stored_under() { Locale::Es => "se guardan en", Locale::En => "stored under" });
msg!(unreadable() {
    Locale::Es => "ahora mismo no se pueden leer las instancias enlazadas, inténtalo más tarde.",
    Locale::En => "the linked instances can't be read right now, try again later.",
});
msg!(module_of_another_release() {
    Locale::Es => "el módulo de federación y el servidor son de versiones distintas, así que no se ha mostrado ni cambiado nada. Instala la misma versión de los dos y reinícialos.",
    Locale::En => "the federation module and the server are of different releases, so nothing was shown or changed. Install the same release of both and restart them.",
});
msg!(change_saved() { Locale::Es => "el cambio se ha guardado.", Locale::En => "the change was saved." });
msg!(name_header() { Locale::Es => "nombre", Locale::En => "name" });
msg!(web_url_header() { Locale::Es => "url web", Locale::En => "web url" });
msg!(git_url_header() { Locale::Es => "url git", Locale::En => "git url" });
msg!(linked_header() { Locale::Es => "enlazada", Locale::En => "linked" });
msg!(access_level() { Locale::Es => "nivel de acceso", Locale::En => "access level" });
msg!(rate_limit_header() {
    Locale::Es => "peticiones públicas por ventana",
    Locale::En => "public requests per window",
});
msg!(ban_header() { Locale::Es => "veto", Locale::En => "ban" });
msg!(sister_header() { Locale::Es => "hermana", Locale::En => "sister" });
msg!(browse_only() { Locale::Es => "solo explorar", Locale::En => "browse-only" });
msg!(browse_and_fork() { Locale::Es => "explorar + fork", Locale::En => "browse + fork" });
msg!(full_access() {
    Locale::Es => "completo (explorar + fork + PR por proxy)",
    Locale::En => "full (browse + fork + PR-proxy)",
});
msg!(set_button() { Locale::Es => "fijar", Locale::En => "set" });
msg!(default_placeholder() { Locale::Es => "por defecto", Locale::En => "default" });
msg!(banned_because(reason: &str) { Locale::Es => "vetada: {reason}", Locale::En => "banned: {reason}" });
msg!(unban_button() { Locale::Es => "levantar veto", Locale::En => "unban" });
msg!(ban_overridden_note() {
    Locale::Es => "veto levantado aquí, así que los vetos de las hermanas se ignoran hasta que se vuelva a enlazar",
    Locale::En => "unbanned here, so sisters' bans for it are ignored until it is linked anew",
});
msg!(ban_reason_label() { Locale::Es => "motivo del veto", Locale::En => "ban reason" });
msg!(ban_reason_placeholder() { Locale::Es => "motivo (obligatorio)", Locale::En => "reason (required)" });
msg!(ban_button() { Locale::Es => "vetar", Locale::En => "ban" });
msg!(sister_unavailable() { Locale::Es => "n/d (autoenlazada)", Locale::En => "n/a (auto-linked)" });
msg!(sisters() { Locale::Es => "hermanas", Locale::En => "sisters" });
msg!(end_sister_button() { Locale::Es => "terminar la hermandad", Locale::En => "end sister status" });
msg!(awaiting_other_side() {
    Locale::Es => "solicitada, a la espera de la otra parte",
    Locale::En => "requested, awaiting other side",
});
msg!(withdraw_button() { Locale::Es => "retirar", Locale::En => "withdraw" });
msg!(request_sister_button() { Locale::Es => "solicitar hermandad", Locale::En => "request sister status" });
msg!(delete_button() { Locale::Es => "eliminar", Locale::En => "delete" });
msg!(none_linked() { Locale::Es => "aún no hay instancias enlazadas.", Locale::En => "no linked instances yet." });
msg!(stub_ban_overridden() {
    Locale::Es => "sin enlazar: veto levantado aquí, así que los vetos de las hermanas se ignoran hasta que se elimine",
    Locale::En => "not linked: unbanned here, so sisters' bans for it are ignored until it is deleted",
});
msg!(stub_ban_lifted() {
    Locale::Es => "sin enlazar: resto de un veto que una hermana levantó",
    Locale::En => "not linked: left by a ban a sister lifted",
});
msg!(add_heading() { Locale::Es => "añadir un par", Locale::En => "add a peer" });
msg!(web_base_url_field() { Locale::Es => "url web base", Locale::En => "web base url" });
msg!(git_base_url_field() { Locale::Es => "url git base", Locale::En => "git base url" });
msg!(link_button() { Locale::Es => "enlazar", Locale::En => "link" });

msg!(already_exists(name: &str) {
    Locale::Es => "ya existe un par llamado '{name}'",
    Locale::En => "a peer named '{name}' already exists",
});
msg!(invalid_access_level(level: &str) {
    Locale::Es => "nivel de acceso no válido: {level}",
    Locale::En => "invalid access level: {level}",
});
msg!(invalid_rate_limit(value: &str) {
    Locale::Es => "límite de peticiones no válido: {value}",
    Locale::En => "invalid rate limit: {value}",
});
msg!(not_banned(name: &str) {
    Locale::Es => "'{name}' no está vetada ahora mismo",
    Locale::En => "'{name}' isn't currently banned",
});
msg!(sister_needs_own_urls(name: &str) {
    Locale::Es => "hermandad solicitada aquí: esta instancia no tiene configurados own_web_base_url/own_git_base_url y no puede identificarse ante '{name}'; configura ambos para completar el saludo",
    Locale::En => "sister requested locally — this instance has no own_web_base_url/own_git_base_url configured, so it can't identify itself to '{name}'; set both to complete the handshake",
});
msg!(sister_awaiting(name: &str) {
    Locale::Es => "hermandad solicitada: falta que '{name}' la solicite también para confirmarla",
    Locale::En => "sister requested — waiting for '{name}' to request sister status back before this confirms",
});
msg!(sister_not_confirmed(why: &str) {
    Locale::Es => "hermandad solicitada aquí, pero sin confirmar: {why}",
    Locale::En => "sister requested locally, but not confirmed: {why}",
});

msg!(linking_failed() {
    Locale::Es => "no se ha podido enlazar el par, inténtalo más tarde",
    Locale::En => "linking the peer failed, try again later",
});
msg!(unlinking_failed() {
    Locale::Es => "no se ha podido desenlazar el par, inténtalo más tarde",
    Locale::En => "unlinking the peer failed, try again later",
});
msg!(access_level_failed() {
    Locale::Es => "no se ha podido cambiar el nivel de acceso, inténtalo más tarde",
    Locale::En => "changing the access level failed, try again later",
});
msg!(banning_failed() {
    Locale::Es => "no se ha podido vetar el par, inténtalo más tarde",
    Locale::En => "banning the peer failed, try again later",
});
msg!(unbanning_failed() {
    Locale::Es => "no se ha podido levantar el veto, inténtalo más tarde",
    Locale::En => "unbanning the peer failed, try again later",
});
msg!(rate_limit_failed() {
    Locale::Es => "no se ha podido fijar el límite de peticiones, inténtalo más tarde",
    Locale::En => "setting the rate limit failed, try again later",
});
msg!(sister_request_failed() {
    Locale::Es => "no se ha podido solicitar la hermandad, inténtalo más tarde",
    Locale::En => "requesting sister status failed, try again later",
});
msg!(handshake_save_failed(name: &str) {
    Locale::Es => "'{name}' ha confirmado el saludo, pero no se ha podido guardar aquí, inténtalo más tarde",
    Locale::En => "the handshake was confirmed by '{name}', but saving it here failed, try again later",
});
msg!(handshake_call_failed(name: &str) {
    Locale::Es => "ha fallado la llamada de saludo a '{name}', inténtalo más tarde",
    Locale::En => "the handshake call to '{name}' failed, try again later",
});
msg!(ending_sister_failed() {
    Locale::Es => "no se ha podido terminar la hermandad, inténtalo más tarde",
    Locale::En => "ending the sister status failed, try again later",
});

msg!(ban_needs_reason() { Locale::Es => "un veto necesita un motivo", Locale::En => "a ban needs a reason" });
msg!(ban_reason_too_long(max: usize) {
    Locale::Es => "el motivo de un veto admite como mucho {max} caracteres",
    Locale::En => "a ban reason is at most {max} characters",
});
msg!(ban_reason_control() {
    Locale::Es => "el motivo de un veto es una sola línea de texto, sin caracteres de control",
    Locale::En => "a ban reason is one line of text, without control characters",
});
msg!(insecure_url(url: &str) {
    Locale::Es => "el par usa http:// y no se admiten pares inseguros: {url} (vuelve a añadirlo con https://, o pon allow_insecure_peers = true en gitquarry-federation.toml en un laboratorio)",
    Locale::En => "peer uses http:// and insecure peers are not allowed: {url} (re-add it with https://, or set allow_insecure_peers = true in gitquarry-federation.toml for a lab)",
});
msg!(stored_url_credentials(url: &str) {
    Locale::Es => "URL del par con credenciales, lo que no se admite: {url} (elimina el par y enlázalo de nuevo sin ellas)",
    Locale::En => "peer URL with credentials in it, which is not allowed: {url} (delete the peer and link it again without them)",
});
msg!(unparsable_url(detail: &str) {
    Locale::Es => "URL de instancia no válida ({detail})",
    Locale::En => "invalid instance URL ({detail})",
});
msg!(url_length(max: usize) {
    Locale::Es => "URL de instancia vacía o demasiado larga (máximo {max})",
    Locale::En => "empty or too-long instance URL (max {max})",
});
msg!(or() { Locale::Es => "o", Locale::En => "or" });
msg!(url_scheme(expected: &str, url: &str) {
    Locale::Es => "URL de instancia no válida (se esperaba {expected}): {url}",
    Locale::En => "invalid instance URL (expected {expected}): {url}",
});
msg!(url_missing_host(url: &str) {
    Locale::Es => "URL de instancia no válida (falta el host): {url}",
    Locale::En => "invalid instance URL (missing host): {url}",
});
msg!(url_disallowed_characters(url: &str) {
    Locale::Es => "URL de instancia no válida (caracteres no permitidos): {url}",
    Locale::En => "invalid instance URL (disallowed characters): {url}",
});
msg!(url_credentials() {
    Locale::Es => "URL de instancia no válida (lleva credenciales): la URL de un par solo nombra un host",
    Locale::En => "invalid instance URL (credentials in it): a peer URL names a host only",
});
msg!(url_not_plain(url: &str) {
    Locale::Es => "URL de instancia no válida (su host o usuario no es un nombre simple): {url}",
    Locale::En => "invalid instance URL (its host or user is not a plain name): {url}",
});
msg!(git_host_mismatch(git: &str, web: &str) {
    Locale::Es => "la URL git {git} no está en el host de la URL web {web}",
    Locale::En => "git URL {git} is not on the host of web URL {web}",
});
msg!(peer_name_length(max: usize) {
    Locale::Es => "nombre de par vacío o demasiado largo (máximo {max})",
    Locale::En => "empty or too-long peer name (max {max})",
});
msg!(peer_name_control() {
    Locale::Es => "nombre de par no válido (caracteres de control)",
    Locale::En => "invalid peer name (control characters)",
});
msg!(peer_name_slash() {
    Locale::Es => "nombre de par no válido (no puede llevar '/' ni '\\\\')",
    Locale::En => "invalid peer name (can't contain '/' or '\\\\')",
});
msg!(peer_name_dots() {
    Locale::Es => "nombre de par no válido ('.' y '..' no son nombres)",
    Locale::En => "invalid peer name ('.' and '..' aren't names)",
});
msg!(peer_name_edges() {
    Locale::Es => "nombre de par no válido (debe empezar por una letra o un dígito y no terminar en espacio)",
    Locale::En => "invalid peer name (must start with a letter or a digit, and not end with a space)",
});
msg!(peer_name_charset() {
    Locale::Es => "nombre de par no válido (solo letras ASCII, dígitos, espacios, '.', '_', '-' y ':')",
    Locale::En => "invalid peer name (only ASCII letters, digits, spaces, '.', '_', '-' and ':')",
});
msg!(changed_meanwhile(name: &str) {
    Locale::Es => "'{name}' ha cambiado al mismo tiempo, inténtalo de nuevo",
    Locale::En => "'{name}' changed at the same time, try again",
});
msg!(partly_unbanned(lifted: &str, left: &str) {
    Locale::Es => "la instancia sigue vetada: el veto se ha levantado de {lifted}, pero no de '{left}'; inténtalo de nuevo",
    Locale::En => "the instance is still banned: the ban was lifted from {lifted}, but not from '{left}', try again",
});
msg!(no_reason_recorded() { Locale::Es => "sin motivo registrado", Locale::En => "no reason recorded" });
msg!(previously_banned(name: &str, reason: &str) {
    Locale::Es => "'{name}' se vetó anteriormente ({reason}); levanta antes el veto",
    Locale::En => "'{name}' was previously banned ({reason}) — unban it first",
});
msg!(instance_banned_as(url: &str, name: &str, reason: &str) {
    Locale::Es => "la instancia de {url} está vetada como '{name}' ({reason}); levanta antes el veto",
    Locale::En => "the instance at {url} was banned as '{name}' ({reason}) — unban it first",
});
msg!(instance_linked_as(url: &str, name: &str) {
    Locale::Es => "la instancia de {url} ya está enlazada como '{name}'; elimina antes '{name}' para enlazarla con otro nombre",
    Locale::En => "the instance at {url} is already linked as '{name}' — delete '{name}' first to link it under another name",
});
msg!(linked_twice(name: &str) {
    Locale::Es => "es la misma instancia que '{name}': elimina uno de los dos",
    Locale::En => "the same instance as '{name}': delete one of the two",
});
msg!(twin_banned(name: &str) {
    Locale::Es => "es la misma instancia que '{name}', cuyo veto también cubre este enlace: elimina este",
    Locale::En => "the same instance as '{name}', whose ban covers this link too: delete this one",
});
msg!(instance_check_failed(detail: &str) {
    Locale::Es => "no se ha podido comprobar la instancia: {detail}",
    Locale::En => "{detail}",
});
msg!(still_linked(name: &str) {
    Locale::Es => "no se ha podido eliminar '{name}', sigue enlazada",
    Locale::En => "couldn't delete '{name}', it is still linked",
});
msg!(banned_before_delete(name: &str) {
    Locale::Es => "'{name}' está vetada: levanta el veto antes de eliminarla o se perderá",
    Locale::En => "'{name}' is banned: unban it before deleting it, or the ban is lost",
});
msg!(banned_sister_before_delete(name: &str) {
    Locale::Es => "'{name}' está vetada: termina la hermandad, para que no se reanude la sincronización de vetos, y levanta el veto antes de eliminarla o se perderá",
    Locale::En => "'{name}' is banned: end its sister status, so that the ban sync doesn't resume, and unban it before deleting it, or the ban is lost",
});
msg!(banned_unban_first(name: &str) {
    Locale::Es => "'{name}' está vetada; levanta antes el veto",
    Locale::En => "'{name}' is banned — unban it first",
});
msg!(auto_linked_no_sister(name: &str) {
    Locale::Es => "'{name}' se enlazó automáticamente por gossip; la hermandad exige un par enlazado a mano",
    Locale::En => "'{name}' was auto-linked via gossip — sister status requires a manually-linked peer",
});
msg!(already_sister(name: &str) { Locale::Es => "'{name}' ya es hermana", Locale::En => "'{name}' is already a sister" });
msg!(address_banned_as(name: &str, banned: &str) {
    Locale::Es => "'{name}' es la instancia vetada aquí como '{banned}'; levanta antes el veto",
    Locale::En => "'{name}' is the instance banned here as '{banned}' — unban it first",
});
msg!(banned_during_handshake(name: &str) {
    Locale::Es => "'{name}' se ha vetado durante el saludo",
    Locale::En => "'{name}' was banned during the handshake",
});
msg!(changed_while_lifting(name: &str, sister: &str) {
    Locale::Es => "'{name}' ha cambiado mientras se levantaban los vetos de '{sister}', inténtalo de nuevo",
    Locale::En => "'{name}' changed while the bans of '{sister}' were being lifted, retry",
});
msg!(peer_insecure() {
    Locale::Es => "el par usa http:// y no se admiten pares inseguros",
    Locale::En => "the peer uses http:// and insecure peers are not allowed",
});
msg!(peer_url_credentials() {
    Locale::Es => "la URL del par lleva credenciales, lo que no se admite",
    Locale::En => "the peer's URL has credentials in it, which is not allowed",
});
msg!(call_invalid_url(url: &str) { Locale::Es => "URL no válida: {url}", Locale::En => "invalid URL {url}" });
msg!(call_no_host(url: &str) { Locale::Es => "la URL {url} no tiene host", Locale::En => "URL {url} has no host" });
msg!(call_no_port(url: &str) { Locale::Es => "la URL {url} no tiene puerto", Locale::En => "URL {url} has no port" });
msg!(call_resolve_timeout(host: &str) {
    Locale::Es => "se ha agotado el tiempo al resolver {host}",
    Locale::En => "resolving {host} timed out",
});
msg!(call_unresolvable(host: &str) { Locale::Es => "no se ha podido resolver {host}", Locale::En => "couldn't resolve {host}" });
msg!(call_no_address(url: &str) {
    Locale::Es => "{url} no resuelve a ninguna dirección",
    Locale::En => "{url} resolves to no address",
});
msg!(call_internal_address(url: &str, ip: &str, class: &str) {
    Locale::Es => "no se llama a {url}: resuelve a {ip}, una dirección {class} (en un laboratorio con pares internos, pon allow_insecure_peers = true en gitquarry-federation.toml)",
    Locale::En => "refusing to call {url}: it resolves to {ip}, a {class} address (set allow_insecure_peers = true in gitquarry-federation.toml for a lab whose peers are internal)",
});
msg!(call_unreachable(url: &str) { Locale::Es => "no se puede conectar con {url}", Locale::En => "couldn't reach {url}" });
msg!(call_status(url: &str, status: u16) {
    Locale::Es => "{url} ha respondido {status}",
    Locale::En => "{url} returned {status}",
});
msg!(call_too_large(url: &str, max: usize) {
    Locale::Es => "{url} ha respondido con más de {max} bytes",
    Locale::En => "{url} answered with more than {max} bytes",
});
msg!(call_too_many_repos(url: &str, max: usize) {
    Locale::Es => "{url} ha listado más de {max} repositorios",
    Locale::En => "{url} listed more than {max} repos",
});
msg!(call_too_many_bans(url: &str, max: usize) {
    Locale::Es => "{url} ha listado más de {max} baneos",
    Locale::En => "{url} listed more than {max} bans",
});
msg!(call_interrupted(url: &str) {
    Locale::Es => "no se ha podido leer la respuesta de {url}",
    Locale::En => "reading the answer from {url} failed",
});
msg!(call_malformed(url: &str) {
    Locale::Es => "{url} ha devuelto un JSON mal formado",
    Locale::En => "{url} returned malformed JSON",
});

msg!(address_unspecified() { Locale::Es => "sin especificar", Locale::En => "unspecified" });
msg!(address_loopback() { Locale::Es => "de bucle local", Locale::En => "loopback" });
msg!(address_private() { Locale::Es => "privada", Locale::En => "private" });
msg!(address_shared() { Locale::Es => "compartida (CGNAT)", Locale::En => "shared (CGNAT)" });
msg!(address_link_local() { Locale::Es => "de enlace local", Locale::En => "link-local" });
msg!(address_metadata() { Locale::Es => "de metadatos de la nube", Locale::En => "cloud metadata" });
msg!(address_multicast() { Locale::Es => "de multidifusión", Locale::En => "multicast" });
msg!(address_broadcast() { Locale::Es => "de difusión", Locale::En => "broadcast" });
msg!(address_documentation() { Locale::Es => "reservada para documentación", Locale::En => "documentation" });
msg!(address_benchmarking() { Locale::Es => "reservada para pruebas de rendimiento", Locale::En => "benchmarking" });
msg!(address_reserved() { Locale::Es => "reservada", Locale::En => "reserved" });
