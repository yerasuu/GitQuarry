//! The page that approves `gq auth login --web`.

use super::super::super::{Locale, msg};

msg!(heading() { Locale::Es => "dar un token a gq", Locale::En => "give gq a token" });
msg!(intro() {
    Locale::Es => "Un ordenador ha ejecutado «gq auth login --web» y pide un token de tu cuenta. Quien lo reciba podrá hacer en tu nombre lo que apruebes aquí.",
    Locale::En => "A computer ran \"gq auth login --web\" and asks for a token of your account. Whoever gets it can do what you approve here in your name.",
});
msg!(warning() {
    Locale::Es => "Aprueba solo si acabas de ejecutar tú esa orden y tu terminal muestra este mismo código. Si te ha llegado este enlace, o alguien te pide el código de confirmación, es un intento de entrar en tu cuenta: recházalo.",
    Locale::En => "Approve only if you ran that command yourself just now and your terminal shows this same code. If somebody sent you this link, or asks you for the confirmation, they are trying to get into your account: deny it.",
});
msg!(code_label() { Locale::Es => "código", Locale::En => "code" });
msg!(device_label() { Locale::Es => "dice ser el ordenador", Locale::En => "says it is the computer" });
msg!(device_unsaid() { Locale::Es => "(no lo dice)", Locale::En => "(it doesn't say)" });
msg!(address_label() { Locale::Es => "lo pide desde la dirección", Locale::En => "asks from the address" });
msg!(age_label() { Locale::Es => "pedido", Locale::En => "asked" });
msg!(age(minutes: u64) {
    Locale::Es => "hace {minutes} min",
    Locale::En => "{minutes} min ago",
});
msg!(age_now() { Locale::Es => "hace menos de un minuto", Locale::En => "less than a minute ago" });
msg!(other_address(yours: &str) {
    Locale::Es => "No es la dirección de este navegador ({yours}). Solo es normal si has ejecutado gq en otro ordenador o por otra red.",
    Locale::En => "That isn't this browser's address ({yours}). It is only to be expected if you ran gq on another computer or over another network.",
});
msg!(confirmation_label() { Locale::Es => "confirmación que muestra tu terminal", Locale::En => "confirmation your terminal shows" });
msg!(confirmation_hint() {
    Locale::Es => "Los 4 caracteres que gq ha escrito en tu terminal. No están en el enlace, y no debe dártelos nadie.",
    Locale::En => "The 4 characters gq wrote in your terminal. They aren't in the link, and nobody should give them to you.",
});
msg!(identity_hint() {
    Locale::Es => "Siempre hace falta para dar un token.",
    Locale::En => "Always needed to give out a token.",
});
msg!(asks_identity() {
    Locale::Es => "escribe tu contraseña o un código 2FA en «confirma tu identidad» y aprueba otra vez.",
    Locale::En => "type your password or a 2FA code under \"confirm it is you\" and approve again.",
});
msg!(approve_button() { Locale::Es => "aprobar y dar el token a gq", Locale::En => "approve and give gq the token" });
msg!(deny_button() { Locale::Es => "rechazar", Locale::En => "deny" });
msg!(wrong_confirmation() {
    Locale::Es => "esa no es la confirmación que muestra tu terminal. Tras varios fallos hay que empezar de nuevo.",
    Locale::En => "that isn't the confirmation your terminal shows. After a few wrong ones you have to start again.",
});
msg!(gone() {
    Locale::Es => "esta petición de gq no existe, ha caducado o ya tiene respuesta. Ejecuta «gq auth login --web» otra vez.",
    Locale::En => "there is no such request from gq, or it has expired or been answered. Run \"gq auth login --web\" again.",
});
msg!(approved(label: &str) {
    Locale::Es => "aprobado. gq recogerá el token «{label}» en unos segundos: vuelve a tu terminal.",
    Locale::En => "approved. gq collects the token \"{label}\" in a few seconds: go back to your terminal.",
});
msg!(denied() {
    Locale::Es => "rechazado: gq no recibe ningún token. Si no lo pediste tú, no hace falta nada más.",
    Locale::En => "denied: gq gets no token. If it wasn't you who asked, there is nothing else to do.",
});
msg!(all_tokens_link() { Locale::Es => "ver todos tus tokens", Locale::En => "see all your tokens" });
