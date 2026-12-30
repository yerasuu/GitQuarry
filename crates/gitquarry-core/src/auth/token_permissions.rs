//! What an API token may do, as `subject:level` permissions: the catalogue
//! of them ([`CATALOGUE`]) and what one token holds ([`Reach`]).
//!
//! A permission only ever caps: what a request does is the lowest of its
//! token owner's live access, the token's selection (the repos it names, with
//! their ceilings) and its permissions. A git token has no permissions, and
//! its selection is all there is to it.
//!
//! Up to 0.8.0 tokens were stored with twelve of the [`ApiScope`] names. Each
//! is read as the permissions that let a token do what that name always did
//! ([`ApiGrant::translated`]), whether the record is ever rewritten or not, but
//! for `account:write`, which no longer runs its owner's groups. A
//! permission no name is translated into reaches none of those tokens, so an
//! endpoint that asks for a new one is out of reach of every token made before
//! it.

use super::entities::{ApiGrant, ApiScope, Group, Permission};
use crate::storage::uid::Uid;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

/// How much of a [`Subject`] a permission opens. `Write` implies `Read`.
///
/// Its names and those of [`Subject`], [`Within`] and [`CreateIn`] are what is
/// stored, so a released one is never renamed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Read,
    Write,
}

/// What a permission is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Subject {
    /// Code, history, diffs, code search; commits through the API.
    Contents,
    /// Making and deleting branches and tags.
    Refs,
    MergeRequests,
    /// Landing a merge request. Apart from [`Self::MergeRequests`], so a
    /// token can propose changes without landing them.
    Merge,
    Releases,
    /// Issues, board and milestones.
    Issues,
    Fork,
    /// A repo's description, visibility and archived state.
    Settings,
    /// Default branch, topics, template, LFS, protections, signatures and
    /// reviewers.
    Rules,
    /// Labels, states, priorities, kinds and board columns.
    TrackerSettings,
    Webhooks,
    Members,
    /// Making an empty repo. Where is [`Reach::create_in`]'s to say.
    RepoCreate,
    /// The packages of users' and groups' namespaces. Of which is
    /// [`Reach::packages_in`]'s to say.
    Packages,
    Profile,
    /// The owner's own tokens.
    Tokens,
    /// The groups the owner sees: their subgroups, description and members. Of
    /// which is [`Reach::is_over_group`]'s to say.
    Groups,
    AdminUsers,
    AdminGroups,
    AdminTokens,
    AdminAudit,
}

/// What a [`Subject`] is held over, which decides what a token has to
/// select for a permission on it to mean anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    /// The repos the token names.
    Repos,
    /// Users' and groups' namespaces.
    Namespaces,
    Groups,
    /// The owner's own account.
    Account,
    /// Every account, group and token there is, while the owner is an
    /// instance admin.
    Instance,
}

impl Subject {
    pub fn place(self) -> Place {
        match self {
            Subject::Contents
            | Subject::Refs
            | Subject::MergeRequests
            | Subject::Merge
            | Subject::Releases
            | Subject::Issues
            | Subject::Fork
            | Subject::Settings
            | Subject::Rules
            | Subject::TrackerSettings
            | Subject::Webhooks
            | Subject::Members => Place::Repos,
            Subject::RepoCreate | Subject::Packages => Place::Namespaces,
            Subject::Groups => Place::Groups,
            Subject::Profile | Subject::Tokens => Place::Account,
            Subject::AdminUsers | Subject::AdminGroups | Subject::AdminTokens | Subject::AdminAudit => Place::Instance,
        }
    }
}

/// How much a leaked token with a permission is worth. A token's is the
/// highest of its permissions'.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Risk {
    Normal,
    Sensitive,
    Administration,
}

/// One permission a token can hold.
#[derive(Debug, Clone, Copy)]
pub struct Entry {
    pub name: &'static str,
    pub subject: Subject,
    pub level: Level,
    /// The least the token's owner needs where the permission is used for it
    /// to do anything; `None` where no tier is involved, the owner's own
    /// account and the instance.
    pub role: Option<Permission>,
    pub risk: Risk,
    /// Whether a token can be given it. `false` while no request asks for it,
    /// or a token would gain power unseen the day one did: the change that adds
    /// the first such request turns it on. A token stored with it keeps it, and
    /// can lose it.
    pub available: bool,
}

impl Entry {
    const fn unavailable(mut self) -> Entry {
        self.available = false;
        self
    }
}

