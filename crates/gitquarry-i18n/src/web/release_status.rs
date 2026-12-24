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
msg!(state_conflict() { Locale::Es => "conflicto", Locale::En => "conflict" });
msg!(state_tag_not_synced() { Locale::Es => "tag sin sincronizar", Locale::En => "tag not synced" });
msg!(state_immutable() { Locale::Es => "inmutable", Locale::En => "immutable" });
msg!(linked_mirrors() { Locale::Es => "mirrors enlazados", Locale::En => "linked mirrors" });
msg!(reason_tag_not_synced() {
    Locale::Es => "el tag no está sincronizado en los dos lados",
    Locale::En => "the tag is not in sync on both sides",
});
msg!(reason_no_push() {
    Locale::Es => "la dirección del mirror no permite escribir en el remoto",
    Locale::En => "the mirror's direction does not push",
});
msg!(reason_no_pull() {
    Locale::Es => "la dirección del mirror no permite escribir en este repo",
    Locale::En => "the mirror's direction does not pull",
});
msg!(reason_deleted_remote() {
    Locale::Es => "borrado en el remoto; este mirror no lo borra aquí",
    Locale::En => "deleted on the remote; this mirror does not delete it here",
});
msg!(reason_deleted_local() {
    Locale::Es => "borrado aquí; este mirror no lo borra en el remoto",
    Locale::En => "deleted here; this mirror does not delete it on the remote",
});
msg!(reason_needs_confirm() {
    Locale::Es => "borrado en un lado; espera aprobación en la cola de borrados",
    Locale::En => "deleted on one side; it waits for approval in the deletion queue",
});
msg!(reason_cancelled() {
    Locale::Es => "borrado en un lado; alguien descartó el borrado en la cola",
    Locale::En => "deleted on one side; a user discarded the deletion in the queue",
});
msg!(reason_blocked() {
    Locale::Es => "borrado retenido en esta ejecución; el error del mirror dice por qué",
    Locale::En => "deletion held back this run; the mirror's error says why",
});
msg!(reason_hidden_draft() {
    Locale::Es => "no está en la lista del remoto, pero podría ser un borrador que el token no puede ver; no se borra aquí",
    Locale::En => "missing from the remote's list, but it may be a draft the token can't see; it is not deleted here",
});
msg!(reason_immutable() {
    Locale::Es => "el remoto lo tiene como inmutable y rechaza el cambio",
    Locale::En => "the remote holds it as immutable and refuses the change",
});
msg!(reason_text_too_large() {
    Locale::Es => "el título o las notas del remoto superan el tamaño máximo; no se importa",
    Locale::En => "the remote's title or notes are over the size limit; not imported",
});
msg!(reason_unrepresentable() {
    Locale::Es => "es un borrador o una prerelease y el remoto no admite ese estado",
    Locale::En => "it is a draft or a prerelease, which the remote can't hold",
});
msg!(reason_conflict() {
    Locale::Es => "cambió en los dos lados desde la última sincronización",
    Locale::En => "changed on both sides since the last sync",
});
msg!(reason_delete_conflict() {
    Locale::Es => "borrado en un lado y cambiado en el otro desde la última sincronización",
    Locale::En => "deleted on one side and changed on the other since the last sync",
});
msg!(reason_asset_too_large() {
    Locale::Es => "supera los 2 GiB; no se puede sincronizar",
    Locale::En => "it is over 2 GiB and can't be synced",
});
msg!(reason_too_many() {
    Locale::Es => "el release del remoto ya tiene 1000 assets, el máximo",
    Locale::En => "the remote's release already holds 1000 assets, the most it takes",
});
msg!(reason_invalid_name() {
    Locale::Es => "su nombre no es un nombre de archivo válido",
    Locale::En => "its name is not a valid file name",
});
msg!(reason_over_quota() {
    Locale::Es => "importarlo superaría la cuota de almacenamiento del propietario",
    Locale::En => "importing it would exceed the owner's storage quota",
});
msg!(reason_deferred() {
    Locale::Es => "se agotó el cupo de transferencia de esta pasada; sigue en la próxima",
    Locale::En => "this pass's transfer budget ran out; the next pass takes it up",
});
msg!(reason_signature() {
    Locale::Es => "la copia de esta firma en el remoto cambió o se borró; las firmas solo se envían, nunca se importan",
    Locale::En => "the remote's copy of this signature changed or was deleted; signatures are only pushed, never imported",
});
msg!(reason_name_taken() {
    Locale::Es => "tiene el nombre de un archivo de código fuente que genera este servidor; no se importa",
    Locale::En => "it has the name of a source archive this server generates; not imported",
});
msg!(reason_no_binary_assets() {
    Locale::Es => "los releases del remoto guardan enlaces, no archivos",
    Locale::En => "the remote's releases hold links, not files",
});
