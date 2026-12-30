//! What the create and edit forms post, and the uses it can start filled in for.

use super::repos::RepoChoices;
use gitquarry_core::auth::entities::{ApiScope, Permission};
use std::collections::{BTreeMap, BTreeSet};

/// The prefix of a listed repo's access control, followed by its name.
pub(super) const REPO_ACCESS: &str = "repo_access:";
/// The prefixes of the three controls of a path row, followed by its number.
pub(super) const PATH_KIND: &str = "path_kind:";
pub(super) const PATH_REPO: &str = "path_repo:";
pub(super) const PATH: &str = "path:";

/// More paths than this are written in the by-hand field, since every row
/// holds the whole list of repos.
const MAX_FILLED_ROWS: usize = 8;

/// The [`PATH_KIND`] of a single file; any other value is a directory.
pub(super) const FILE: &str = "file";

/// The `create_in` or `packages_in` of a token held to some namespaces only.
pub(super) const LISTED: &str = "listed";
/// The `packages_in` of a token that reaches the packages of every namespace its
/// owner does.
pub(super) const OWN: &str = "own";

/// The namespaces a form holds a token's packages to.
pub(super) enum PackagePlaces<'a> {
    Own,
    /// By name; none of them when some were asked for and none written.
    Listed(Vec<&'a str>),
}

/// Serialized only to be kept in the browser ([`super::draft`]), so a field
/// that must not outlive its request is `skip_serializing`.
#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct PatForm {
    /// Not `action` on the wire: a control named `action` shadows the
    /// `data-async` form's own `.action` property, so `style/app.js` would
    /// post to `[object HTMLInputElement]` (see `webui::actions`).
    #[serde(rename = "pat_action")]
    pub(super) action: String,
    #[serde(default, skip_serializing)]
    pub(super) csrf: String,
    #[serde(default)]
    pub(super) uid: String,
    /// Which part of the page to answer with, without creating anything; see
    /// [`PatForm::preview`]. Its own field, since a form without JavaScript
    /// sends the hidden `pat_action` whichever button was pressed.
    #[serde(default, skip_serializing)]
    preview: String,
    #[serde(default)]
    pub(super) label: String,
    #[serde(default)]
    pub(super) scopes: String,
    /// Empty for the default, or `30`, `90`, `max`, `never` or `custom`
    /// (then `expires_days`); see `requested_lifetime`.
    #[serde(default)]
    pub(super) lifetime: String,
    #[serde(default)]
    pub(super) expires_days: String,
    /// `git` or `api`; anything else is a git token, the kind every token
    /// was before API tokens existed.
    #[serde(default)]
    kind: String,
    #[serde(default)]
    pub(super) paths: String,
    /// Where `repo:create` is held: [`LISTED`] for `create_namespaces` and
    /// nowhere else, anything else for wherever its owner may.
    #[serde(default)]
    create_in: String,
    #[serde(default)]
    pub(super) create_namespaces: String,
    /// Ticked for a token that may name the repos it creates.
    #[serde(default)]
    adds_created: String,
    /// Where a permission on packages is held: [`OWN`], or [`LISTED`] for
    /// `package_namespaces`. Anything else is no answer.
    #[serde(default)]
    packages_in: String,
    #[serde(default)]
    pub(super) package_namespaces: String,
    /// What its owner confirms who they are with, see
    /// [`crate::auth::web::reauth::confirm_identity`]; never sent back in an
    /// answer.
    #[serde(default, skip_serializing)]
    pub(super) reauth: String,
    /// Ticked to take off the token the repos the form can't show.
    #[serde(default)]
    drop_unseen: String,
    /// The controls whose names aren't fixed: a box per API scope, named
    /// after it, a [`REPO_ACCESS`] per listed repo and the path rows.
    #[serde(flatten)]
    named: BTreeMap<String, String>,
}

/// What a listed repo can be given.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Access {
    Read,
    Write,
}

