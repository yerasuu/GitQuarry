//! `gitquarry token` by the names of the permissions: what each flag gives, what
//! it refuses, and `renew`.

use crate::instance::{Instance, Server};
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::entities::PersonalAccessToken;
use gitquarry_core::auth::token_permissions::{CATALOGUE, USES};
use gitquarry_core::domain::repo;
use gitquarry_core::storage::audit;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_test_support::module_process::free_port;
use gitquarry_test_support::namespaces::{group_of, set_role};
use gitquarry_test_support::{expired_days_ago, git_tokens};
use std::time::{Duration, Instant};

/// `bob` is a developer of `team`, which `root`, an instance admin, owns and
/// which holds `team/web`; `ops` is a group he is not in.
struct Env {
    _dir: tempfile::TempDir,
    instance: Instance,
    ctx: AppContext,
}

impl Env {
    async fn new() -> Env {
        let dir = tempfile::tempdir().unwrap();
        let instance = Instance::new(dir.path(), "");
        instance.ok(&["init"], "");
        instance.ok(&["admin", "create", "root"], "pw");
        let ctx = instance.ctx().await;
        gitquarry_test_support::user(&ctx, "bob", false).await;
        let (root, _) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, "root")
            .await
            .unwrap();
        let root = root.unwrap().uid;
        let team = group_of(&ctx, &root, "team", None).await;
        set_role(&ctx, &team, "bob", Some("developer")).await;
        group_of(&ctx, &root, "ops", None).await;
        let owner = repo::resolve_owner_ref(&ctx, "team").await.unwrap();
        repo::create(&ctx, "team/web", None, owner, None, Visibility::Private)
            .await
            .unwrap()
            .unwrap();
        Env {
            _dir: dir,
            instance,
            ctx,
        }
    }

    fn ok(&self, line: &str) -> String {
        self.instance.ok(&line.split(' ').collect::<Vec<_>>(), "")
    }

    fn refused(&self, line: &str) -> String {
        self.instance.refused(&line.split(' ').collect::<Vec<_>>(), "")
    }

    /// The token `gitquarry token create` makes of `rest` for `user`, and what
    /// it printed to stderr.
    async fn create(&self, user: &str, rest: &str) -> (PersonalAccessToken, String) {
        let line = format!("token create --user {user} --label t --show {rest}");
        let out = self.instance.run(&line.split(' ').collect::<Vec<_>>(), "");
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert!(out.status.success(), "{rest}: {stderr}");
        let secret = String::from_utf8(out.stdout).unwrap();
        let token = access::resolve_by_secret(self.ctx.backend().as_ref(), &self.ctx.cipher, secret.trim())
            .await
            .unwrap()
            .unwrap();
        (token, stderr)
    }

    async fn stored(&self, token: &PersonalAccessToken) -> PersonalAccessToken {
        let ctx = self.instance.ctx().await;
        access::get_pat(ctx.backend().as_ref(), &ctx.cipher, token.uid.as_str())
            .await
            .unwrap()
            .unwrap()
    }

    /// The row of `token` in `list`, without its uid.
    fn row(&self, user: &str, token: &PersonalAccessToken) -> Vec<String> {
        let list = self.ok(&format!("token list --user {user}"));
        let row = list.lines().find(|line| line.starts_with(token.uid.as_str())).unwrap();
        row.split('\t').skip(1).map(str::to_string).collect()
    }
}

const PERMISSIONS: usize = 2;
const REPOS: usize = 3;
const CREATES_IN: usize = 7;
const PACKAGES_IN: usize = 8;
const GROUPS_IN: usize = 9;
const GROUPS: usize = 10;