const fn entry(name: &'static str, subject: Subject, level: Level, role: Option<Permission>, risk: Risk) -> Entry {
    Entry {
        name,
        subject,
        level,
        role,
        risk,
        available: true,
    }
}

/// Every permission there is. A password, a second factor, a key, making
/// tokens, purging, instance settings and backups have none, so no token ever
/// reaches them.
pub const CATALOGUE: &[Entry] = {
    use Level::{Read, Write};
    use Permission::{Developer, Guest, Maintainer, Owner, Reporter};
    use Risk::{Administration, Normal, Sensitive};
    &[
        entry("contents:read", Subject::Contents, Read, Some(Reporter), Normal),
        entry("contents:write", Subject::Contents, Write, Some(Developer), Normal),
        entry("refs:write", Subject::Refs, Write, Some(Developer), Normal).unavailable(),
        entry(
            "merge_requests:read",
            Subject::MergeRequests,
            Read,
            Some(Reporter),
            Normal,
        ),
        entry(
            "merge_requests:write",
            Subject::MergeRequests,
            Write,
            Some(Reporter),
            Normal,
        ),
        entry("merge:write", Subject::Merge, Write, Some(Developer), Normal),
        entry("releases:read", Subject::Releases, Read, Some(Reporter), Normal),
        entry("releases:write", Subject::Releases, Write, Some(Developer), Normal),
        entry("issues:read", Subject::Issues, Read, Some(Reporter), Normal),
        entry("issues:write", Subject::Issues, Write, Some(Developer), Normal),
        entry("fork:write", Subject::Fork, Write, Some(Reporter), Normal),
        entry("settings:write", Subject::Settings, Write, Some(Maintainer), Sensitive),
        entry("rules:write", Subject::Rules, Write, Some(Maintainer), Sensitive).unavailable(),
        entry(
            "tracker_settings:write",
            Subject::TrackerSettings,
            Write,
            Some(Maintainer),
            Sensitive,
        )
        .unavailable(),
        entry("webhooks:read", Subject::Webhooks, Read, Some(Maintainer), Sensitive).unavailable(),
        entry("webhooks:write", Subject::Webhooks, Write, Some(Maintainer), Sensitive).unavailable(),
        entry("members:read", Subject::Members, Read, Some(Maintainer), Sensitive).unavailable(),
        entry("members:write", Subject::Members, Write, Some(Owner), Sensitive).unavailable(),
        entry("repo:create", Subject::RepoCreate, Write, Some(Owner), Sensitive),
        entry("packages:read", Subject::Packages, Read, Some(Reporter), Normal),
        entry("packages:write", Subject::Packages, Write, Some(Developer), Normal),
        entry("profile:read", Subject::Profile, Read, None, Normal),
        entry("profile:write", Subject::Profile, Write, None, Normal),
        entry("tokens:read", Subject::Tokens, Read, None, Normal),
        entry("tokens:write", Subject::Tokens, Write, None, Normal),
        entry("groups:read", Subject::Groups, Read, Some(Guest), Normal),
        entry("groups:write", Subject::Groups, Write, Some(Owner), Sensitive),
        entry("admin_users:read", Subject::AdminUsers, Read, None, Administration),
        entry("admin_users:write", Subject::AdminUsers, Write, None, Administration),
        entry("admin_groups:read", Subject::AdminGroups, Read, None, Administration),
        entry("admin_groups:write", Subject::AdminGroups, Write, None, Administration),
        entry("admin_tokens:read", Subject::AdminTokens, Read, None, Administration),
        entry("admin_tokens:write", Subject::AdminTokens, Write, None, Administration),
        entry("admin_audit:read", Subject::AdminAudit, Read, None, Administration),
    ]
};

/// A use a token is usually made for. None says where the token holds
/// anything: that is for whoever makes it to answer.
#[derive(Debug, Clone, Copy)]
pub struct TokenUse {
    pub name: &'static str,
    /// Names of [`CATALOGUE`]; none for a git token.
    pub permissions: &'static [&'static str],
    /// The most its repos need; `None` for a use that needs none.
    pub access: Option<Permission>,
    /// Whether it may add to itself the repos it makes.
    pub adds_created: bool,
}

