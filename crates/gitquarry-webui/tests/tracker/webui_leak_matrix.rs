#![cfg(feature = "tracker")]
//! Every route of the web UI before and after a confidential issue is filed
//! through it, with all that can hang from one. Whoever may not see it is answered
//! the same both times: as the number a form takes was of no issue before, that is
//! also the answer for a number that was never filed. The routes, the views of a
//! repo and the settings it has come from the source, so a new one fails here until
//! it is said what it tells.

use axum::Router;
use axum::http::{StatusCode, header};
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::domain::merge_request::{self, NewMergeRequest};
use gitquarry_core::domain::{release, repo};
use gitquarry_core::migrations::{CONFIDENTIAL_READER_FLOOR, raise_reader_floor};
use gitquarry_core::storage::Cas;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{
    Page, Session, TrackerFixture, background_done, blank_board, git, post_form, registered_routes, tracker_fixture,
    user,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

const CANARY: &str = "zanahoria";
/// A day that is past, as time can't be logged ahead.
const DAY: &str = "2026-12-01";
/// What the confidential issue gets, which no issue has before.
const HIDDEN: u64 = 3;
/// The shape of an id that nothing has.
const NO_ID: &str = "00000000000000000000000000000001-0123abcd";

/// Of the confidential issue, to whoever is shown every one of them.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Told {
    /// The answer is another one once it is filed.
    Shown,
    /// The answer is the same.
    Nothing,
    /// The record of who did what, for an instance administrator. It says that the
    /// issue was filed, which is accepted, and never what it says.
    Audit,
}
use Told::{Audit, Nothing, Shown};

