//! What the create and edit forms post.

use super::catalogue::resource;
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::auth::token_permissions::{CATALOGUE, Level, Subject};
use std::collections::BTreeMap;

/// The prefix of a listed repo's access control, followed by its name.
pub(super) const REPO_ACCESS: &str = "repo_access:";
/// The same for a group or the personal namespace.
pub(super) const PLACE_ACCESS: &str = "place_access:";
/// The prefix of a resource's permission control, followed by the resource.
pub(super) const PERMISSION: &str = "permission:";
/// The prefixes of the boxes that say where `repo:create`, the permission on
/// packages and the one on groups are held, followed by the place's name.
pub(super) const CREATE_AT: &str = "create_at:";
pub(super) const PACKAGES_AT: &str = "packages_at:";
pub(super) const GROUPS_AT: &str = "groups_at:";
/// The prefixes of the three controls of a path row, followed by its number.
pub(super) const PATH_KIND: &str = "path_kind:";
pub(super) const PATH_REPO: &str = "path_repo:";
pub(super) const PATH: &str = "path:";

const PREFIXES: [&str; 9] = [
    REPO_ACCESS,
    PLACE_ACCESS,
    PERMISSION,
    CREATE_AT,
    PACKAGES_AT,
    GROUPS_AT,
    PATH_KIND,
    PATH_REPO,
    PATH,
];

/// More paths than this are written in the by-hand field, since every row
/// holds the whole list of repos.
const MAX_FILLED_ROWS: usize = 8;

/// The [`PATH_KIND`] of a single file; any other value is a directory.
pub(super) const FILE: &str = "file";

/// The places of a permission held over some only.
pub(super) const LISTED: &str = "listed";
/// Over all the places its owner reaches.
pub(super) const OWN: &str = "own";
/// Creating repos in any namespace, which takes an instance admin.
pub(super) const INSTANCE: &str = "instance";

/// The access of a repo or place whose ceiling follows from the permissions.
pub(super) const AUTO: &str = "auto";

/// The values of an access control that set a ceiling.
pub(super) const TIERS: [(&str, Permission); 5] = [
    ("guest", Permission::Guest),
    ("read", Permission::Reporter),
    ("write", Permission::Developer),
    ("maintainer", Permission::Maintainer),
    ("owner", Permission::Owner),
];

pub(super) fn tier_value(tier: Permission) -> &'static str {
    TIERS
        .iter()
        .find(|(_, known)| *known == tier)
        .map_or("", |(value, _)| value)
}

/// Where one permission is to be held.
pub(super) enum Where<'a> {
    /// Nothing was answered, which gives nothing: a token must not reach every
    /// namespace because nobody said.
    Unsaid,
    Own,
    Instance,
    /// By name; none of them when some were asked for and none ticked.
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
    /// Repos written by hand, offered only past the end of the list.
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
    /// [`OWN`], [`LISTED`] or [`INSTANCE`]; anything else is no answer.
    #[serde(default)]
    pub(super) create_in: String,
    /// [`OWN`] or [`LISTED`].
    #[serde(default)]
    pub(super) packages_in: String,
    /// [`OWN`] or [`LISTED`].
    #[serde(default)]
    pub(super) groups_in: String,
    /// Ticked for a token that may name the repos it creates.
    #[serde(default)]
    adds_created: String,
    /// What its owner confirms who they are with, see
    /// [`crate::auth::web::reauth::confirm_identity`]; never sent back in an
    /// answer.
    #[serde(default, skip_serializing)]
    pub(super) reauth: String,
    /// Ticked to take off the token what the form can't show.
    #[serde(default)]
    drop_unseen: String,
    /// The controls whose names aren't fixed, one of [`PREFIXES`] each.
    #[serde(flatten)]
    named: BTreeMap<String, String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Preview {
    /// The whole page, with the summary filled in: the button.
    Page,
    /// The summary alone, which `style/pat.js` asks for as the form changes.
    Summary,
}

/// One row of the path builder, as typed.
#[derive(Clone, Copy, Default)]
pub(super) struct PathRow<'a> {
    pub(super) kind: &'a str,
    pub(super) repo: &'a str,
    pub(super) path: &'a str,
}

impl PatForm {
    /// Drops what was posted under a name no control of the form has, and every
    /// control left alone, so that nothing else is kept with it.
    pub(super) fn forget_unknown(&mut self) {
        self.named
            .retain(|name, value| !value.is_empty() && PREFIXES.iter().any(|prefix| name.starts_with(prefix)));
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

    pub(super) fn set_kind(&mut self, api: bool) {
        self.kind = if api { "api" } else { "git" }.to_string();
    }

    /// What the control `prefix``name` says, empty for one left alone.
    pub(super) fn value(&self, prefix: &str, name: &str) -> &str {
        self.named.get(&format!("{prefix}{name}")).map_or("", String::as_str)
    }

    pub(super) fn set(&mut self, prefix: &str, name: &str, value: &str) {
        self.named.insert(format!("{prefix}{name}"), value.to_string());
    }

    /// The controls of `prefix` that say something, by name, each with what it
    /// says.
    pub(super) fn picked<'a>(&'a self, prefix: &'a str) -> impl Iterator<Item = (&'a str, &'a str)> {
        self.named
            .iter()
            .filter_map(move |(name, value)| Some((name.strip_prefix(prefix)?, value.as_str())))
            .filter(|(_, value)| !value.is_empty())
    }

    /// The permissions asked for.
    ///
    /// # Errors
    ///
    /// The posted value that is no permission of its resource.
    pub(super) fn levels(&self) -> Result<BTreeMap<Subject, Level>, String> {
        self.picked(PERMISSION)
            .map(|(name, value)| {
                CATALOGUE
                    .iter()
                    .find(|entry| entry.name == value && resource(entry) == name)
                    .map(|entry| (entry.subject, entry.level))
                    .ok_or_else(|| value.to_string())
            })
            .collect()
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

    /// Where `choice` and the boxes of `prefix` say a permission is held.
    /// Places ticked count whatever was chosen, so that they never end up as
    /// everywhere.
    pub(super) fn held_at<'a>(&'a self, choice: &str, prefix: &'a str) -> Where<'a> {
        let names: Vec<_> = self.picked(prefix).map(|(name, _)| name).collect();
        if !names.is_empty() || choice == LISTED {
            return Where::Listed(names);
        }
        match choice {
            OWN => Where::Own,
            INSTANCE => Where::Instance,
            _ => Where::Unsaid,
        }
    }

    pub(super) fn adds_created(&self) -> bool {
        !self.adds_created.is_empty()
    }

    pub(super) fn set_adds_created(&mut self) {
        self.adds_created = "1".to_string();
    }

    /// Whether no lifetime was chosen, which in the edit form keeps the
    /// expiry the token has.
    pub(super) fn leaves_lifetime(&self) -> bool {
        self.lifetime.is_empty() && self.expires_days.trim().is_empty()
    }

    /// Confines repos to `paths`, each a repo and a path in it.
    pub(super) fn confine(&mut self, paths: &[(&str, &str)]) {
        if paths.len() > MAX_FILLED_ROWS {
            let lines: Vec<_> = paths.iter().map(|(repo, path)| format!("{repo}:{path}")).collect();
            self.paths = lines.join("\n");
            return;
        }
        for (row, (repo, path)) in paths.iter().enumerate() {
            self.set(PATH_REPO, &row.to_string(), repo);
            self.set(PATH, &row.to_string(), path);
        }
    }

    pub(super) fn names_paths(&self) -> bool {
        !self.paths.trim().is_empty() || self.path_rows().next().is_some()
    }
}
