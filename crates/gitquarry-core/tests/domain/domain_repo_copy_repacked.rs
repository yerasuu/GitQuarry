//! `domain::repo::fork` and `create_from_template` of a repo that another
//! process repacks, pushes to or purges during the copy.

use anyhow::Result;
use gitquarry_core::app::{AppContext, Locks, ResolvedRepo};
use gitquarry_core::domain::{release, repo};
use gitquarry_core::maintenance::repack::{RepackOutcome, repack_repo};
use gitquarry_core::storage::entities::{OwnerRef, RepoConfig};
use gitquarry_core::storage::remote::{AssetMeta, ReleaseMeta, unique_asset_object};
use gitquarry_core::storage::settings::{put_repo_config, resolve_repo_name};
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Cas, list_all_keys};
use gitquarry_core::{git, mirror};
use gitquarry_i18n::Locale;
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::{Work, ctx};
use std::path::Path;
use std::sync::Arc;

const MAIN: &str = "refs/heads/main";
/// The claim on `bob/copy`, in base64: written once the source is known to be
/// there, and before anything of it is copied.
const DEST_CLAIM: &str = ".conf/index/repo-name/Ym9iL2NvcHk.json";

#[derive(Clone, Copy, Debug)]
enum Copy {
    Fork,
    FromTemplate,
}

const COPIES: [Copy; 2] = [Copy::Fork, Copy::FromTemplate];

impl Copy {
    /// Copies `alice/repo` to `bob/copy`.
    async fn make(self, ctx: &AppContext) -> Result<Option<ResolvedRepo>> {
        let source = ctx.resolve_repo("alice/repo").await?.unwrap();
        let bob = OwnerRef::User(Uid::from("u-bob".to_string()));
        match self {
            Copy::Fork => repo::fork(ctx, &source, "bob/copy", None, bob, "bob", Locale::En).await,
            Copy::FromTemplate => {
                repo::create_from_template(ctx, &source, "bob/copy", None, bob, "bob", Locale::En).await
            }
        }
    }
}

/// `alice/repo`, a template with two packs. `main` is at `head`, and only the
/// first pack has `former`, which no ref reaches any more.
struct Source {
    dir: tempfile::TempDir,
    ctx: AppContext,
    repo: ResolvedRepo,
    head: String,
    former: String,
}

impl Source {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path());
        let repo = gitquarry_test_support::repo(&ctx, "alice/repo").await;
        let run = gitquarry_test_support::git;
        let work = Work::new().await;
        work.commit(&[("a.txt", "a\n")], "first").await;
        run(work.path(), &["checkout", "-q", "-b", "side"]).await;
        let former = work.commit(&[("side.txt", "side\n")], "side").await;
        work.push(&repo, MAIN).await;
        run(work.path(), &["checkout", "-q", "main"]).await;
        run(work.path(), &["branch", "-q", "-D", "side"]).await;
        let head = work.commit(&[("b.txt", "b\n")], "second").await;
        work.push(&repo, MAIN).await;
        let source = Source {
            dir,
            ctx,
            repo,
            head,
            former,
        };
        source.edit_config(|config| config.is_template = true).await;
        source
    }

    async fn edit_config(&self, edit: impl FnOnce(&mut RepoConfig)) {
        edit_config(&self.elsewhere(), &self.repo.uid, edit).await;
    }

    /// Another process on the same bucket.
    fn elsewhere(&self) -> AppContext {
        AppContext {
            backend: self.ctx.backend(),
            cipher: Arc::clone(&self.ctx.cipher),
            ..ctx(&self.dir.path().join("elsewhere"))
        }
    }

    /// A server that sees `change` land right before that `call` on `key`, after
    /// `skips` others.
    fn server(
        &self,
        (call, key, skips): (Before, String, usize),
        change: impl Future<Output = ()> + Send + 'static,
    ) -> (AppContext, Arc<Interrupted>) {
        let bucket = Arc::new(Interrupted::new(self.ctx.backend(), call, key, change).skipping(skips));
        let server = AppContext {
            backend: Arc::clone(&bucket) as _,
            cipher: Arc::clone(&self.ctx.cipher),
            ..ctx(&self.dir.path().join("server"))
        };
        (server, bucket)
    }

    fn key(&self, suffix: &str) -> String {
        format!("repos/{}/{suffix}", self.repo.uid)
    }

    /// The moments of a copy at which a repack matters: before it, before each of
    /// the files it copies, and between its two looks at the refs.
    async fn moments(&self) -> Vec<(Before, String, usize)> {
        let mut moments = vec![(Before::Put, DEST_CLAIM.to_string(), 0)];
        let files = list_all_keys(self.ctx.backend.as_ref(), &self.key("objects/pack/")).await;
        moments.extend(files.unwrap().into_iter().map(|key| (Before::Download, key, 0)));
        moments.push((Before::Download, self.key("refs.json"), 1));
        assert_eq!(moments.len(), 1 + 4 + 1);
        moments
    }

    /// `copy` has the packs that the source has now and nothing else of git, with
    /// `main` at `head`, and a clone of it is whole.
    async fn assert_copied(&self, copy: &ResolvedRepo, head: &str, case: &str) {
        let backend = self.ctx.backend();
        let packs = async |uid: &Uid| {
            let prefix = format!("repos/{uid}/objects/pack/");
            let mut names: Vec<_> = list_all_keys(backend.as_ref(), &prefix)
                .await
                .unwrap()
                .into_iter()
                .map(|key| key[prefix.len()..].to_string())
                .collect();
            names.sort();
            names
        };
        assert_eq!(packs(&copy.uid).await, packs(&self.repo.uid).await, "{case}");
        let remote = self.ctx.remote_for_uid(&copy.uid);
        assert_eq!(remote.get_manifest().await.unwrap().0.refs[MAIN], head, "{case}");
        let clone = tempfile::tempdir().unwrap();
        git::init_bare(clone.path(), git::ObjectFormat::Sha1).await.unwrap();
        mirror::sync_bare_repo_from_s3(&remote, clone.path()).await.unwrap();
        assert!(git::objects_complete(clone.path(), head).await.unwrap(), "{case}");
    }

    /// Nothing but the source is in the bucket, and `bob/copy` can be made again.
    async fn assert_nothing_left(&self, case: &str) {
        let source = self.key("");
        let mut left = list_all_keys(self.ctx.backend.as_ref(), "repos/").await.unwrap();
        left.retain(|key| !key.starts_with(&source));
        assert_eq!(left, Vec::<String>::new(), "{case}");
        let name = resolve_repo_name(self.ctx.backend.as_ref(), &self.ctx.cipher, "bob/copy").await;
        assert!(name.unwrap().is_none(), "{case}");
    }
}