/// Each route that answers a `GET` with something of an instance, and paths of it.
const PAGES: &[(&str, &[(&str, Told)])] = &[
    ("GET /", &[("/", Nothing)]),
    ("GET /_repos", &[("/_repos", Nothing)]),
    (
        "GET /_search",
        &[("/_search?q=zanahoria", Nothing), ("/_search?q=proj", Nothing)],
    ),
    (
        "GET /{*repo}",
        &[
            ("/team/proj", Nothing),
            ("/team/proj?view=about", Nothing),
            ("/team/proj?view=summary", Nothing),
            ("/team/proj?view=activity", Nothing),
            ("/team/proj?view=refs", Nothing),
            ("/team/proj?view=tree", Nothing),
            ("/team/proj?view=blob&path=README.md", Nothing),
            ("/team/proj?view=blame&path=README.md", Nothing),
            ("/team/proj?view=log", Nothing),
            ("/team/proj?view=commit&sha={sha}", Nothing),
            ("/team/proj?view=compare&base=main&head=topic", Nothing),
            ("/team/proj?view=stats", Nothing),
            ("/team/proj?view=releases", Nothing),
            ("/team/proj?view=release&tag=v1", Nothing),
            ("/team/proj?view=merges", Nothing),
            ("/team/proj?view=merges&q=zanahoria", Nothing),
            ("/team/proj?view=merge&number=1", Shown),
            ("/team/proj?view=merge&number=1&edit=1", Shown),
            ("/team/proj?view=new_merge", Nothing),
            ("/team/proj?view=issues", Shown),
            ("/team/proj?view=issues&status=all", Shown),
            ("/team/proj?view=issues&status=closed", Shown),
            ("/team/proj?view=issues&q=zanahoria", Shown),
            ("/team/proj?view=issues&q=is:confidential", Shown),
            ("/team/proj?view=issue&number={hidden}", Shown),
            ("/team/proj?view=issue&number={hidden}&edit=1", Shown),
            ("/team/proj?view=issue&number=1", Shown),
            ("/team/proj?view=issue&number=1&activity=comments", Shown),
            ("/team/proj?view=new_issue", Nothing),
            ("/team/proj?view=new_issue&parent={hidden}", Shown),
            ("/team/proj?view=milestones", Shown),
            ("/team/proj?view=milestone&number=1", Shown),
            ("/team/proj?view=board", Shown),
            ("/team/proj?view=settings", Nothing),
            ("/team/proj?view=settings_default_branch", Nothing),
            ("/team/proj?view=settings_protected_branches", Nothing),
            ("/team/proj?view=settings_protected_tags", Nothing),
            ("/team/proj?view=settings_signed_commits", Nothing),
            ("/team/proj?view=settings_topics", Nothing),
            ("/team/proj?view=settings_reviewers", Nothing),
            ("/team/proj?view=settings_labels", Nothing),
            ("/team/proj?view=settings_workflow", Nothing),
            ("/team/proj?view=settings_issue_fields", Nothing),
            ("/team/proj?view=settings_lfs", Nothing),
            ("/team/proj?view=settings_permissions", Nothing),
            ("/team/proj?view=settings_mirrors", Nothing),
            ("/team/proj?view=settings_publish", Nothing),
            ("/team/proj?view=settings_webhooks", Nothing),
            ("/team/proj?view=settings_move", Nothing),
            ("/team/proj?view=settings_danger_zone", Nothing),
        ],
    ),
    (
        "GET /_issues/suggest",
        &[
            ("/_issues/suggest?repo=team/proj&q=", Shown),
            ("/_issues/suggest?repo=team/proj&q={hidden}", Shown),
            ("/_issues/suggest?repo=team/proj&q=zanahoria", Shown),
        ],
    ),
    // Whoever is told of it is told here alone: the count in the header of every page
    // is of what isn't read.
    ("GET /_notifications", &[("/_notifications", Shown)]),
    ("GET /_users/suggest", &[("/_users/suggest?repo=team/proj&q=", Nothing)]),
    ("GET /_raw/atom/{*repo}", &[("/_raw/atom/team/proj", Nothing)]),
    (
        "GET /_raw/patch/{*repo}",
        &[("/_raw/patch/team/proj?sha={sha}", Nothing)],
    ),
    (
        "GET /_raw/rawdiff/{*repo}",
        &[("/_raw/rawdiff/team/proj?sha={sha}", Nothing)],
    ),
    (
        "GET /_raw/plain/{*repo}",
        &[("/_raw/plain/team/proj?path=README.md", Nothing)],
    ),
    ("GET /_raw/snapshot/{*repo}", &[("/_raw/snapshot/team/proj", Nothing)]),
    (
        "GET /_raw/release_asset/{*repo}",
        &[("/_raw/release_asset/team/proj?tag=v1&name=a.txt", Nothing)],
    ),
    (
        "GET /_profile/{username}",
        &[("/_profile/carol", Nothing), ("/_profile/ana", Nothing)],
    ),
    (
        "GET /_profile/{username}/favorites",
        &[("/_profile/carol/favorites", Nothing)],
    ),
    ("GET /_group/{*path}", &[("/_group/team", Nothing)]),
    ("GET /_groups", &[("/_groups", Nothing)]),
    ("GET /_users", &[("/_users", Nothing)]),
    ("GET /_audit", &[("/_audit", Audit)]),
    ("GET /_watch/{*repo}", &[("/_watch/team/proj", Nothing)]),
    ("GET /_fork/{*repo}", &[("/_fork/team/proj", Nothing)]),
    ("GET /_new", &[("/_new", Nothing)]),
    ("GET /_account/appearance", &[("/_account/appearance", Nothing)]),
    ("GET /_account/favorites", &[("/_account/favorites", Nothing)]),
    ("GET /_account/keys", &[("/_account/keys", Nothing)]),
    ("GET /_account/pat", &[("/_account/pat", Nothing)]),
    ("GET /_account/profile", &[("/_account/profile", Nothing)]),
    ("GET /_account/security", &[("/_account/security", Nothing)]),
    ("GET /_settings/backup", &[("/_settings/backup", Nothing)]),
    (
        "GET /_settings/external-mirrors",
        &[("/_settings/external-mirrors", Nothing)],
    ),
    ("GET /_settings/footer", &[("/_settings/footer", Nothing)]),
    ("GET /_settings/mirrors-cache", &[("/_settings/mirrors-cache", Nothing)]),
    ("GET /_settings/network", &[("/_settings/network", Nothing)]),
    ("GET /_settings/oidc", &[("/_settings/oidc", Nothing)]),
    ("GET /_merges/create/{*repo}", &[("/_merges/create/team/proj", Nothing)]),
    (
        "GET /_merges/issues/{*repo}",
        &[("/_merges/issues/team/proj?number=1", Nothing)],
    ),
    (
        "GET /_releases/generate_notes/{*repo}",
        &[("/_releases/generate_notes/team/proj", Nothing)],
    ),
];

type Fields = &'static [(&'static str, &'static str)];