const fn token_use(name: &'static str, permissions: &'static [&'static str], access: Option<Permission>) -> TokenUse {
    TokenUse {
        name,
        permissions,
        access,
        adds_created: false,
    }
}

/// The uses `/_account/pat` and `gitquarry token create --use` offer. `gq mcp`
/// refuses a sensitive permission or one over an account, so the one for `gq`
/// has none of those.
pub const USES: &[TokenUse] = {
    use Permission::{Developer, Reporter};
    &[
        token_use("clone", &[], Some(Developer)),
        token_use("ci", &[], Some(Reporter)),
        token_use(
            "gq",
            &["contents:write", "merge_requests:write", "issues:write"],
            Some(Developer),
        ),
        token_use("create", &["repo:create"], None),
        TokenUse {
            adds_created: true,
            ..token_use("agent", &["repo:create", "contents:write", "issues:write"], None)
        },
        token_use("packages", &["packages:write"], None),
        token_use("review", &["contents:read", "merge_requests:write"], Some(Reporter)),
        token_use("release", &["contents:read", "releases:write"], Some(Developer)),
    ]
};

/// What [`CATALOGUE`] calls a permission, for the audit trail; one it doesn't
/// have still gets something to go by.
pub(crate) fn permission_name(subject: Subject, level: Level) -> String {
    let entry = CATALOGUE.iter().find(|e| e.subject == subject && e.level == level);
    entry.map_or_else(|| format!("{subject:?}:{level:?}"), |entry| entry.name.to_string())
}

/// The permission `after` gives that `before` didn't have and no token can be
/// given; `None` if it gives none.
pub(crate) fn newly_unavailable(before: Option<&ApiGrant>, after: &ApiGrant) -> Option<&'static str> {
    let before = before.map(ApiGrant::translated);
    let after = after.translated();
    after.permissions.iter().find_map(|(&subject, &level)| {
        let held = before.as_ref().and_then(|grant| grant.permissions.get(&subject));
        let entries = || CATALOGUE.iter().filter(move |e| e.subject == subject);
        // A level above every entry of its subject opens what the highest one does.
        let covered = entries().any(|e| e.level >= level);
        if held >= Some(&level) || entries().any(|e| (!covered || e.level >= level) && e.available) {
            return None;
        }
        let named = entries().find(|e| e.level == level).or_else(|| entries().next());
        named.map(|e| e.name)
    })
}

/// Where [`Subject::RepoCreate`] lets a token make repos.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CreateIn {
    /// Any namespace, and only while the owner is an instance admin: what
    /// `repo:admin` always meant. Owning a group is not enough, so its owner's
    /// older tokens don't start making repos there.
    Instance,
    /// The owner's personal namespace and every group they own, by themselves or
    /// through one it is inside, those to come included. Being an instance admin
    /// adds nothing: that takes [`Self::Instance`].
    Own,
    /// Of those, the ones with these uids and the groups inside them.
    Listed(BTreeSet<Uid>),
}

impl CreateIn {
    fn covers(&self, other: &CreateIn) -> bool {
        match (self, other) {
            (CreateIn::Instance, CreateIn::Instance) | (CreateIn::Own, CreateIn::Own | CreateIn::Listed(_)) => true,
            (CreateIn::Listed(outer), CreateIn::Listed(inner)) => inner.is_subset(outer),
            (CreateIn::Instance | CreateIn::Listed(_), _) | (CreateIn::Own, CreateIn::Instance) => false,
        }
    }
}

/// Which of the groups and namespaces its owner reaches a token's permission
/// is held over.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Within {
    /// All of them, those to come included.
    Own,
    /// Those with these uids, and the groups inside them.
    Listed(BTreeSet<Uid>),
}

impl Within {
    fn covers(&self, other: &Within) -> bool {
        match (self, other) {
            (Within::Own, _) => true,
            (Within::Listed(outer), Within::Listed(inner)) => inner.is_subset(outer),
            (Within::Listed(_), Within::Own) => false,
        }
    }
}

/// All an API token is to hold but the repos it names and its path lists: the
/// fields of [`ApiGrant`] a token is stored by now, for whoever replaces them.
#[derive(Debug, Clone, Default)]
pub struct Permissions {
    pub levels: BTreeMap<Subject, Level>,
    pub create_in: Option<CreateIn>,
    pub packages_in: Option<Within>,
    pub groups: Option<Within>,
    pub adds_created: bool,
}

impl Permissions {
    /// These, with what no [`ApiScope`] says of `before`'s `repo:create` as it
    /// was, if both have it: where it makes repos, and whether it names them. For
    /// a caller that only speaks those names, whose edit would otherwise open
    /// every namespace of the owner's to a token held to some.
    #[must_use]
    pub fn keeping_creation(mut self, before: &ApiGrant) -> Self {
        let before = before.translated();
        if self.create_in == Some(CreateIn::Own)
            && matches!(before.create_in, Some(CreateIn::Own | CreateIn::Listed(_)))
        {
            self.create_in.clone_from(&before.create_in);
            self.adds_created |= before.adds_created;
        }
        self
    }