async fn edit_config(ctx: &AppContext, uid: &Uid, edit: impl FnOnce(&mut RepoConfig)) {
    let (mut config, etag) = ctx.remote_for_uid(uid).get_repo_config().await.unwrap();
    edit(&mut config);
    let stored = put_repo_config(
        ctx.backend.as_ref(),
        uid.as_str(),
        &config,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await;
    assert_eq!(stored.unwrap(), Cas::Ok);
}

/// What `gitquarry repack` does. On a thread of its own, as its future can't be
/// proved `Send`.
async fn repack(ctx: AppContext, uid: Uid) {
    let runtime = tokio::runtime::Handle::current();
    let repack = move || {
        runtime.block_on(repack_repo(
            &ctx.backend,
            &ctx.cipher,
            &uid,
            git::DEFAULT_MAX_PACK_SIZE_BYTES,
            &Locks::default(),
            async |_, _, _| Ok(Vec::new()),
        ))
    };
    let outcome = tokio::task::spawn_blocking(repack).await.unwrap().unwrap();
    assert!(matches!(outcome, RepackOutcome::Repacked { .. }), "{outcome:?}");
}

#[tokio::test]
async fn a_repo_repacked_while_it_is_copied_is_copied_whole() {
    for copy in COPIES {
        for moment in 0..6 {
            let source = Source::new().await;
            let moment = source.moments().await.swap_remove(moment);
            let case = format!("{copy:?}, {} {}", moment.1, moment.2);
            let (server, bucket) = source.server(moment, repack(source.elsewhere(), source.repo.uid.clone()));

            let copied = copy.make(&server).await.unwrap().unwrap();

            assert!(bucket.happened().await, "{case}");
            source.assert_copied(&copied, &source.head, &case).await;
        }
    }
}

/// No pack has what `main` named before any more, so a copy can only have the
/// refs of after.
#[tokio::test]
async fn a_repo_force_pushed_and_repacked_while_it_is_copied_has_the_refs_of_its_packs() {
    for copy in COPIES {
        for moment in 0..6 {
            let source = Source::new().await;
            let moment = source.moments().await.swap_remove(moment);
            let case = format!("{copy:?}, {} {}", moment.1, moment.2);
            let (elsewhere, uid, to) = (source.elsewhere(), source.repo.uid.clone(), source.former.clone());
            let change = async move {
                let remote = elsewhere.remote_for_uid(&uid);
                let (mut manifest, etag) = remote.get_manifest().await.unwrap();
                manifest.refs.insert(MAIN.to_string(), to);
                let stored = remote.put_manifest(&manifest, etag.as_deref()).await.unwrap();
                assert_eq!(stored, Cas::Ok);
                repack(elsewhere, uid).await;
            };
            let (server, bucket) = source.server(moment, change);

            let copied = copy.make(&server).await.unwrap().unwrap();

            assert!(bucket.happened().await, "{case}");
            source.assert_copied(&copied, &source.former, &case).await;
        }
    }
}

/// A purge claims the repo, then deletes its packs, and its refs last: for a
/// while they name objects that no pack has.
#[tokio::test]
async fn a_repo_purged_while_it_is_copied_leaves_no_copy() {
    for copy in COPIES {
        for moment in 0..6 {
            let source = Source::new().await;
            let moment = source.moments().await.swap_remove(moment);
            let case = format!("{copy:?}, {} {}", moment.1, moment.2);
            let (elsewhere, uid) = (source.elsewhere(), source.repo.uid.clone());
            let packs = source.key("objects/pack/");
            let purge = async move {
                edit_config(&elsewhere, &uid, |config| {
                    config.deleted_at = Some(1);
                    config.purge_started_at = Some(2);
                })
                .await;
                let packs = list_all_keys(elsewhere.backend.as_ref(), &packs).await.unwrap();
                let _ = elsewhere.backend.delete_many(&packs).await.unwrap();
            };
            let (server, bucket) = source.server(moment, purge);

            assert!(copy.make(&server).await.is_err(), "{case}");

            assert!(bucket.happened().await, "{case}");
            source.assert_nothing_left(&case).await;
        }
    }
}

#[tokio::test]
async fn a_pack_that_does_not_open_leaves_no_copy() {
    for copy in COPIES {
        let source = Source::new().await;
        let pack = source.repo.remote.list_pack_names().await.unwrap().swap_remove(0);
        let key = source.key(&format!("objects/pack/{pack}.pack"));
        let (_, etag) = source.ctx.backend.get(&key).await.unwrap();
        let damaged = source
            .ctx
            .backend
            .put_cas(&key, b"damaged".to_vec(), etag.as_deref())
            .await;
        assert_eq!(damaged.unwrap(), Cas::Ok);

        assert!(copy.make(&source.ctx).await.is_err(), "{copy:?}");

        source.assert_nothing_left(&format!("{copy:?}")).await;
    }
}

async fn add_asset(source: &ResolvedRepo, filename: &str, dir: &Path) -> String {
    let object = unique_asset_object(filename);
    let path = dir.join(filename);
    tokio::fs::write(&path, filename).await.unwrap();
    source.remote.upload_asset("v1", &object, &path).await.unwrap();
    let (release, etag) = source.remote.get_release("v1").await.unwrap();
    let mut release = ReleaseMeta {
        tag: "v1".to_string(),
        ..release
    };
    release.assets.push(AssetMeta {
        filename: filename.to_string(),
        size: filename.len() as u64,
        sha256: "0".repeat(64),
        uploaded_at: "2026-12-01T00:00:00Z".to_string(),
        uploaded_by: "alice".to_string(),
        signature: None,
        signature_verified: false,
        object: Some(object.clone()),
    });
    let stored = source.remote.put_release(&release, etag.as_deref()).await.unwrap();
    assert_eq!(stored, Cas::Ok);
    object
}

#[tokio::test]
async fn an_asset_deleted_while_its_repo_is_copied_is_left_out() {
    for copy in COPIES {
        let source = Source::new().await;
        let files = tempfile::tempdir().unwrap();
        let kept = add_asset(&source.repo, "kept.bin", files.path()).await;
        let gone = add_asset(&source.repo, "gone.bin", files.path()).await;
        let elsewhere = source.elsewhere();
        let delete = async move {
            let repo = elsewhere.resolve_repo("alice/repo").await.unwrap().unwrap();
            let _ = release::remove_asset(&repo, "v1", "gone.bin", Locale::En)
                .await
                .unwrap();
        };
        let key = source.key(&format!("releases/v1/assets/{gone}"));
        let (server, bucket) = source.server((Before::Download, key, 0), delete);

        let copied = copy.make(&server).await.unwrap().unwrap();

        assert!(bucket.happened().await, "{copy:?}");
        let (release, _) = copied.remote.get_release("v1").await.unwrap();
        let listed: Vec<_> = release.assets.iter().map(AssetMeta::object_name).collect();
        assert_eq!(listed, [kept.as_str()], "{copy:?}");
        source.assert_copied(&copied, &source.head, "assets").await;
    }
}