/// Each form that takes the number of an issue, and ways to send it with that of the
/// confidential one. None changes anything for whoever may not see it.
const FORMS: &[(&str, &[(Fields, Told)])] = &[
    (
        "POST /_markdown/preview",
        &[(&[("body", "see #{hidden} and #1")], Shown)],
    ),
    ("POST /_issues", &[(&[("title", "x"), ("parent", "{hidden}")], Shown)]),
    (
        "POST /_issues/edit",
        &[(&[HIDDEN_NUMBER, ("title", "x"), ("body", "- [ ] x")], Shown)],
    ),
    ("POST /_issues/task", &[(&[HIDDEN_NUMBER, ("index", "0")], Shown)]),
    (
        "POST /_issues/field",
        &[
            (&[HIDDEN_NUMBER, ("field", "labels")], Shown),
            (&[HIDDEN_NUMBER, ("field", "priority"), ("priority", "high")], Shown),
        ],
    ),
    (
        "POST /_issues/bulk",
        &[(&[("numbers", "{hidden}"), ("action", "close")], Shown)],
    ),
    (
        "POST /_issues/relations/add",
        &[
            (&[HIDDEN_NUMBER, ("kind", "blocks"), ("other", "1")], Shown),
            (&[("number", "1"), ("kind", "blocks"), ("other", "{hidden}")], Shown),
            (&[("number", "1"), ("kind", "blocked_by"), ("other", "{hidden}")], Shown),
            (&[("number", "1"), ("kind", "related"), ("other", "{hidden}")], Shown),
            (&[("number", "1"), ("kind", "parent"), ("other", "{hidden}")], Shown),
        ],
    ),
    (
        "POST /_issues/relations/remove",
        &[
            (&[HIDDEN_NUMBER, ("kind", "blocks"), ("other", "1")], Shown),
            (&[("number", "1"), ("kind", "related"), ("other", "{hidden}")], Nothing),
        ],
    ),
    ("POST /_issues/subtasks", &[(&[HIDDEN_NUMBER, ("title", "x")], Shown)]),
    (
        "POST /_issues/subtasks/add",
        &[
            (&[HIDDEN_NUMBER, ("child", "2")], Shown),
            (&[("number", "2"), ("child", "{hidden}")], Shown),
        ],
    ),
    ("POST /_issues/lock", &[(&[HIDDEN_NUMBER, ("enabled", "true")], Shown)]),
    ("POST /_issues/pin", &[(&[HIDDEN_NUMBER, ("enabled", "true")], Shown)]),
    ("POST /_issues/comment", &[(&[HIDDEN_NUMBER, ("body", "x")], Shown)]),
    (
        "POST /_issues/comment/edit",
        &[(&[HIDDEN_NUMBER, ("comment_id", "{comment}"), ("body", "x")], Shown)],
    ),
    (
        "POST /_issues/comment/delete",
        &[(&[HIDDEN_NUMBER, ("comment_id", "{comment}")], Shown)],
    ),
    (
        "POST /_issues/questions/ask",
        &[(&[HIDDEN_NUMBER, ("to", "ana"), ("body", "x")], Shown)],
    ),
    (
        "POST /_issues/questions/reassign",
        &[(&[HIDDEN_NUMBER, ("question_id", "{question}"), ("to", "carol")], Shown)],
    ),
    (
        "POST /_issues/questions/answer",
        &[(&[HIDDEN_NUMBER, ("question_id", "{question}"), ("body", "x")], Shown)],
    ),
    (
        "POST /_issues/questions/withdraw",
        &[(&[HIDDEN_NUMBER, ("question_id", "{question}")], Shown)],
    ),
    (
        "POST /_issues/subscription",
        &[(&[HIDDEN_NUMBER, ("state", "subscribed")], Shown)],
    ),
    (
        "POST /_notifications/read",
        &[(
            &[("notice", "{repo_uid} {hidden} mentioned 2026-12-01T00:00:00Z")],
            Nothing,
        )],
    ),
    (
        "POST /_issues/time/log",
        &[(&[HIDDEN_NUMBER, ("duration", "1h"), ("day", DAY)], Shown)],
    ),
    (
        "POST /_issues/time/edit",
        &[(
            &[HIDDEN_NUMBER, ("time_id", "{time}"), ("duration", "2h"), ("day", DAY)],
            Shown,
        )],
    ),
    (
        "POST /_issues/time/delete",
        &[(&[HIDDEN_NUMBER, ("time_id", "{time}")], Shown)],
    ),
    (
        "POST /_board/add_card",
        &[(&[("column", "0"), ("kind", "issue"), ("value", "{hidden}")], Shown)],
    ),
    ("POST /_board/move_up", &[(&[("card_id", "{card}")], Shown)]),
    ("POST /_board/move_down", &[(&[("card_id", "{card}")], Shown)]),
    (
        "POST /_board/move_card",
        &[(&[("card_id", "{card}"), ("to_column", "0")], Shown)],
    ),
    (
        "POST /_board/move_to_column",
        &[(&[("card_id", "{card}"), ("to_column", "0")], Shown)],
    ),
    ("POST /_board/remove_card", &[(&[("card_id", "{card}")], Shown)]),
    (
        "POST /_merges/issues/{*repo}",
        &[
            (&[("number", "1"), ("link", "{hidden}")], Shown),
            (&[("number", "1"), ("unlink", "{hidden}")], Nothing),
        ],
    ),
    (
        "POST /_issues/transition",
        &[(&[HIDDEN_NUMBER, ("state", "closed")], Shown)],
    ),
    ("POST /_issues/reopen", &[(&[HIDDEN_NUMBER], Shown)]),
    ("POST /_issues/close", &[(&[HIDDEN_NUMBER], Shown)]),
    (
        "POST /_issues/confidential",
        &[
            (&[HIDDEN_NUMBER, ("enabled", "1")], Shown),
            (&[HIDDEN_NUMBER, ("enabled", "0")], Shown),
        ],
    ),
];
const HIDDEN_NUMBER: (&str, &str) = ("number", "{hidden}");