#[tokio::test]
async fn create_gives_exactly_what_the_permissions_and_places_say() {
    let env = Env::new().await;
    for (rest, columns) in [
        (
            "--permission repo:create",
            &[(PERMISSIONS, "repo:create"), (CREATES_IN, "own"), (GROUPS, "-")][..],
        ),
        ("--permission repo:create --create-in bob", &[(CREATES_IN, "bob")]),
        (
            "--group team:developer --permission contents:write --permission issues:write",
            &[
                (PERMISSIONS, "contents:write,issues:write"),
                (GROUPS, "team:developer"),
                (REPOS, "-"),
                (CREATES_IN, "-"),
                (PACKAGES_IN, "-"),
                (GROUPS_IN, "-"),
            ],
        ),
        (
            "--repo team/web:reporter --permission contents:read --permission merge_requests:write",
            &[
                (PERMISSIONS, "contents:read,merge_requests:write"),
                (REPOS, "team/web:reporter"),
            ],
        ),
        (
            "--permission packages:write --packages-in team",
            &[(PERMISSIONS, "packages:write"), (PACKAGES_IN, "team")],
        ),
        (
            "--permission groups:read --groups-in team",
            &[(PERMISSIONS, "groups:read"), (GROUPS_IN, "team")],
        ),
        (
            "--use agent-create",
            &[
                (PERMISSIONS, "contents:write,issues:write,repo:create"),
                (CREATES_IN, "own"),
            ],
        ),
        ("--use packages --packages-anywhere", &[(PACKAGES_IN, "own")]),
        (
            "--use ci --repo team/web:reporter",
            &[(PERMISSIONS, "-"), (REPOS, "team/web:reporter")],
        ),
        (
            "--use clone --group team:developer",
            &[(PERMISSIONS, "-"), (GROUPS, "team:developer")],
        ),
    ] {
        let (token, stderr) = env.create("bob", rest).await;
        assert!(!stderr.contains("warning"), "{rest}: {stderr}");
        let row = env.row("bob", &token);
        for &(column, value) in columns {
            assert_eq!(row[column], value, "{rest}: {row:?}");
        }
    }
    let (agent, _) = env.create("bob", "--use agent").await;
    assert!(agent.api.unwrap().adds_created);

    let (older, stderr) = env.create("bob", "--scope repo:read --repo team/web:reporter").await;
    assert!(stderr.contains("warning: the names of --scope"), "{stderr}");
    assert_eq!(
        env.row("bob", &older)[PERMISSIONS],
        "contents:read,merge_requests:read,releases:read"
    );
}

#[tokio::test]
async fn create_refuses_what_was_not_said_or_no_token_gets() {
    let env = Env::new().await;
    for (rest, why) in [
        ("--permission packages:read", "needs --packages-in NAMESPACE"),
        ("--permission groups:read", "needs --groups-in GROUP"),
        ("--use packages", "needs --packages-in NAMESPACE"),
        (
            "--permission groups:read --groups-in ops",
            "'bob' is in no namespace called 'ops'",
        ),
        ("--permission contents:read --packages-in team", "need packages:read"),
        ("--permission contents:read --groups-anywhere", "need groups:read"),
        ("--group ops:reporter", "'bob' is in no namespace called 'ops'"),
        ("--group team:reporter --group team:owner", "names 'team' twice"),
        ("--group team:guest", "reporter at least"),
        ("--group team", "is not NAMESPACE:PERMISSION"),
        ("--permission contents:read", "needs at least one repo"),
        ("--permission admin_users:read", "only the token of an instance admin"),
        ("--permission members:write --group team:owner", "no request uses it"),
        ("--permission contents:admin", "unknown permission"),
        (
            "--permission contents:read --permission contents:write",
            "names a resource twice",
        ),
        ("--permission repo:create --scope repo:read", "give only one of them"),
        ("--use gq --permission repo:create", "give only one of them"),
        ("--use everything", "unknown use"),
        ("--use clone", "needs at least one repo"),
        (
            "--use clone --repo team/web:developer --add-created",
            "--add-created needs",
        ),
        (
            "--group team:reporter --create-in team",
            "--create-in needs the permission repo:create",
        ),
    ] {
        let error = env.refused(&format!("token create --user bob --label t --show {rest}"));
        assert!(error.contains(why), "{rest}: {error}");
    }
    assert_eq!(env.ok("token list --user bob").lines().count(), 1);

    env.create("root", "--permission admin_users:read").await;
}

