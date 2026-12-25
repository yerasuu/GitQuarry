//! `webui::remote_pulls`'s page copy — federation layer 4's live PR-proxy
//! tab. Status labels/column headers/comment copy are shared with the
//! local merge-request view via [`super::repo::merges`] directly; only the
//! proxy-specific "no access without a credential" copy lives here.

use crate::{Locale, msg};

msg!(no_pulls_or_no_access_hint() {
    Locale::Es => "(sin pull requests, o no tenes acceso para verlos)",
    Locale::En => "(no pull requests, or you don't have access to see them)",
});

msg!(
    /// `count` as the peer reports it, for records damaged in its own bucket.
    unreadable_pull_thread_warning(count: usize) {
        Locale::Es => "faltan comentarios o revisiones de este pull request: la instancia remota no puede leer {count} porque su registro esta dañado",
        Locale::En => "some comments or reviews of this pull request are missing: the peer can't read {count} because the stored record is damaged",
    }
);
msg!(
    /// `count` as the peer reports it, for records damaged in its own bucket.
    unreadable_pulls_warning(count: usize) {
        Locale::Es => "faltan pull requests en esta lista: la instancia remota no puede leer {count} porque su registro esta dañado",
        Locale::En => "some pull requests are missing from this list: the peer can't read {count} because the stored record is damaged",
    }
);

msg!(
    /// `count` as the peer reports it, plus those of its answer this server dropped.
    omitted_pulls_notice(count: usize) {
        Locale::Es => "la lista es demasiado larga: faltan {count} pull requests, que estan en la instancia remota",
        Locale::En => "this list is too long to show whole: {count} pull requests are left out and can be read on the peer",
    }
);
msg!(
    /// `count` as the peer reports it, plus those of its answer this server dropped.
    omitted_comments_notice(count: usize) {
        Locale::Es => "el hilo es demasiado largo: faltan {count} comentarios anteriores, que estan en la instancia remota",
        Locale::En => "this thread is too long to show whole: the oldest {count} comments are left out and can be read on the peer",
    }
);
msg!(
    /// As `omitted_comments_notice`. Someone's latest review may be among them.
    omitted_reviews_notice(count: usize) {
        Locale::Es => "hay demasiadas revisiones: faltan {count} revisiones anteriores, que estan en la instancia remota, y las aprobaciones y peticiones de cambios de aqui no las cuentan",
        Locale::En => "there are too many reviews to show: the oldest {count} reviews are left out and can be read on the peer, and the approvals and change requests here don't count them",
    }
);

msg!(invalid_before_param() {
    Locale::Es => "?before= no es valido",
    Locale::En => "invalid ?before=",
});

msg!(link_credential_prompt_prefix() {
    Locale::Es => "Vincula una credencial hacia esta instancia en ",
    Locale::En => "Link a credential toward this peer at ",
});
msg!(link_credential_prompt_link() { Locale::Es => "tus tokens", Locale::En => "your tokens page" });
msg!(link_credential_prompt_suffix() { Locale::Es => " para comentar aqui.", Locale::En => " to comment here." });

msg!(log_in_to_comment_hint() {
    Locale::Es => "Inicia sesion y vincula una credencial hacia esta instancia para comentar aqui.",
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
    Locale::Es => "no se pudo leer de la instancia remota, intentalo mas tarde",
    Locale::En => "couldn't read from the peer, try again later",
});

msg!(peer_address_refused() {
    Locale::Es => "la direccion de la instancia remota no esta permitida en esta instancia",
    Locale::En => "the peer's address isn't allowed on this instance",
});