/// The rest, by why no answer of theirs has anything of a confidential issue in it.
const APART: &[(&str, &[&str])] = &[
    (
        "the program itself, or how it is doing",
        &[
            "GET /_assets/app.js",
            "GET /_assets/board.js",
            "GET /_assets/composer.js",
            "GET /_assets/favicon.svg",
            "GET /_assets/hljs-line-numbers.js",
            "GET /_assets/hljs.js",
            "GET /_assets/issue.js",
            "GET /_assets/passkey.js",
            "GET /_assets/pat.js",
            "GET /_assets/style.css",
            "GET /_assets/styler.js",
            "GET /_assets/task-dialog.js",
            "GET /_changelog",
            "GET /_healthz",
            "GET /_license",
            "GET /_metrics",
            "GET /_readyz",
        ],
    ),
    (
        "who signs in and what an account is set up with",
        &[
            "GET /_account/pat/authorize",
            "GET /_avatar/{username}",
            "GET /_bootstrap",
            "GET /_callback",
            "GET /_login",
            "GET /_login_oidc",
            "GET /_login_totp",
            "POST /_account/appearance",
            "POST /_account/favorites",
            "POST /_account/keys",
            "POST /_account/passkeys/begin",
            "POST /_account/passkeys/confirm/begin",
            "POST /_account/passkeys/confirm/finish",
            "POST /_account/passkeys/finish",
            "POST /_account/passkeys/remove",
            "POST /_account/pat",
            "POST /_account/pat/authorize",
            "POST /_account/profile",
            "POST /_account/profile/delete",
            "POST /_account/profile/emails",
            "POST /_account/security",
            "POST /_login",
            "POST /_login/gq",
            "POST /_login/gq/token",
            "POST /_login/passkey/begin",
            "POST /_login/passkey/finish",
            "POST /_login_totp",
            "POST /_login_totp/passkey/begin",
            "POST /_login_totp/passkey/finish",
            "POST /_logout",
            "POST /_prefs/density",
            "POST /_prefs/diff_view",
            "POST /_prefs/text_size",
            "POST /_prefs/theme",
        ],
    ),
    (
        "the instance's own settings, users and groups",
        &[
            "POST /_groups",
            "POST /_settings/backup",
            "POST /_settings/backup/run",
            "POST /_settings/external-mirrors",
            "POST /_settings/footer",
            "POST /_settings/mirrors-cache",
            "POST /_settings/network",
            "POST /_settings/oidc",
            "POST /_users",
        ],
    ),
    (
        "passed on to the modules for packages and federation, which hold no issue",
        &[
            "ANY /_packages/{*rest}",
            "GET /_account/tokens",
            "GET /_api/banned-peers",
            "GET /_api/instance",
            "GET /_api/pulls",
            "GET /_api/pulls/detail",
            "GET /_api/repos",
            "GET /_api/repos/{*name}",
            "GET /_federation/gossip/peers",
            "GET /_federation/sister/bans",
            "GET /_peers",
            "GET /_remote/{peer}/{*repo}",
            "POST /_account/tokens",
            "POST /_api/pulls",
            "POST /_api/pulls/comment",
            "POST /_api/pulls/merge",
            "POST /_federation/gossip/announce",
            "POST /_federation/sister/ban-event",
            "POST /_federation/sister/end",
            "POST /_federation/sister/handshake",
            "POST /_federation/sister/verify",
            "POST /_peers",
            "POST /_remote_pulls/comment",
            "POST /_remote_pulls/create",
        ],
    ),
    (
        "a repo's code, releases and merge requests: the answer to a write is a redirect to a page above",
        &[
            "GET /_branches/delete/{*repo}",
            "GET /_merges/bulk/{*repo}",
            "GET /_merges/close/{*repo}",
            "GET /_merges/comment/{*repo}",
            "GET /_merges/comment_delete/{*repo}",
            "GET /_merges/comment_edit/{*repo}",
            "GET /_merges/edit_metadata/{*repo}",
            "GET /_merges/mark_draft/{*repo}",
            "GET /_merges/mark_ready/{*repo}",
            "GET /_merges/merge/{*repo}",
            "GET /_merges/reopen/{*repo}",
            "GET /_merges/review/{*repo}",
            "GET /_releases/asset_delete/{*repo}",
            "GET /_releases/asset_upload/{*repo}",
            "GET /_releases/create/{*repo}",
            "GET /_releases/delete/{*repo}",
            "GET /_releases/edit/{*repo}",
            "GET /_tags/create/{*repo}",
            "GET /_tags/delete/{*repo}",
            "POST /_branches/delete/{*repo}",
            "POST /_fork/{*repo}",
            "POST /_merges/bulk/{*repo}",
            "POST /_merges/close/{*repo}",
            "POST /_merges/comment/{*repo}",
            "POST /_merges/comment_delete/{*repo}",
            "POST /_merges/comment_edit/{*repo}",
            "POST /_merges/create/{*repo}",
            "POST /_merges/edit_metadata/{*repo}",
            "POST /_merges/mark_draft/{*repo}",
            "POST /_merges/mark_ready/{*repo}",
            "POST /_merges/merge/{*repo}",
            "POST /_merges/reopen/{*repo}",
            "POST /_merges/review/{*repo}",
            "POST /_new",
            "POST /_releases/asset_delete/{*repo}",
            "POST /_releases/asset_upload/{*repo}",
            "POST /_releases/create/{*repo}",
            "POST /_releases/delete/{*repo}",
            "POST /_releases/edit/{*repo}",
            "POST /_releases/generate_notes/{*repo}",
            "POST /_tags/create/{*repo}",
            "POST /_tags/delete/{*repo}",
            "POST /_watch/{*repo}",
        ],
    ),
    (
        "milestones, columns and filters as they were sent, with no count of what is in them",
        &[
            "POST /_board/add_column",
            "POST /_board/column_settings",
            "POST /_board/move_column_down",
            "POST /_board/move_column_up",
            "POST /_board/rename_column",
            "POST /_issues/filters",
            "POST /_issues/filters/delete",
            "POST /_milestones",
            "POST /_milestones/bulk",
            "POST /_milestones/close",
            "POST /_milestones/edit",
            "POST /_milestones/reopen",
        ],
    ),
    (
        "`webui_confidential_board` removes a column that only holds a hidden card",
        &["POST /_board/remove_column"],
    ),
    ("the settings of a repo: see `SETTINGS`", &["POST /{*repo}"]),
];

