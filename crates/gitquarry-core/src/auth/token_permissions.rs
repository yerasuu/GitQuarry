//! What an API token may do, as `subject:level` permissions: the catalogue
//! of them ([`CATALOGUE`]) and what one token holds ([`Reach`]).
//!
//! A permission only ever caps: what a request does is the lowest of its
//! token owner's live access, the token's selection (the repos it names, with
//! their ceilings) and its permissions. A git token has no permissions, and
//! its selection is all there is to it.
//!
//! Tokens are stored with the twelve older [`ApiScope`] names. Each is read
//! as the permissions that let a token do what that name always did, and
//! nothing writes the new form yet. A permission no name is translated into
//! reaches no stored token, so an endpoint that asks for a new one is out of
//! reach of every token made before it.

use super::entities::{ApiGrant, ApiScope, Permission};
use std::collections::BTreeMap;

/// How much of a [`Subject`] a permission opens. `Write` implies `Read`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Read,
    Write,
}

/// What a permission is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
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
    Packages,
    Profile,
    /// The owner's own tokens.
    Tokens,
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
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
}

const fn entry(name: &'static str, subject: Subject, level: Level, role: Option<Permission>, risk: Risk) -> Entry {
    Entry {
        name,
        subject,
        level,
        role,
        risk,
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
        entry("refs:write", Subject::Refs, Write, Some(Developer), Normal),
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
        entry("rules:write", Subject::Rules, Write, Some(Maintainer), Sensitive),
        entry(
            "tracker_settings:write",
            Subject::TrackerSettings,
            Write,
            Some(Maintainer),
            Sensitive,
        ),
        entry("webhooks:read", Subject::Webhooks, Read, Some(Maintainer), Sensitive),
        entry("webhooks:write", Subject::Webhooks, Write, Some(Maintainer), Sensitive),
        entry("members:read", Subject::Members, Read, Some(Maintainer), Sensitive),
        entry("members:write", Subject::Members, Write, Some(Owner), Sensitive),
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

/// Where [`Subject::RepoCreate`] lets a token make repos.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum CreateIn {
    /// Any namespace, and only while the owner is an instance admin: what
    /// `repo:admin` always meant. Owning a group is not enough, so its owner's
    /// older tokens don't start making repos there.
    Instance,
}

/// What a token holds, whatever form it is stored in.
#[derive(Debug, Clone, Default)]
pub struct Reach {
    permissions: BTreeMap<Subject, Level>,
    create_in: Option<CreateIn>,
    adds_created: bool,
}

impl Reach {
    pub fn holds(&self, subject: Subject, level: Level) -> bool {
        self.permissions.get(&subject) >= Some(&level)
    }

    /// Where the token makes repos, `None` for nowhere.
    pub fn create_in(&self) -> Option<CreateIn> {
        self.create_in.filter(|_| self.holds(Subject::RepoCreate, Level::Write))
    }

    /// Whether the token may name, by itself, the repos it made.
    pub fn adds_created(&self) -> bool {
        self.adds_created
    }

    fn allow(&mut self, subject: Subject, level: Level) {
        let held = self.permissions.entry(subject).or_insert(level);
        *held = level.max(*held);
    }

    fn translate(&mut self, scope: ApiScope) {
        use Level::{Read, Write};
        let permissions: &[(Subject, Level)] = match scope {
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
            ApiScope::RepoAdmin => {
                self.create_in = Some(CreateIn::Instance);
                self.adds_created = true;
                &[
                    (Subject::Contents, Write),
                    (Subject::MergeRequests, Write),
                    (Subject::Releases, Write),
                    (Subject::Fork, Write),
                    (Subject::Merge, Write),
                    (Subject::Settings, Write),
                    (Subject::RepoCreate, Write),
                ]
            }
            ApiScope::TrackerRead => &[(Subject::Issues, Read)],
            ApiScope::TrackerWrite => &[(Subject::Issues, Write)],
            ApiScope::PackagesRead => &[(Subject::Packages, Read)],
            ApiScope::PackagesWrite => &[(Subject::Packages, Write)],
            ApiScope::AccountRead => &[
                (Subject::Profile, Read),
                (Subject::Tokens, Read),
                (Subject::Groups, Read),
            ],
            // TODO(#1342): `groups` becomes read-only here once `groups:write`
            // can be given on its own.
            ApiScope::AccountWrite => &[
                (Subject::Profile, Write),
                (Subject::Tokens, Write),
                (Subject::Groups, Write),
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
        };
        for &(subject, level) in permissions {
            self.allow(subject, level);
        }
    }
}

impl From<&ApiGrant> for Reach {
    fn from(grant: &ApiGrant) -> Self {
        let mut reach = Reach::default();
        for &scope in &grant.scopes {
            reach.translate(scope);
        }
        reach
    }
}
