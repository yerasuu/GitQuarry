//! `webui::remote_pulls`'s page copy — federation layer 4's live PR-proxy
//! tab. Status labels/column headers/comment copy are shared with the
//! local merge-request view via [`super::repo::merges`] directly; only the
//! proxy-specific "no access without a credential" copy lives here.

use crate::{Locale, msg};

msg!(no_pulls_or_no_access_hint() {
    Locale::Es => "(sin pull requests, o no tenés acceso para verlos)",
    Locale::En => "(no pull requests, or you don't have access to see them)",
});

/// `count` as the peer reports it, for records damaged in its own bucket.
pub fn unreadable_pull_thread_warning(locale: Locale, count: usize) -> String {
    match (locale, count) {
        (Locale::Es, 1) => "falta un comentario o una revisión de este pull request: la instancia remota no puede leer 1 porque su registro está dañado".to_string(),
        (Locale::En, 1) => "a comment or review of this pull request is missing: the peer can't read 1 because the stored record is damaged".to_string(),
        (Locale::Es, _) => format!("faltan comentarios o revisiones de este pull request: la instancia remota no puede leer {count} porque su registro está dañado"),
        (Locale::En, _) => format!("some comments or reviews of this pull request are missing: the peer can't read {count} because the stored record is damaged"),
    }
}
/// `count` as the peer reports it, for records damaged in its own bucket.
pub fn unreadable_pulls_warning(locale: Locale, count: usize) -> String {
    match (locale, count) {
        (Locale::Es, 1) => {
            "falta un pull request en esta lista: la instancia remota no puede leer 1 porque su registro está dañado"
                .to_string()
        }
        (Locale::En, 1) => {
            "a pull request is missing from this list: the peer can't read 1 because the stored record is damaged"
                .to_string()
        }
        (Locale::Es, _) => format!(
            "faltan pull requests en esta lista: la instancia remota no puede leer {count} porque su registro está dañado"
        ),
        (Locale::En, _) => format!(
            "some pull requests are missing from this list: the peer can't read {count} because the stored record is damaged"
        ),
    }
}

/// `count` as the peer reports it, plus those of its answer this server dropped.
pub fn omitted_pulls_notice(locale: Locale, count: usize) -> String {
    match (locale, count) {
        (Locale::Es, 1) => {
            "la lista es demasiado larga: falta 1 pull request, que está en la instancia remota".to_string()
        }
        (Locale::En, 1) => {
            "this list is too long to show whole: 1 pull request is left out and can be read on the peer".to_string()
        }
        (Locale::Es, _) => {
            format!("la lista es demasiado larga: faltan {count} pull requests, que están en la instancia remota")
        }
        (Locale::En, _) => format!(
            "this list is too long to show whole: {count} pull requests are left out and can be read on the peer"
        ),
    }
}
/// `count` as the peer reports it, plus those of its answer this server dropped.
pub fn omitted_comments_notice(locale: Locale, count: usize) -> String {
    match (locale, count) {
        (Locale::Es, 1) => {
            "el hilo es demasiado largo: falta 1 comentario anterior, que está en la instancia remota".to_string()
        }
        (Locale::En, 1) => {
            "this thread is too long to show whole: the oldest comment is left out and can be read on the peer"
                .to_string()
        }
        (Locale::Es, _) => format!(
            "el hilo es demasiado largo: faltan {count} comentarios anteriores, que están en la instancia remota"
        ),
        (Locale::En, _) => format!(
            "this thread is too long to show whole: the oldest {count} comments are left out and can be read on the peer"
        ),
    }
}
/// As `omitted_comments_notice`. Someone's latest review may be among them.
pub fn omitted_reviews_notice(locale: Locale, count: usize) -> String {
    match (locale, count) {
        (Locale::Es, 1) => "hay demasiadas revisiones: falta 1 revisión anterior, que está en la instancia remota, y las aprobaciones y peticiones de cambios de aquí no la cuentan".to_string(),
        (Locale::En, 1) => "there are too many reviews to show: the oldest review is left out and can be read on the peer, and the approvals and change requests here don't count it".to_string(),
        (Locale::Es, _) => format!("hay demasiadas revisiones: faltan {count} revisiones anteriores, que están en la instancia remota, y las aprobaciones y peticiones de cambios de aquí no las cuentan"),
        (Locale::En, _) => format!("there are too many reviews to show: the oldest {count} reviews are left out and can be read on the peer, and the approvals and change requests here don't count them"),
    }
}

msg!(invalid_before_param() {
    Locale::Es => "?before= no es válido",
    Locale::En => "invalid ?before=",
});