/// The settings that are refused for what some issue has; `webui_confidential_settings`
/// sends them as somebody who isn't shown them all.
const SETTINGS_ASKING_ISSUES: [&str; 3] = ["set_workflow_states", "set_issue_priorities", "set_issue_kinds"];

/// The other settings of a repo, which ask nothing of its issues.
const SETTINGS: &[&str] = &[
    "add_mirror",
    "add_publish_mirror",
    "add_webhook",
    "apply_mirror_force",
    "approve_deletions",
    "delete_mirror",
    "delete_publish_mirror",
    "delete_repo",
    "delete_webhook",
    "discard_deletions",
    "edit_mirror",
    "edit_publish_mirror",
    "edit_webhook",
    "move_repo",
    "preview_deletions",
    "preview_mirror_force",
    "preview_publish_mirror",
    "publish_mirror_now",
    "purge_release_trash",
    "purge_repo",
    "redeliver_webhook",
    "restore_deletion",
    "restore_mirror_force",
    "restore_release_trash",
    "restore_repo",
    "rotate_webhook_secret",
    "set_close_issues_on",
    "set_default_branch",
    "set_labels",
    "set_lfs_max_blob_size",
    "set_perm",
    "set_protected_branches",
    "set_protected_tags",
    "set_require_signed_commits",
    "set_required_reviewers",
    "set_topics",
    "sync_mirror_now",
    "view_mirror_diff",
];

const PAGE_SOURCE: &str = include_str!("../../src/webui/repo/page.rs");
const SECTION_SOURCE: &str = include_str!("../../src/webui/repo_settings/section.rs");
const SUBMIT_SOURCE: &str = include_str!("../../src/webui/repo_settings/submit.rs");

/// The names quoted in the code of `source`, those a view or an action could have.
fn names(source: &str) -> BTreeSet<&str> {
    let named = |name: &&str| !name.is_empty() && name.bytes().all(|b| b.is_ascii_lowercase() || b == b'_');
    let code = source.lines().filter(|line| !line.trim_start().starts_with("//"));
    code.flat_map(|line| line.split('"').skip(1).step_by(2))
        .filter(named)
        .collect()
}

/// The names that the arms of each `match` in `source` take.
fn arms(source: &str) -> BTreeSet<&str> {
    let mut taken = BTreeSet::new();
    for line in source.lines().map(str::trim_start) {
        if line.starts_with(['"', '|']) {
            taken.extend(names(line.split("=>").next().unwrap()));
        }
    }
    taken
}

fn between<'a>(source: &'a str, start: &str, end: &str) -> &'a str {
    let from = source.find(start).unwrap_or_else(|| panic!("no {start:?} any more"));
    let rest = &source[from..];
    &rest[..rest.find(end).unwrap_or_else(|| panic!("no {end:?} any more"))]
}