impl Access {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Access::Read => "read",
            Access::Write => "write",
        }
    }

    pub(super) fn ceiling(self) -> Permission {
        match self {
            Access::Read => Permission::Reporter,
            Access::Write => Permission::Developer,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Preview {
    /// The whole page, with the summary filled in: the button.
    Page,
    /// The summary alone, which `style/pat.js` asks for as the form changes.
    Summary,
}

/// The scopes the form has a checkbox for, in its order, and the only ones it
/// reads back. An edit saves what the form shows, so it takes any other scope
/// from the token.
pub(super) const OFFERED_SCOPES: &[ApiScope] = &ApiScope::ALL;

/// One row of the path builder, as typed.
#[derive(Clone, Copy, Default)]
pub(super) struct PathRow<'a> {
    pub(super) kind: &'a str,
    pub(super) repo: &'a str,
    pub(super) path: &'a str,
}

impl PatForm {
    /// Drops what was posted under a name no control of the form has, so that
    /// nothing else is kept with it.
    pub(super) fn forget_unknown(&mut self) {
        self.named.retain(|name, _| {
            OFFERED_SCOPES.iter().any(|scope| scope.as_str() == name)
                || [REPO_ACCESS, PATH_KIND, PATH_REPO, PATH]
                    .iter()
                    .any(|prefix| name.starts_with(prefix))
        });
    }

    pub(super) fn preview(&self) -> Option<Preview> {
        match self.preview.as_str() {
            "" => None,
            "summary" => Some(Preview::Summary),
            // Any other value still means that nothing is to be created.
            _ => Some(Preview::Page),
        }
    }

    pub(super) fn is_api(&self) -> bool {
        self.kind == "api"
    }

    pub(super) fn has_scope(&self, scope: ApiScope) -> bool {
        self.named.contains_key(scope.as_str())
    }

    pub(super) fn api_scopes(&self) -> BTreeSet<ApiScope> {
        OFFERED_SCOPES
            .iter()
            .copied()
            .filter(|scope| self.has_scope(*scope))
            .collect()
    }

    /// The listed repos given some access, by name, each with the value
    /// posted for it.
    pub(super) fn picked_repos(&self) -> impl Iterator<Item = (&str, &str)> {
        self.named
            .iter()
            .filter_map(|(name, access)| Some((name.strip_prefix(REPO_ACCESS)?, access.as_str())))
            .filter(|(_, access)| !access.is_empty())
    }

    pub(super) fn access_to(&self, repo: &str) -> &str {
        self.named
            .get(&format!("{REPO_ACCESS}{repo}"))
            .map_or("", String::as_str)
    }

    /// The path rows with something in them, in the order of the form. The
    /// kind alone is nothing: it always has a value.
    pub(super) fn path_rows(&self) -> impl Iterator<Item = PathRow<'_>> {
        let mut rows = BTreeMap::<u16, PathRow<'_>>::new();
        for (name, value) in &self.named {
            // Not a row's control, or a number no form of ours has.
            let Some((control, Ok(row))) = name.split_once(':').map(|(control, row)| (control, row.parse())) else {
                continue;
            };
            let value = value.trim();
            match format!("{control}:").as_str() {
                PATH_KIND => rows.entry(row).or_default().kind = value,
                PATH_REPO => rows.entry(row).or_default().repo = value,
                PATH => rows.entry(row).or_default().path = value,
                _ => {}
            }
        }
        rows.into_values()
            .filter(|row| !row.repo.is_empty() || !row.path.is_empty())
    }

    pub(super) fn drops_unseen(&self) -> bool {
        !self.drop_unseen.is_empty()
    }

    /// The namespaces `repo:create` is held to, by name; `None` for all of its
    /// owner's. Names typed count whatever was chosen, and choosing them without
    /// typing any is an empty list: neither may end up as everywhere.
    pub(super) fn creates_only_in(&self) -> Option<Vec<&str>> {
        let names = typed_names(&self.create_namespaces);
        (self.create_in == LISTED || !names.is_empty()).then_some(names)
    }

    pub(super) fn holds_packages(&self) -> bool {
        self.has_scope(ApiScope::PackagesRead) || self.has_scope(ApiScope::PackagesWrite)
    }

    /// Where the token's packages are held, `None` until that is said: a token
    /// must not reach every namespace because nobody answered. Names typed count
    /// whatever was chosen, as in [`Self::creates_only_in`].
    pub(super) fn packages_in(&self) -> Option<PackagePlaces<'_>> {
        let names = typed_names(&self.package_namespaces);
        if self.packages_in == LISTED || !names.is_empty() {
            return Some(PackagePlaces::Listed(names));
        }
        (self.packages_in == OWN).then_some(PackagePlaces::Own)
    }

    /// Fills in where packages are held, `None` being everywhere.
    pub(super) fn hold_packages(&mut self, only_in: Option<&[String]>) {
        match only_in {
            Some(names) => {
                self.packages_in = LISTED.to_string();
                self.package_namespaces = names.join(", ");
            }
            None => self.packages_in = OWN.to_string(),
        }
    }

    pub(super) fn adds_created(&self) -> bool {
        !self.adds_created.is_empty()
    }

    /// Fills in where `repo:create` is held, `None` being everywhere, and whether
    /// the token names what it creates.
    pub(super) fn create_repos(&mut self, only_in: Option<&[String]>, adds_created: bool) {
        if let Some(names) = only_in {
            self.create_in = LISTED.to_string();
            self.create_namespaces = names.join(", ");
        }
        if adds_created {
            self.adds_created = "1".to_string();
        }
    }

    /// Whether no lifetime was chosen, which in the edit form keeps the
    /// expiry the token has.
    pub(super) fn leaves_lifetime(&self) -> bool {
        self.lifetime.is_empty() && self.expires_days.trim().is_empty()
    }

    pub(super) fn tick(&mut self, scope: ApiScope) {
        self.named.insert(scope.as_str().to_string(), "1".to_string());
    }

    /// Gives `repo` access up to `ceiling`: in the list, if it is there and
    /// offers just that, and by hand otherwise.
    pub(super) fn give(&mut self, repo: &str, ceiling: Permission, choices: &RepoChoices) {
        let offered = choices
            .listed
            .iter()
            .find(|choice| choice.name == repo)
            .and_then(|choice| {
                [Access::Read, Access::Write]
                    .into_iter()
                    .find(|access| access.ceiling() == ceiling && (choice.writable || *access == Access::Read))
            });
        match offered {
            Some(access) => {
                self.named
                    .insert(format!("{REPO_ACCESS}{repo}"), access.as_str().to_string());
            }
            None => {
                let separator = if self.scopes.is_empty() { "" } else { ", " };
                let tier = format!("{ceiling:?}").to_lowercase();
                self.scopes.push_str(&format!("{separator}{repo}:{tier}"));
            }
        }
    }

    /// Confines repos to `paths`, each a repo and a path in it.
    pub(super) fn confine(&mut self, paths: &[(&str, &str)]) {
        if paths.len() > MAX_FILLED_ROWS {
            let lines: Vec<_> = paths.iter().map(|(repo, path)| format!("{repo}:{path}")).collect();
            self.paths = lines.join("\n");
            return;
        }
        for (row, (repo, path)) in paths.iter().enumerate() {
            self.named.insert(format!("{PATH_REPO}{row}"), (*repo).to_string());
            self.named.insert(format!("{PATH}{row}"), (*path).to_string());
        }
    }

    pub(super) fn names_paths(&self) -> bool {
        !self.paths.trim().is_empty() || self.path_rows().next().is_some()
    }
}

