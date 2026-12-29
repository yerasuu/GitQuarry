//! Server-wide settings messages: external-mirror host allowlist, OIDC config
//! validation, and the first-boot bootstrap-token gate.

use super::super::{Locale, msg};

msg!(
    /// A mirror's `remote_url` points at a host the instance doesn't allow
    /// external mirrors to target. Names the settings page rather than just
    /// refusing: the fix is an admin's, not the person who hit this.
    mirror_host_not_allowed(host: &str) {
        Locale::Es => "el host {host} no está permitido para mirrors externos — un admin tiene que agregarlo en /_settings.",
        Locale::En => "host {host} isn't allowed for external mirrors — an admin has to add it in /_settings.",
    }
);

msg!(
    /// A mirror's `remote_url` is plain `http://` to a host the instance
    /// allows over `https://` only: the token would cross the network in
    /// clear. The admin's fix is the `http://` form of the allowlist entry.
    mirror_plain_http_not_allowed(host: &str) {
        Locale::Es => "el host {host} solo está permitido por https: por http el token viajaria en claro — usa https://, o un admin puede permitirlo agregando http://{host} en /_settings.",
        Locale::En => "host {host} is only allowed over https: over http the token would travel in clear — use https://, or an admin can allow it by adding http://{host} in /_settings.",
    }
);

msg!(
    /// An edit moved a mirror's URL to another scheme, host or port while
    /// keeping the stored token, which would send that credential to the
    /// new endpoint. Shared by the domain refusal and both settings forms.
    mirror_host_changed_token_required() {
        Locale::Es => "el host cambió: escribe de nuevo el token",
        Locale::En => "the host changed: type the token again",
    }
);

msg!(
    /// Next to the token field of a mirror's edit form, so the refusal
    /// above isn't the first time the user hears of the rule.
    mirror_token_host_change_hint() {
        Locale::Es => "si cambias el host, el esquema o el puerto de la URL, escribe el token de nuevo",
        Locale::En => "changing the URL's host, scheme or port requires typing the token again",
    }
);

msg!(
    /// One entry of the instance's external-mirror host allowlist doesn't
    /// look like a host at all. Shared because both edges reject it: the
    /// settings form that stores the list, and the mirror save that
    /// matches a URL against it.
    invalid_mirror_host_pattern(host: &str) {
        Locale::Es => "host de mirror inválido: {host}. Solo nombres ASCII (letras, dígitos, `.`, `-`), con `*.` delante opcional, y `http://` delante para permitir también http sin cifrar.",
        Locale::En => "invalid mirror host: {host}. ASCII names only (letters, digits, `.`, `-`), optionally prefixed with `*.`, and with `http://` in front to also allow unencrypted http.",
    }
);

msg!(
    /// `settings::web::handler_settings_post`'s OIDC "all 4 fields or none"
    /// validation.
    oidc_fields_go_together() {
        Locale::Es => "OIDC: los 4 campos (issuer/client_id/client_secret/redirect_base_url) van juntos o ninguno",
        Locale::En => "OIDC: the 4 fields (issuer/client_id/client_secret/redirect_base_url) go together or none at all",
    }
);

msg!(
    /// `webui::bootstrap::handler_bootstrap_get` on an instance that already
    /// has a login method: the first-boot window is over, and the token
    /// can't reopen it.
    bootstrap_already_done() {
        Locale::Es => "esta instancia ya tiene un método de login configurado",
        Locale::En => "this instance already has a login method configured",
    }
);

msg!(
    /// `webui::bootstrap::handler_bootstrap_get` with a wrong or missing
    /// token — deliberately says nothing about which.
    bootstrap_token_invalid() {
        Locale::Es => "token de arranque inválido",
        Locale::En => "invalid bootstrap token",
    }
);

msg!(
    /// `settings::web::require_admin`/`repo_settings::require_repo_authority`
    /// during the first-boot window, for a request carrying no bootstrap
    /// grant: the admin pages need the link the process handed out at startup.
    bootstrap_grant_required() {
        Locale::Es => "esta instancia todavía no tiene login configurado: abre el enlace de un solo uso que el registro del servidor indica al arrancar",
        Locale::En => "this instance has no login configured yet: open the one-time link that the server's log points to at startup",
    }
);