#[tokio::test]
async fn edit_takes_and_adds_and_keeps_the_places_it_does_not_name() {
    let env = Env::new().await;
    let (token, _) = env
        .create(
            "bob",
            "--repo team/web:developer --path team/web:docs --permission contents:write \
             --permission packages:write --packages-in bob",
        )
        .await;
    let uid = token.uid.as_str();
    let edit = |rest: &str| format!("token edit {uid} --user bob {rest}");

    // Taking a permission needs no --yes, and takes the whole resource.
    let done = env.ok(&edit("--remove-permission contents:write"));
    assert!(
        done.contains("permissions: contents:write,packages:write -> packages:write"),
        "{done}"
    );
    let row = env.row("bob", &token);
    assert_eq!(
        (row[PERMISSIONS].as_str(), row[PACKAGES_IN].as_str()),
        ("packages:write", "bob")
    );
    let error = env.refused(&edit("--remove-permission contents:read"));
    assert!(error.contains("doesn't have contents:read"), "{error}");

    // The packages it had stay where they were.
    let more = "--permission packages:write --permission contents:read";
    let error = env.refused(&edit(more));
    assert!(error.contains("--yes"), "{error}");
    env.ok(&edit(&format!("{more} --yes")));
    assert_eq!(env.row("bob", &token)[PACKAGES_IN], "bob");
    let error = env.refused(&edit("--permission contents:read --permission groups:read --yes"));
    assert!(error.contains("needs --groups-in GROUP"), "{error}");
    let error = env.refused(&edit("--permission members:write --yes"));
    assert!(error.contains("no request uses it"), "{error}");
    let error = env.refused(&edit("--permission admin_users:read --yes"));
    assert!(error.contains("instance admin"), "{error}");

    // A repo kept to some paths is not opened whole by a group that holds it.
    let error = env.refused(&edit("--add-group team:reporter --yes"));
    assert!(error.contains("path list"), "{error}");
    assert!(env.stored(&token).await.namespaces.is_empty());

    env.ok(&edit("--whole-repo team/web --yes"));
    let error = env.refused(&edit("--add-group team:reporter"));
    assert!(error.contains("--yes"), "{error}");
    env.ok(&edit("--add-group team:reporter --yes"));
    env.ok(&edit("--add-group bob:owner --yes"));
    let mut groups: Vec<_> = env.row("bob", &token)[GROUPS].split(',').map(str::to_string).collect();
    groups.sort();
    assert_eq!(groups, ["bob:owner", "team:reporter"]);
    env.ok(&edit("--group team:reporter"));
    assert_eq!(env.row("bob", &token)[GROUPS], "team:reporter");
}

#[tokio::test]
async fn renew_moves_the_expiry_within_the_limits_of_the_token() {
    let env = Env::new().await;
    let (token, _) = env.create("bob", "--permission repo:create --expires-days 10").await;
    let uid = token.uid.as_str();
    let renew = |rest: &str| format!("token renew {uid} --user bob{rest}");

    let done = env.ok(&renew(""));
    assert!(done.contains("renewed: expires_at: "), "{done}");
    let renewed = env.stored(&token).await;
    assert!(renewed.expires_at > token.expires_at);
    assert_eq!(renewed.api, token.api);
    let audit = env.instance.ctx().await;
    let entries = gitquarry_core::storage::audit::list_recent(&audit.backend(), &audit.cipher)
        .await
        .unwrap();
    assert!(
        entries
            .iter()
            .any(|entry| entry.action == "pat.renew" && entry.target == uid)
    );

    let error = env.refused(&renew(" --expires-days 91"));
    assert!(error.contains("at most 90 days"), "{error}");
    let error = env.refused(&format!("token renew {uid} --user root"));
    assert!(error.contains("has no token"), "{error}");
    let error = env.refused(&renew(" --no-expiry"));
    assert!(error.contains("unexpected argument"), "{error}");

    // What an edit cut it to is the latest a renewal takes it.
    env.ok(&format!("token edit {uid} --user bob --expires-days 5"));
    let cut = env.stored(&token).await.expires_at;
    env.ok(&renew(""));
    assert_eq!(env.stored(&token).await.expires_at, cut);
    let error = env.refused(&renew(" --expires-days 20"));
    assert!(error.contains("no token renews it past that"), "{error}");
}

