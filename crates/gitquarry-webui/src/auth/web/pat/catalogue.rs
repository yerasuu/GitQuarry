//! The permission catalogue as the form sees it: one control per resource,
//! whose value is the name of the permission it gives.

use gitquarry_core::auth::token_permissions::{CATALOGUE, Entry, Risk, Subject};

/// What `entry`'s name says it is about, which names its control.
pub(super) fn resource(entry: &Entry) -> &'static str {
    entry.name.split_once(':').map_or(entry.name, |(resource, _)| resource)
}

/// The permissions of each resource, in the catalogue's order.
pub(super) fn resources() -> impl Iterator<Item = &'static [Entry]> {
    CATALOGUE.chunk_by(|a, b| a.subject == b.subject)
}

/// What bounds the permissions worth offering to the account that owns the
/// token. A token never gives more than its owner has, so this only keeps the
/// form from offering what would open nothing.
#[derive(Clone, Copy, Default)]
pub(super) struct Viewer {
    pub(super) admin: bool,
    pub(super) in_a_group: bool,
    pub(super) owns_a_group: bool,
}

impl Viewer {
    /// Every account owns its personal namespace, so only what is about the
    /// instance or about groups can be out of its reach.
    pub(super) fn reaches(self, entry: &Entry) -> bool {
        match (entry.risk, entry.subject) {
            (Risk::Administration, _) => self.admin,
            (Risk::Sensitive, Subject::Groups) => self.owns_a_group,
            (Risk::Normal, Subject::Groups) => self.in_a_group,
            _ => true,
        }
    }
}

/// Whether no request of this server asks for the permission yet, so that it
/// only starts to count when a later one does.
pub(super) fn unused(subject: Subject) -> bool {
    matches!(
        subject,
        Subject::Refs | Subject::Rules | Subject::TrackerSettings | Subject::Webhooks | Subject::Members
    )
}
