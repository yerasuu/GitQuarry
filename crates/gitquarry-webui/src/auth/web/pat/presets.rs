//! The uses the page can start the form filled in for, as `?use=` in its URL.
//! None says where a token holds anything: that is for its owner to answer.

use super::catalogue::resource;
use super::form::{PERMISSION, PatForm};
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::auth::token_permissions::{CATALOGUE, TokenUse, USES};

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

    /// What it stands for, which `gitquarry token create --use` shares.
    fn of(self) -> Option<&'static TokenUse> {
        USES.iter().find(|used| used.name == self.as_str())
    }

    /// The most its repos need; `None` for a use that needs none.
    pub(super) fn access(self) -> Option<Permission> {
        self.of().and_then(|used| used.access)
    }

    pub(super) fn form(self) -> PatForm {
        let permissions = self.of().map_or(&[][..], |used| used.permissions);
        let mut form = PatForm::default();
        form.set_kind(!permissions.is_empty());
        for entry in CATALOGUE.iter().filter(|entry| permissions.contains(&entry.name)) {
            form.set(PERMISSION, resource(entry), entry.name);
        }
        if self.of().is_some_and(|used| used.adds_created) {
            form.set_adds_created();
        }
        form
    }
}
