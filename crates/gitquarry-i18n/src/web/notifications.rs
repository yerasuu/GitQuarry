//! Copy for what an account is told of issues: the header's counter, the page that
//! lists it and the choice each issue page offers.

use super::super::{Locale, msg};

msg!(title() { Locale::Es => "avisos", Locale::En => "notifications" });
pub fn unread_label(locale: Locale, count: usize, has_more: bool) -> String {
    match (locale, count, has_more) {
        (Locale::Es, _, true) => format!("avisos: más de {count} sin leer"),
        (Locale::En, _, true) => format!("notifications: more than {count} unread"),
        (Locale::Es, _, false) => format!("avisos: {count} sin leer"),
        (Locale::En, _, false) => format!("notifications: {count} unread"),
    }
}
msg!(intro(kept: usize) {
    Locale::Es => "Las tareas que te mencionan, las que te asignan, las que tienen una pregunta para ti o una respuesta a una tuya, y las que sigues cuando alguien las comenta. Se guardan las {kept} últimas.",
    Locale::En => "Issues that mention you, are assigned to you, have a question for you or an answer to one of yours, or that you follow when somebody comments on them. The latest {kept} are kept.",
});
msg!(none() { Locale::Es => "No tienes avisos", Locale::En => "You have no notifications" });
msg!(unread_badge() { Locale::Es => "sin leer", Locale::En => "unread" });
msg!(mark_read(issue: &str) { Locale::Es => "marcar como leído el aviso de {issue}", Locale::En => "mark {issue} as read" });
msg!(mark_read_button() { Locale::Es => "marcar como leído", Locale::En => "mark as read" });
msg!(mark_all_button() { Locale::Es => "marcar todo como leído", Locale::En => "mark all as read" });
msg!(reason_asked() { Locale::Es => "te han hecho una pregunta", Locale::En => "you were asked a question" });
msg!(reason_assigned() { Locale::Es => "te la han asignado", Locale::En => "assigned to you" });
msg!(reason_answered() { Locale::Es => "han contestado a tu pregunta", Locale::En => "your question was answered" });
msg!(reason_mentioned() { Locale::Es => "te han mencionado", Locale::En => "you were mentioned" });
msg!(reason_commented() { Locale::Es => "comentario nuevo", Locale::En => "new comment" });
msg!(bad_notice() { Locale::Es => "el aviso no es válido", Locale::En => "the notification is not valid" });

msg!(subscription_heading() { Locale::Es => "avisos", Locale::En => "notifications" });
msg!(state_default() {
    Locale::Es => "Te avisa si te mencionan, te la asignan, te preguntan o te contestan, y de los comentarios si es tuya o la tienes asignada.",
    Locale::En => "You are told if you are mentioned, assigned, asked or answered, and of comments if it is yours or assigned to you.",
});
msg!(state_subscribed() {
    Locale::Es => "Te avisa de cada comentario nuevo.",
    Locale::En => "You are told of every new comment.",
});
msg!(state_muted() {
    Locale::Es => "Silenciada: solo te avisa si te mencionan, te la asignan, te preguntan o te contestan.",
    Locale::En => "Muted: you are only told if you are mentioned, assigned, asked or answered.",
});
msg!(state_unavailable() {
    Locale::Es => "no se ha podido leer si la sigues",
    Locale::En => "whether you follow it couldn't be read",
});
msg!(subscribe_button() { Locale::Es => "suscribirse", Locale::En => "subscribe" });
msg!(mute_button() { Locale::Es => "silenciar", Locale::En => "mute" });
msg!(unsubscribe_button() { Locale::Es => "dejar de seguir", Locale::En => "unsubscribe" });
msg!(unmute_button() { Locale::Es => "dejar de silenciar", Locale::En => "unmute" });
msg!(too_many() {
    Locale::Es => "esta tarea no admite más suscripciones de ese tipo",
    Locale::En => "this issue takes no more subscriptions of that kind",
});
