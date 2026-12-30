//! The uses the page can start the form filled in for, as `?use=` in its URL.
//! None says where a token holds anything: that is for its owner to answer.

use super::catalogue::resource;
use super::form::{PERMISSION, PatForm};
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::auth::token_permissions::CATALOGUE;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Preset {
    Clone,
    Ci,
    Gq,
    Create,
    Agent,
    Packages,
    Review,
    Release,
}

impl Preset {
    pub(super) const ALL: [Preset; 8] = [
        Preset::Clone,
        Preset::Ci,
        Preset::Gq,
        Preset::Create,
        Preset::Agent,
        Preset::Packages,
        Preset::Review,
        Preset::Release,
    ];

    pub(super) fn as_str(self) -> &'static str {
        match self {
            Preset::Clone => "clone",
            Preset::Ci => "ci",
            Preset::Gq => "gq",
            Preset::Create => "create",
            Preset::Agent => "agent",
            Preset::Packages => "packages",
            Preset::Review => "review",
            Preset::Release => "release",
        }
    }

    pub(super) fn find(name: &str) -> Option<Preset> {
        Preset::ALL.into_iter().find(|preset| preset.as_str() == name)
    }

    /// The most its repos need; `None` for a use that needs none.
    pub(super) fn access(self) -> Option<Permission> {
        match self {
            Preset::Ci | Preset::Review => Some(Permission::Reporter),
            Preset::Clone | Preset::Gq | Preset::Release => Some(Permission::Developer),
            Preset::Create | Preset::Agent | Preset::Packages => None,
        }
    }

    /// The permissions of its API token, or none for a git one. `gq mcp`
    /// refuses a sensitive one or one over an account, so the one for `gq` has
    /// none of those.
    fn permissions(self) -> &'static [&'static str] {
        match self {
            Preset::Clone | Preset::Ci => &[],
            Preset::Gq => &["contents:write", "merge_requests:write", "issues:write"],
            Preset::Create => &["repo:create"],
            Preset::Agent => &["repo:create", "contents:write", "issues:write"],
            Preset::Packages => &["packages:write"],
            Preset::Review => &["contents:read", "merge_requests:write"],
            Preset::Release => &["contents:read", "releases:write"],
        }
    }

    pub(super) fn form(self) -> PatForm {
        let permissions = self.permissions();
        let mut form = PatForm::default();
        form.set_kind(!permissions.is_empty());
        for entry in CATALOGUE.iter().filter(|entry| permissions.contains(&entry.name)) {
            form.set(PERMISSION, resource(entry), entry.name);
        }
        if self == Preset::Agent {
            form.set_adds_created();
        }
        form
    }
}
