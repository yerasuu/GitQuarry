//! The per-release sync status of a mirror on the mirrors tab.

use super::super::{Locale, msg};

msg!(heading() { Locale::Es => "releases sincronizadas", Locale::En => "synced releases" });
msg!(none() {
    Locale::Es => "Aún no hay releases sincronizadas con este mirror.",
    Locale::En => "No releases have been synced with this mirror yet.",
});
msg!(header_tag() { Locale::Es => "tag", Locale::En => "tag" });
msg!(header_state() { Locale::Es => "estado", Locale::En => "state" });
msg!(header_error() { Locale::Es => "último error", Locale::En => "last error" });
msg!(header_retry() { Locale::Es => "próximo reintento", Locale::En => "next retry" });
msg!(state_in_sync() { Locale::Es => "sincronizada", Locale::En => "in sync" });
msg!(state_skipped() { Locale::Es => "omitida", Locale::En => "skipped" });
msg!(state_error() { Locale::Es => "error", Locale::En => "error" });
msg!(state_pending() { Locale::Es => "pendiente", Locale::En => "pending" });
msg!(retry_due() {
    Locale::Es => "en la próxima pasada",
    Locale::En => "on the next pass",
});
msg!(releases_unsupported() {
    Locale::Es => "Este proveedor no tiene API de releases: no se pueden sincronizar.",
    Locale::En => "This provider has no release API: releases cannot be synced.",
});
msg!(assets_heading() { Locale::Es => "assets pendientes de", Locale::En => "assets not in sync for" });
msg!(header_asset() { Locale::Es => "asset", Locale::En => "asset" });
msg!(assets_more() {
    Locale::Es => "Hay más assets sin sincronizar que no se muestran.",
    Locale::En => "More assets are not in sync and are not listed.",
});
