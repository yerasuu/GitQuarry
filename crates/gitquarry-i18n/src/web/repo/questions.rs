//! Copy for the questions on an issue: its page, and the marks in the list and
//! the board.

use super::super::super::{Locale, msg};

msg!(heading() { Locale::Es => "Preguntas pendientes", Locale::En => "Pending questions" });
msg!(asked() { Locale::Es => "preguntó a", Locale::En => "asked" });
msg!(answered() { Locale::Es => "contestó", Locale::En => "answered" });
msg!(withdrew() { Locale::Es => "retiró la pregunta", Locale::En => "withdrew the question" });
msg!(ask_summary() { Locale::Es => "preguntar a alguien", Locale::En => "ask somebody" });
msg!(recipient_label() { Locale::Es => "a quién (usuario)", Locale::En => "whom (username)" });
msg!(question_label() { Locale::Es => "pregunta", Locale::En => "question" });
msg!(ask_button() { Locale::Es => "preguntar", Locale::En => "ask" });
msg!(answer_label() { Locale::Es => "respuesta", Locale::En => "answer" });
msg!(answer_button() { Locale::Es => "contestar", Locale::En => "answer" });
msg!(withdraw_button() { Locale::Es => "retirar pregunta", Locale::En => "withdraw question" });
msg!(withdraw_confirm() {
    Locale::Es => "¿Retirar esta pregunta? Quedará en el historial sin respuesta.",
    Locale::En => "Withdraw this question? It stays in the thread without an answer.",
});
msg!(reassign_summary() { Locale::Es => "pasar a otra persona", Locale::En => "pass to somebody else" });
msg!(reassign_button() { Locale::Es => "pasar pregunta", Locale::En => "pass the question on" });
msg!(no_access_badge() { Locale::Es => "sin acceso", Locale::En => "no access" });
msg!(no_access_hint() {
    Locale::Es => "La persona preguntada ya no puede ver esta tarea.",
    Locale::En => "The person asked can no longer see this task.",
});

pub fn unreadable_warning(locale: Locale, count: usize) -> String {
    match (locale, count) {
        (Locale::Es, 1) => "1 pregunta no se puede leer".to_string(),
        (Locale::Es, _) => format!("{count} preguntas no se pueden leer"),
        (Locale::En, 1) => "1 question can't be read".to_string(),
        (Locale::En, _) => format!("{count} questions can't be read"),
    }
}

/// The mark of an issue with `count` questions still open.
pub fn pending_badge(locale: Locale, count: usize) -> String {
    match (locale, count) {
        (Locale::Es, 1) => "1 pregunta pendiente".to_string(),
        (Locale::Es, _) => format!("{count} preguntas pendientes"),
        (Locale::En, 1) => "1 pending question".to_string(),
        (Locale::En, _) => format!("{count} pending questions"),
    }
}

msg!(for_you_badge() { Locale::Es => "pregunta para ti", Locale::En => "question for you" });
msg!(quick_for_me() { Locale::Es => "con preguntas para mí", Locale::En => "with questions for me" });
msg!(filter_for_me_active() {
    Locale::Es => "solo las tareas con preguntas pendientes para ti",
    Locale::En => "only tasks with pending questions for you",
});
msg!(partial_notice() {
    Locale::Es => "Hay demasiadas preguntas abiertas para mirarlas todas: pueden faltar marcas o tareas.",
    Locale::En => "There are too many open questions to look at all of them: marks or tasks may be missing.",
});

msg!(empty_text() { Locale::Es => "el texto está vacío", Locale::En => "the text is empty" });
msg!(text_too_long(max: usize) {
    Locale::Es => "el texto supera los {max} bytes",
    Locale::En => "the text is over {max} bytes",
});
msg!(invalid_text() { Locale::Es => "el texto contiene caracteres no válidos", Locale::En => "the text has invalid characters" });
msg!(invalid_recipient(username: &str) {
    Locale::Es => "no se puede preguntar a \"{username}\" en esta tarea",
    Locale::En => "\"{username}\" can't be asked on this task",
});
msg!(no_longer_open() {
    Locale::Es => "la pregunta ha cambiado o ya no está abierta",
    Locale::En => "the question has changed or is no longer open",
});
msg!(too_many() {
    Locale::Es => "esta tarea no admite más preguntas",
    Locale::En => "this task can't take more questions",
});