/// The names in a field that takes several, separated by commas.
fn typed_names(field: &str) -> Vec<&str> {
    field
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .collect()
}

/// A use the page can start the form filled in for, as `?use=` in its URL.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Preset {
    Clone,
    Ci,
    Gq,
    Create,
    Packages,
}

impl Preset {
    pub(super) const ALL: [Preset; 5] = [Preset::Clone, Preset::Ci, Preset::Gq, Preset::Create, Preset::Packages];

    pub(super) fn as_str(self) -> &'static str {
        match self {
            Preset::Clone => "clone",
            Preset::Ci => "ci",
            Preset::Gq => "gq",
            Preset::Create => "create",
            Preset::Packages => "packages",
        }
    }

    pub(super) fn find(name: &str) -> Option<Preset> {
        Preset::ALL.into_iter().find(|preset| preset.as_str() == name)
    }

    /// The access its repos want; `None` for a use that needs no repo.
    pub(super) fn access(self) -> Option<Access> {
        match self {
            Preset::Ci => Some(Access::Read),
            Preset::Clone | Preset::Gq => Some(Access::Write),
            Preset::Create | Preset::Packages => None,
        }
    }

    /// The scopes of its API token, or none for a git one. `gq mcp` refuses a
    /// token with `repo:merge`, `repo:admin`, `repo:create`, `account:*` or `admin:*`, so the
    /// one for `gq` leaves them for its owner to add.
    fn scopes(self) -> &'static [ApiScope] {
        match self {
            Preset::Clone | Preset::Ci => &[],
            Preset::Gq => &[ApiScope::RepoWrite, ApiScope::TrackerWrite],
            Preset::Create => &[ApiScope::RepoCreate],
            Preset::Packages => &[ApiScope::PackagesWrite],
        }
    }

    pub(super) fn form(self) -> PatForm {
        let scopes = self.scopes();
        PatForm {
            kind: if scopes.is_empty() { "git" } else { "api" }.to_string(),
            named: scopes
                .iter()
                .map(|scope| (scope.as_str().to_string(), "1".to_string()))
                .collect(),
            ..PatForm::default()
        }
    }
}
