//! Who an operator command says it acted as, for the audit trail.
//!
//! CLI commands run outside the server, so unlike a web or token request
//! there is no authenticated principal to name. The convention: an explicit
//! `GITQUARRY_ACTOR` (the same variable the pre-receive hook passes down —
//! a deploy wrapper or script can set it to the user driving it), else
//! `operator`, the generic name for someone at the shell.

/// The audit-trail actor for an operator command: `GITQUARRY_ACTOR` if set,
/// else `"operator"`.
pub fn actor() -> String {
    std::env::var("GITQUARRY_ACTOR")
        .ok()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| "operator".to_string())
}
