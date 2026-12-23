//! Who an operator command says it acted as, for the audit trail.
//!
//! CLI commands run outside the server, so unlike a web or token request
//! there is no authenticated principal to name. The convention: an explicit
//! `GITQUARRY_ACTOR` (the same variable the pre-receive hook passes down —
//! a deploy wrapper or script can set it to the user driving it), else
//! `operator`, the generic name for someone at the shell.

/// As many characters as core allows bytes in a username, so any account's name
/// fits whole.
const MAX_ACTOR_CHARS: usize = 128;

/// The audit-trail actor for an operator command: `GITQUARRY_ACTOR` if set,
/// else `"operator"`. Whatever a script put in the variable comes out as one
/// short line: control characters become `?` and the rest is cut. Not refused,
/// since the command may have done its work by now and would lose the entry.
pub fn actor() -> String {
    let name = std::env::var("GITQUARRY_ACTOR").unwrap_or_default();
    let name = name.trim();
    if name.is_empty() {
        return "operator".to_string();
    }
    name.chars()
        .take(MAX_ACTOR_CHARS)
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}