    /// These, with the permissions on groups and on packages held over what
    /// `before` listed for them, where it did: [`ApiScope`] names only say all of
    /// them, so saving those a token has would open the rest to it.
    #[must_use]
    pub fn keeping_lists(mut self, before: &ApiGrant) -> Self {
        let before = before.translated();
        let kept = |now: &mut Option<Within>, before: &Option<Within>| {
            if *now == Some(Within::Own) && matches!(before, Some(Within::Listed(_))) {
                now.clone_from(before);
            }
        };
        kept(&mut self.groups, &before.groups);
        kept(&mut self.packages_in, &before.packages_in);
        self
    }
}

impl From<Permissions> for ApiGrant {
    fn from(permissions: Permissions) -> Self {
        let Permissions {
            levels,
            create_in,
            packages_in,
            groups,
            adds_created,
        } = permissions;
        ApiGrant {
            scopes: BTreeSet::new(),
            permissions: levels,
            paths: BTreeMap::new(),
            create_in,
            packages_in,
            groups,
            adds_created,
        }
    }
}

impl From<BTreeSet<ApiScope>> for Permissions {
    /// As a stored token with these names is read ([`ApiGrant::translated`]).
    fn from(scopes: BTreeSet<ApiScope>) -> Self {
        let named = ApiGrant {
            scopes,
            ..ApiGrant::default()
        };
        let ApiGrant {
            scopes: _,
            permissions,
            paths: _,
            create_in,
            packages_in,
            groups,
            adds_created,
        } = named.translated().into_owned();
        Permissions {
            levels: permissions,
            create_in,
            packages_in,
            groups,
            adds_created,
        }
    }
}

/// What a token holds, whatever form it is stored in.
#[derive(Debug, Clone, Default)]
pub struct Reach {
    permissions: BTreeMap<Subject, Level>,
    create_in: Option<CreateIn>,
    packages_in: Option<Within>,
    groups: Option<Within>,
    adds_created: bool,
}

impl Reach {
    /// Whether it has the permission at all. Where is for the methods below to
    /// say.
    pub fn holds(&self, subject: Subject, level: Level) -> bool {
        self.permissions.get(&subject) >= Some(&level)
    }

    /// Where the token makes repos, `None` for nowhere.
    pub fn create_in(&self) -> Option<&CreateIn> {
        self.create_in
            .as_ref()
            .filter(|_| self.holds(Subject::RepoCreate, Level::Write))
    }

    /// The namespaces its permission on packages is held over, the groups inside
    /// each included; `None` for none.
    pub fn packages_in(&self) -> Option<&Within> {
        self.packages_in
            .as_ref()
            .filter(|_| self.holds(Subject::Packages, Level::Read))
    }

    /// The groups its permission on groups is held over, those inside each
    /// included; `None` for none.
    pub fn groups(&self) -> Option<&Within> {
        self.groups
            .as_ref()
            .filter(|_| self.holds(Subject::Groups, Level::Read))
    }

    /// Whether [`Self::groups`] has the last group of `chain`, which is its
    /// whole `access::ancestor_group_chain`.
    pub fn is_over_group(&self, chain: &[Group]) -> bool {
        match self.groups() {
            None => false,
            Some(Within::Own) => true,
            Some(Within::Listed(groups)) => chain.iter().any(|group| groups.contains(&group.uid)),
        }
    }

    /// Whether the token may name, by itself, the repos it made.
    pub fn adds_created(&self) -> bool {
        self.adds_created
    }
}

impl From<&ApiGrant> for Reach {
    fn from(grant: &ApiGrant) -> Self {
        let ApiGrant {
            mut permissions,
            create_in,
            packages_in,
            groups,
            adds_created,
            scopes: _,
            paths: _,
        } = grant.translated().into_owned();
        permissions.retain(|subject, _| match subject.place() {
            Place::Namespaces if *subject == Subject::RepoCreate => create_in.is_some(),
            Place::Namespaces => packages_in.is_some(),
            Place::Groups => groups.is_some(),
            Place::Repos | Place::Account | Place::Instance => true,
        });
        Reach {
            permissions,
            create_in,
            packages_in,
            groups,
            adds_created,
        }
    }
}