msg!(link_credential_prompt_prefix() {
    Locale::Es => "Vincula una credencial hacia esta instancia en ",
    Locale::En => "Link a credential toward this peer at ",
});
msg!(link_credential_prompt_link() { Locale::Es => "tus tokens", Locale::En => "your tokens page" });
msg!(link_credential_prompt_suffix() { Locale::Es => " para comentar aquí.", Locale::En => " to comment here." });

msg!(link_credential_to_open_suffix() {
    Locale::Es => " para abrir merge requests aquí.",
    Locale::En => " to open merge requests here.",
});

msg!(new_merge_branches_hint() {
    Locale::Es => "Las dos ramas tienen que estar ya en la instancia remota: súbelas antes, a este repo o a tu fork en ella.",
    Locale::En => "Both branches must already be on the peer: push them there first, to this repo or to your fork of it there.",
});
msg!(
    /// The same for a repo that doesn't exist and one the token can't see.
    create_no_access() {
        Locale::Es => "la instancia remota no ha aceptado el merge request: tu credencial no permite abrirlos en ese repo o en el de origen, o no existen",
        Locale::En => "the peer didn't take the merge request: your credential can't open them on that repo or from the source repo, or there are no such repos",
    }
);
msg!(create_invalid() {
    Locale::Es => "la instancia remota ha rechazado el merge request: comprueba que las dos ramas existen allí y son distintas, que el repo origen es un fork de este, y el título; si acabas de subir una rama, vuelve a intentarlo en unos segundos",
    Locale::En => "the peer refused the merge request: check that both branches exist there and are different, that the source repo is a fork of this one, and the title; if you have just pushed a branch, try again in a few seconds",
});
msg!(create_refused(status: u16) {
    Locale::Es => "la instancia remota ha rechazado el merge request ({status})",
    Locale::En => "the peer refused the merge request ({status})",
});
msg!(
    /// For a request that may have been done without the answer getting here.
    create_unconfirmed() {
        Locale::Es => "la instancia remota no ha confirmado el merge request: mira en la lista si se ha abierto antes de volver a intentarlo",
        Locale::En => "the peer didn't confirm the merge request: check the list for it before trying again",
    }
);
msg!(create_failed() {
    Locale::Es => "no se ha podido abrir el merge request en la instancia remota, inténtalo más tarde",
    Locale::En => "opening the merge request on the peer failed, try again later",
});
msg!(create_peer_not_allowed() {
    Locale::Es => "la instancia remota no tiene permiso para recibir merge requests desde aquí",
    Locale::En => "peer isn't allowed to receive merge requests from here",
});

msg!(log_in_to_comment_hint() {
    Locale::Es => "Inicia sesión y vincula una credencial hacia esta instancia para comentar aquí.",
    Locale::En => "Log in, then link a credential toward this peer, to comment here.",
});

msg!(comment_refused(status: u16) {
    Locale::Es => "la instancia remota ha rechazado el comentario ({status})",
    Locale::En => "the peer refused the comment ({status})",
});
msg!(comment_failed() {
    Locale::Es => "no se ha podido comentar en la instancia remota, inténtalo más tarde",
    Locale::En => "commenting on the peer failed, try again later",
});
msg!(
    /// As `create_unconfirmed`.
    comment_unconfirmed() {
        Locale::Es => "la instancia remota no ha confirmado el comentario: mira si aparece en el merge request antes de volver a intentarlo",
        Locale::En => "the peer didn't confirm the comment: check the merge request for it before trying again",
    }
);

msg!(comment_peer_not_linked() {
    Locale::Es => "esa instancia no está vinculada",
    Locale::En => "no such linked peer",
});
msg!(comment_peer_banned() {
    Locale::Es => "la instancia remota está bloqueada",
    Locale::En => "peer is banned",
});
msg!(comment_peer_not_allowed() {
    Locale::Es => "la instancia remota no tiene permiso para recibir comentarios desde aquí",
    Locale::En => "peer isn't allowed to receive PR-proxy writes",
});
msg!(comment_no_credential() {
    Locale::Es => "no has vinculado ninguna credencial para esa instancia",
    Locale::En => "no linked credential for this peer",
});
msg!(comment_peer_unreadable() {
    Locale::Es => "no se puede leer la instancia vinculada, inténtalo más tarde",
    Locale::En => "the linked peer can't be read, try again later",
});

msg!(peer_unavailable() {
    Locale::Es => "no se pudo leer de la instancia remota, inténtalo más tarde",
    Locale::En => "couldn't read from the peer, try again later",
});

msg!(peer_address_refused() {
    Locale::Es => "la dirección de la instancia remota no está permitida en esta instancia",
    Locale::En => "the peer's address isn't allowed on this instance",
});