#[tokio::test]
async fn renew_refuses_the_admin_token_of_a_former_admin() {
    let env = Env::new().await;
    gitquarry_test_support::user(&env.ctx, "carol", true).await;
    let (token, _) = env.create("carol", "--permission admin_users:read").await;
    let backend = env.ctx.backend();
    let (carol, etag) = access::get_user(backend.as_ref(), &env.ctx.cipher, "carol")
        .await
        .unwrap();
    let mut carol = carol.unwrap();
    carol.is_admin = false;
    let _ = access::put_user(backend.as_ref(), &env.ctx.cipher, &carol, etag.as_deref())
        .await
        .unwrap();

    let error = env.refused(&format!("token renew {} --user carol", token.uid));
    assert!(error.contains("only the token of an instance admin"), "{error}");
    assert_eq!(env.stored(&token).await.expires_at, token.expires_at);
}

#[test]
fn help_names_every_permission_and_use_there_is() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::new(dir.path(), "");
    let help = instance.ok(&["token", "--help"], "");
    for entry in CATALOGUE.iter().filter(|entry| entry.available) {
        let (resource, _) = entry.name.split_once(':').unwrap();
        assert!(
            help.contains(entry.name) || help.contains(&format!("{resource}:")),
            "{}",
            entry.name
        );
    }
    for used in USES {
        assert!(help.contains(&format!("  {} ", used.name)), "{}", used.name);
    }
}

#[tokio::test]
async fn a_server_deletes_at_its_start_what_expired_long_ago() {
    let env = Env::new().await;
    let (bob, _) = access::get_user(env.ctx.backend().as_ref(), &env.ctx.cipher, "bob")
        .await
        .unwrap();
    let bob = bob.unwrap().uid;
    let web = env.ctx.resolve_repo("team/web").await.unwrap().unwrap().uid;
    let tokens = git_tokens(&env.ctx, &bob, &web, 2).await;
    let [old, recent] = tokens.as_slice() else {
        panic!("two tokens");
    };
    expired_days_ago(&env.ctx, &old.uid, 90).await;
    expired_days_ago(&env.ctx, &recent.uid, 89).await;
    let _server = Server::start(&env.instance, free_port());
    let deadline = Instant::now() + Duration::from_secs(120);
    let audited = loop {
        let ctx = env.instance.ctx().await;
        let trail = audit::list_recent(&ctx.backend(), &ctx.cipher).await.unwrap();
        if let Some(entry) = trail.into_iter().find(|entry| entry.action == "pat.expire") {
            break entry;
        }
        assert!(Instant::now() < deadline, "the server never deleted it");
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    assert_eq!(audited.target, old.uid.as_str());
    let list = env.ok("token list --user bob");
    assert!(!list.contains(old.uid.as_str()), "{list}");
    assert!(list.contains(recent.uid.as_str()), "{list}");
}

#[tokio::test]
async fn create_is_refused_to_an_account_with_a_hundred_tokens() {
    let env = Env::new().await;
    let (bob, _) = access::get_user(env.ctx.backend().as_ref(), &env.ctx.cipher, "bob")
        .await
        .unwrap();
    let web = env.ctx.resolve_repo("team/web").await.unwrap().unwrap().uid;
    git_tokens(&env.ctx, &bob.unwrap().uid, &web, 99).await;
    env.create("bob", "--repo team/web:reporter").await;

    let refused = env.refused("token create --user bob --label t --show --repo team/web:reporter");
    assert!(refused.contains("already has 100 tokens"), "{refused}");
    let how = "gitquarry token revoke UID --user NAME";
    assert!(refused.contains(how), "{refused}");
}