/// The permissions a token needs to do what `scope` always let it, without
/// the ones over groups that `account:write` had: a token with it could make
/// anyone an owner of every group its own owner runs, and so reach repos it
/// doesn't name.
fn permissions_of(scope: ApiScope) -> &'static [(Subject, Level)] {
    use Level::{Read, Write};
    match scope {
        ApiScope::RepoRead => &[
            (Subject::Contents, Read),
            (Subject::MergeRequests, Read),
            (Subject::Releases, Read),
        ],
        ApiScope::RepoWrite => &[
            (Subject::Contents, Write),
            (Subject::MergeRequests, Write),
            (Subject::Releases, Write),
            (Subject::Fork, Write),
        ],
        ApiScope::RepoMerge => &[
            (Subject::Contents, Read),
            (Subject::MergeRequests, Read),
            (Subject::Releases, Read),
            (Subject::Merge, Write),
        ],
        ApiScope::RepoAdmin => &[
            (Subject::Contents, Write),
            (Subject::MergeRequests, Write),
            (Subject::Releases, Write),
            (Subject::Fork, Write),
            (Subject::Merge, Write),
            (Subject::Settings, Write),
            (Subject::RepoCreate, Write),
        ],
        ApiScope::RepoCreate => &[(Subject::RepoCreate, Write)],
        ApiScope::TrackerRead => &[(Subject::Issues, Read)],
        ApiScope::TrackerWrite => &[(Subject::Issues, Write)],
        ApiScope::PackagesRead => &[(Subject::Packages, Read)],
        ApiScope::PackagesWrite => &[(Subject::Packages, Write)],
        ApiScope::AccountRead => &[
            (Subject::Profile, Read),
            (Subject::Tokens, Read),
            (Subject::Groups, Read),
        ],
        ApiScope::AccountWrite => &[
            (Subject::Profile, Write),
            (Subject::Tokens, Write),
            (Subject::Groups, Read),
        ],
        ApiScope::AdminRead => &[
            (Subject::AdminUsers, Read),
            (Subject::AdminGroups, Read),
            (Subject::AdminTokens, Read),
        ],
        ApiScope::AdminWrite => &[
            (Subject::AdminUsers, Write),
            (Subject::AdminGroups, Write),
            (Subject::AdminTokens, Write),
        ],
    }
}

impl ApiGrant {
    /// Whether it is stored as releases up to 0.8.0 did, by [`ApiScope`] names.
    pub fn is_older_form(&self) -> bool {
        !self.scopes.is_empty()
    }