#[test]
fn every_route_is_classified() {
    let pages = PAGES.iter().map(|(route, _)| *route);
    let forms = FORMS.iter().map(|(route, _)| *route);
    let apart = APART.iter().flat_map(|(_, routes)| routes.iter().copied());
    let all: Vec<&str> = pages.chain(forms).chain(apart).collect();
    let classified: BTreeSet<String> = all.iter().map(|route| (*route).to_string()).collect();
    assert_eq!(classified.len(), all.len(), "one is classified twice");
    let registered = registered_routes(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"));
    assert_eq!(
        registered, classified,
        "say in `PAGES`, `FORMS` or `APART` what a new route tells of a confidential issue"
    );
}

#[test]
fn every_view_and_setting_of_a_repo_is_classified() {
    let asked: BTreeSet<&str> = PAGES
        .iter()
        .flat_map(|(_, paths)| *paths)
        .filter_map(|(path, _)| path.split_once("?view="))
        .map(|(_, rest)| rest.split('&').next().unwrap())
        .collect();
    let mut views = arms(between(PAGE_SOURCE, "let body = match view {", "other => match"));
    views.extend(names(between(PAGE_SOURCE, "const TRACKER_VIEWS", ";")));
    views.extend(
        names(SECTION_SOURCE)
            .into_iter()
            .filter(|name| name.starts_with("settings")),
    );
    assert_eq!(
        views, asked,
        "say in `PAGES` what a new view tells of a confidential issue"
    );

    let taken: BTreeSet<&str> = arms(SUBMIT_SOURCE)
        .union(&arms(between(SECTION_SOURCE, "match action", "_ => \"settings\"")))
        .copied()
        // An arm in a block has the section it names on a line of its own.
        .filter(|name| !name.starts_with("settings"))
        .collect();
    let classified: BTreeSet<&str> = SETTINGS.iter().chain(&SETTINGS_ASKING_ISSUES).copied().collect();
    assert_eq!(
        taken, classified,
        "say in `SETTINGS` whether a new one asks of the issues"
    );
}

struct World {
    f: TrackerFixture,
    app: Router,
    /// Of what the confidential issue has: [`NO_ID`] before it does.
    captures: BTreeMap<&'static str, String>,
}

/// Status, headers and body.
type Answer = (StatusCode, Vec<(String, String)>, String);

/// How long ago something was, which changes by itself. When it was stays.
fn without_ages(html: &str) -> String {
    html.split_inclusive("</time>")
        .map(|part| {
            let text = part.strip_suffix("</time>").and_then(|before| {
                let at = before.rfind("<time ")?;
                Some(at + before[at..].find('>')? + 1)
            });
            match text {
                Some(text) => format!("{}</time>", &part[..text]),
                None => part.to_string(),
            }
        })
        .collect()
}

impl World {
    /// `team/proj`, whose files, merge request and release name the number that the
    /// confidential issue will get, with #1 of `mallory`'s and #2 of `bob`'s. `carol`
    /// owns it, `bob` and `ana` are reporters, and `root` is an instance
    /// administrator without a role.
    async fn new() -> World {
        let readme = format!("hello, see #{HIDDEN}\n");
        let f = tracker_fixture(&[("README.md", readme.as_str())]).await;
        raise_reader_floor(f.ctx.backend().as_ref(), &f.ctx.cipher, CONFIDENTIAL_READER_FLOOR)
            .await
            .unwrap();
        for (name, permission) in [
            ("mallory", None),
            ("bob", Some(Permission::Reporter)),
            ("ana", Some(Permission::Reporter)),
            ("carol", Some(Permission::Owner)),
        ] {
            user(&f.ctx, name, false).await;
            if permission.is_some() {
                let _ = repo::set_permission(&f.ctx, &f.repo.uid, name, permission, Locale::En)
                    .await
                    .unwrap();
            }
        }
        user(&f.ctx, "root", true).await;
        git(f.work.path(), &["checkout", "--quiet", "-b", "topic"]).await;
        let sha = f
            .work
            .commit(&[("a.txt", "a\n")], &format!("topic, fixes #{HIDDEN}"))
            .await;
        git(f.work.path(), &["tag", "v1", "main"]).await;
        f.work.push(&f.repo, "refs/heads/main").await;
        let new = NewMergeRequest {
            source_repo: &f.repo.uid,
            source_branch: "topic",
            target_branch: "main",
            title: "Work",
            description: &format!("closes #1, closes #{HIDDEN}"),
            author: "bob",
        };
        merge_request::create(&f.ctx, &f.repo, new, Locale::En).await.unwrap();
        let notes = format!("closes #{HIDDEN}");
        let released = release::create(&f.ctx, &f.repo, "v1", "v1", &notes, false, false, "carol", Locale::En).await;
        assert_eq!(released.unwrap(), Cas::Ok);
        blank_board(&f.ctx, &f.repo.uid).await;
        let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
        let repo_uid = f.repo.uid.to_string();
        let world = World {
            f,
            app,
            captures: BTreeMap::from([
                ("sha", sha.trim().to_string()),
                ("comment", NO_ID.to_string()),
                ("question", NO_ID.to_string()),
                ("time", NO_ID.to_string()),
                ("card", "0".to_string()),
                ("repo_uid", repo_uid),
            ]),
        };
        let carol = Session::login(&world.app, "carol").await;
        for name in ["todo", "doing"] {
            world.done(&carol, "/_board/add_column", &[("name", name)]).await;
        }
        world.done(&carol, "/_milestones", &[("title", "v1")]).await;
        for author in ["mallory", "bob"] {
            let author = Session::login(&world.app, author).await;
            world
                .done(&author, "/_issues", &[("title", "one"), ("body", "one")])
                .await;
        }
        for number in ["1", "2"] {
            let milestone = [("number", number), ("field", "milestone"), ("milestone", "1")];
            world.done(&carol, "/_issues/field", &milestone).await;
        }
        world.settled().await;
        world
    }

    /// What is told to the tracker after an answer, such as the issues that a merge
    /// request names, has got there.
    async fn settled(&self) {
        let told = async {
            while self.f.ctx.shutdown.in_flight().tasks > 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(20), told).await.unwrap();
        background_done(&self.f.tracker).await;
    }

    /// Sends a form that has to be taken.
    async fn done(&self, session: &Session, route: &str, fields: &[(&str, &str)]) -> Page {
        let mut all = vec![("repo", "team/proj")];
        all.extend_from_slice(fields);
        let page = session.post(&self.app, route, &all).await;
        assert!(
            page.status == StatusCode::SEE_OTHER || page.status.is_success(),
            "{route} {fields:?}: {} {}",
            page.status,
            page.body
        );
        page
    }

    /// Files the confidential issue, as `carol`, and gives it one of everything. It
    /// mentions who may not see it, and its assignee answers, so `carol` is told.
    async fn file_hidden(&mut self, carol: &Session) {
        let number = HIDDEN.to_string();
        let title = format!("{CANARY} title");
        let body = format!("{CANARY} body, see #1 and !1, @mallory @bob @root\n\n- [ ] task");
        let issue = [
            ("title", title.as_str()),
            ("body", body.as_str()),
            ("confidential", "1"),
            ("assignees", "ana"),
            ("milestone", "1"),
            ("priority", "urgent"),
            ("parent", "1"),
        ];
        self.done(carol, "/_issues", &issue).await;
        let of_hidden = [("number", number.as_str())];
        let said = format!("{CANARY} comment");
        let asked = format!("{CANARY}?");
        for (route, fields) in [
            ("/_issues/comment", &[("body", said.as_str())][..]),
            ("/_issues/questions/ask", &[("to", "ana"), ("body", asked.as_str())]),
            ("/_issues/relations/add", &[("kind", "blocks"), ("other", "2")]),
            ("/_issues/relations/add", &[("kind", "related"), ("other", "1")]),
            ("/_issues/time/log", &[("duration", "1h"), ("day", DAY)]),
        ] {
            let fields: Vec<_> = of_hidden.iter().chain(fields).copied().collect();
            self.done(carol, route, &fields).await;
        }
        let card = [("column", "0"), ("kind", "issue"), ("value", number.as_str())];
        self.done(carol, "/_board/add_card", &card).await;
        let uid = self.f.repo.uid.to_string();
        let link = [("repo_uid", uid.as_str()), ("number", "1"), ("link", number.as_str())];
        self.done(carol, "/_merges/issues/team/proj", &link).await;

        let page = self.ask(Some(carol), "/team/proj?view=issue&number={hidden}").await.2;
        for (name, field) in [
            ("comment", "comment_id"),
            ("question", "question_id"),
            ("time", "time_id"),
        ] {
            let marker = format!("name=\"{field}\" value=\"");
            let id = page
                .split_once(&marker)
                .and_then(|(_, rest)| rest.split('"').next())
                .unwrap_or_else(|| panic!("no {field} on the page: {page}"));
            self.captures.insert(name, id.to_string());
        }
        let board = self.ask(Some(carol), "/team/proj?view=board").await.2;
        assert!(board.contains(&title), "{board}");

        let ana = Session::login(&self.app, "ana").await;
        let answer = [("number", number.as_str()), ("body", said.as_str())];
        self.done(&ana, "/_issues/comment", &answer).await;
        self.settled().await;
        let page = self.ask(Some(carol), "/_notifications").await.2;
        let notice = page
            .split_once("name=\"notice\" value=\"")
            .and_then(|(_, rest)| rest.split('"').next())
            .unwrap_or_else(|| panic!("carol wasn't told: {page}"));
        self.done(carol, "/_notifications/read", &[("notice", notice)]).await;
    }

    fn fill(&self, template: &str) -> String {
        let filled = template.replace("{hidden}", &HIDDEN.to_string());
        self.captures.iter().fold(filled, |text, (name, value)| {
            text.replace(&format!("{{{name}}}"), value)
        })
    }

    fn comparable(&self, page: Page) -> Answer {
        assert!(!page.status.is_server_error(), "{} {}", page.status, page.body);
        assert_ne!(page.status, StatusCode::TOO_MANY_REQUESTS, "{}", page.body);
        let same_ids = |text: &str| {
            ["comment", "question", "time"]
                .iter()
                .fold(text.to_string(), |text, id| text.replace(&self.captures[id], NO_ID))
        };
        let headers = page
            .headers
            .iter()
            // It counts the ages, and the whole body is compared.
            .filter(|(name, _)| *name != header::CONTENT_LENGTH)
            .map(|(name, value)| (name.to_string(), same_ids(&String::from_utf8_lossy(value.as_bytes()))))
            .collect();
        (page.status, headers, same_ids(&without_ages(&page.body)))
    }

    async fn ask(&self, session: Option<&Session>, path: &str) -> Answer {
        let cookie = session.map(|session| session.cookie.as_str());
        self.comparable(Session::get_as(&self.app, &self.fill(path), cookie).await)
    }

    async fn submit(&self, session: Option<&Session>, route: &str, fields: Fields) -> Answer {
        let path = route.trim_start_matches("POST ").replace("{*repo}", "team/proj");
        let mut all = vec![
            ("repo".to_string(), "team/proj".to_string()),
            ("repo_uid".to_string(), self.f.repo.uid.to_string()),
        ];
        all.extend(
            fields
                .iter()
                .map(|(name, value)| ((*name).to_string(), self.fill(value))),
        );
        let all: Vec<(&str, &str)> = all
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        let page = match session {
            Some(session) => session.post(&self.app, &path, &all).await,
            None => post_form(&self.app, &path, None, &all).await,
        };
        assert_ne!(
            page.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{route} {fields:?}: {}",
            page.body
        );
        self.comparable(page)
    }

    /// What `session` is answered by each of [`PAGES`] and then of [`FORMS`].
    async fn answers(&self, session: Option<&Session>) -> Vec<Answer> {
        let mut answers = Vec::new();
        for (path, _) in PAGES.iter().flat_map(|(_, paths)| *paths) {
            answers.push(self.ask(session, path).await);
        }
        for (route, ways) in FORMS {
            for (fields, _) in *ways {
                answers.push(self.submit(session, route, fields).await);
            }
        }
        self.settled().await;
        answers
    }
}

/// What each of the answers of [`World::answers`] is to, and [`Told`] of it.
fn asked() -> Vec<(String, Told)> {
    let pages = PAGES
        .iter()
        .flat_map(|(_, paths)| *paths)
        .map(|(path, told)| ((*path).to_string(), *told));
    let forms = FORMS.iter().flat_map(|(route, ways)| {
        ways.iter()
            .map(move |(fields, told)| (format!("{route} {fields:?}"), *told))
    });
    pages.chain(forms).collect()
}

/// The first place where they differ, as a whole page says little.
fn difference(before: &Answer, after: &Answer) -> String {
    if (before.0, &before.1) != (after.0, &after.1) {
        return format!("{} {:?}\n    {} {:?}", before.0, before.1, after.0, after.1);
    }
    let at = before
        .2
        .bytes()
        .zip(after.2.bytes())
        .take_while(|(a, b)| a == b)
        .count();
    let around = |text: &str| {
        let bytes = text.as_bytes();
        String::from_utf8_lossy(&bytes[at.saturating_sub(120)..bytes.len().min(at + 240)]).into_owned()
    };
    format!("{}\n    {}", around(&before.2), around(&after.2))
}

#[tokio::test]
async fn nobody_else_can_tell_that_it_was_filed() {
    let mut world = World::new().await;
    let mut hidden_from = vec![("nobody signed in", None)];
    for name in ["mallory", "bob", "root"] {
        hidden_from.push((name, Some(Session::login(&world.app, name).await)));
    }
    let carol = Session::login(&world.app, "carol").await;
    let asked = asked();

    let mut before = Vec::new();
    for (_, session) in &hidden_from {
        before.push(world.answers(session.as_ref()).await);
    }
    let told_before = world.answers(Some(&carol)).await;
    world.file_hidden(&carol).await;

    let mut wrong = Vec::new();
    for ((name, session), before) in hidden_from.iter().zip(&before) {
        let after = world.answers(session.as_ref()).await;
        for ((what, told), (before, after)) in asked.iter().zip(before.iter().zip(&after)) {
            if after.2.contains(CANARY) && !what.contains(CANARY) {
                wrong.push(format!("{name}, {what}: tells what it says"));
            }
            if *told != Audit && before != after {
                wrong.push(format!("{name}, {what}:\n    {}", difference(before, after)));
            }
        }
    }

    // Otherwise the requests above would prove nothing.
    let told_after = world.answers(Some(&carol)).await;
    for ((what, told), (before, after)) in asked.iter().zip(told_before.iter().zip(&told_after)) {
        if *told != Audit && (before != after) != (*told == Shown) {
            wrong.push(format!(
                "carol, {what} isn't {told:?}:\n    {}",
                difference(before, after)
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