    /// This grant by permissions, with no [`Self::scopes`]: what every token is
    /// judged by, and the form a token is written in when it is made or edited.
    /// It never holds more than the names it is translated from always gave.
    pub fn translated(&self) -> Cow<'_, ApiGrant> {
        if !self.is_older_form() {
            return Cow::Borrowed(self);
        }
        let mut translated = ApiGrant {
            paths: self.paths.clone(),
            ..ApiGrant::default()
        };
        for &scope in &self.scopes {
            translated.give(scope);
        }
        Cow::Owned(translated)
    }

    fn give(&mut self, scope: ApiScope) {
        for &(subject, level) in permissions_of(scope) {
            let held = self.permissions.entry(subject).or_insert(level);
            *held = level.max(*held);
        }
        match scope {
            ApiScope::RepoAdmin => {
                self.create_in.get_or_insert(CreateIn::Instance);
                self.adds_created = true;
            }
            // Whoever asks for both names says where, whichever comes first.
            ApiScope::RepoCreate => self.create_in = Some(CreateIn::Own),
            ApiScope::PackagesRead | ApiScope::PackagesWrite => self.packages_in = Some(Within::Own),
            ApiScope::AccountRead | ApiScope::AccountWrite => self.groups = Some(Within::Own),
            ApiScope::RepoRead
            | ApiScope::RepoWrite
            | ApiScope::RepoMerge
            | ApiScope::TrackerRead
            | ApiScope::TrackerWrite
            | ApiScope::AdminRead
            | ApiScope::AdminWrite => {}
        }
    }

    /// The fewest [`ApiScope`] names that say what it holds, for the surfaces
    /// that still speak them: one that another of them implies is left out, as
    /// is whatever no name says. `repo:create` and those on packages stand for any
    /// list of places too.
    pub fn names(&self) -> BTreeSet<ApiScope> {
        let translated = self.translated();
        let (create_in, packages_in) = (&translated.create_in, &translated.packages_in);
        let held: Vec<_> = ApiScope::ALL
            .into_iter()
            .filter(|&scope| {
                let mut named = ApiGrant::default();
                named.give(scope);
                if named.create_in.is_some() && matches!(create_in, Some(CreateIn::Own | CreateIn::Listed(_))) {
                    named.create_in.clone_from(create_in);
                }
                if named.packages_in.is_some() && packages_in.is_some() {
                    named.packages_in.clone_from(packages_in);
                }
                self.permits_all_of(&named)
            })
            .collect();
        held.iter()
            .copied()
            .filter(|&scope| !held.iter().any(|&other| other != scope && other.implies(scope)))
            .collect()
    }

    /// [`Self::names`] as one grant.
    fn named(&self) -> ApiGrant {
        let mut named = ApiGrant::default();
        for scope in self.names() {
            named.give(scope);
        }
        named
    }

    /// Every permission it holds, for a person: [`Self::names`], and then whatever
    /// they leave out, by its name in [`CATALOGUE`], so none goes unseen.
    pub fn labels(&self) -> Vec<String> {
        let named = self.named();
        let names = self.names().into_iter().map(|scope| scope.as_str().to_string());
        let held = self.translated();
        let rest = held.permissions.iter();
        let rest = rest.filter(|(subject, level)| named.permissions.get(subject) < Some(level));
        names
            .chain(rest.map(|(&subject, &level)| permission_name(subject, level)))
            .collect()
    }

    /// All it holds and where, for the audit trail.
    pub(crate) fn described(&self) -> String {
        let held = self.translated();
        let named = self.named();
        let mut parts = self.labels();
        if held.create_in != named.create_in {
            parts.push(format!("create_in={:?}", held.create_in));
        }
        if held.packages_in != named.packages_in {
            parts.push(format!("packages_in={:?}", held.packages_in));
        }
        if held.groups != named.groups {
            parts.push(format!("groups={:?}", held.groups));
        }
        if held.adds_created != named.adds_created {
            parts.push(format!("adds_created={}", held.adds_created));
        }
        parts.join(",")
    }

    /// Whether it holds every permission `inner` does, wherever `inner` holds
    /// it. Says nothing of the repos of either, nor of [`Self::paths`].
    pub(crate) fn permits_all_of(&self, inner: &ApiGrant) -> bool {
        let (outer, inner_grant) = (self.translated(), inner.translated());
        self.permits_somewhere(inner)
            && covers_place(
                outer.packages_in.as_ref(),
                inner_grant.packages_in.as_ref(),
                Within::covers,
            )
            && covers_place(outer.groups.as_ref(), inner_grant.groups.as_ref(), Within::covers)
            && covers_place(
                outer.create_in.as_ref(),
                inner_grant.create_in.as_ref(),
                CreateIn::covers,
            )
    }

    /// [`Self::permits_all_of`] but for where the ones on groups, on packages and
    /// on making repos are held, for a caller that compares those by what is inside
    /// each group.
    pub(crate) fn permits_somewhere(&self, inner: &ApiGrant) -> bool {
        let (outer, inner) = (self.translated(), inner.translated());
        let permissions = inner
            .permissions
            .iter()
            .all(|(subject, level)| outer.permissions.get(subject) >= Some(level));
        permissions && (outer.adds_created || !inner.adds_created)
    }

    /// The highest of its permissions'. One [`CATALOGUE`] doesn't have, which a
    /// later release may have stored, counts as the highest there is.
    pub fn risk(&self) -> Risk {
        let held = self.translated();
        let risks = held.permissions.iter().map(|(&subject, &level)| {
            let entries = CATALOGUE.iter().filter(|e| e.subject == subject && e.level <= level);
            entries.map(|e| e.risk).max().unwrap_or(Risk::Administration)
        });
        risks.max().unwrap_or(Risk::Normal)
    }

    /// Whether any of its permissions is over the instance.
    pub fn administers_instance(&self) -> bool {
        self.has_any_over(Place::Instance)
    }

    /// Whether any of its permissions is over the repos the token names, so
    /// that it needs to name one.
    pub fn is_repo_bound(&self) -> bool {
        self.has_any_over(Place::Repos)
    }

    fn has_any_over(&self, place: Place) -> bool {
        self.translated()
            .permissions
            .keys()
            .any(|subject| subject.place() == place)
    }
}

/// `None` is nowhere.
fn covers_place<T>(outer: Option<&T>, inner: Option<&T>, covers: impl Fn(&T, &T) -> bool) -> bool {
    inner.is_none_or(|inner| outer.is_some_and(|outer| covers(outer, inner)))
}
