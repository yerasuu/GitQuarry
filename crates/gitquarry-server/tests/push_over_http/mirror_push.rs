//! The git a mirror runs, publishing into a GitQuarry server.

use super::{branches_in_bucket, new_repo};
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::pat::{self, Lifetime};
use gitquarry_core::auth::entities::Permission;
use gitquarry_mirror_external::git_remote::{ls_remote_refs, push_to_remote_url};
use gitquarry_test_support::Work;
use std::collections::BTreeMap;

#[tokio::test]
async fn a_mirror_publishes_to_another_instance_with_a_token_of_it() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, url) = new_repo(dir.path()).await;
    // A mirror's url holds no credential, unlike the one the other tests push to.
    let url = format!("http://{}", url.split_once('@').unwrap().1);
    let repo = ctx.resolve_repo("alice/proj").await.unwrap().unwrap();
    let (alice, _) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, "alice")
        .await
        .unwrap();
    let alice = alice.unwrap().uid;
    let token = async |ceiling: Permission| {
        let scopes = BTreeMap::from([(repo.uid.clone(), ceiling)]);
        let created = pat::create(&ctx, &alice, "mirror", scopes, Lifetime::Default).await;
        created.unwrap().unwrap().1
    };
    let writer = token(Permission::Developer).await;
    let reader = token(Permission::Reporter).await;
    let work = Work::new().await;
    let sha = work.commit(&[("a.txt", "one\n")], "first").await;
    let push = |token: String| {
        let (git_dir, url) = (work.git_dir(), url.as_str());
        async move {
            let refspecs = ["refs/heads/main:refs/heads/main".to_string()];
            push_to_remote_url(&git_dir, url, &token, &refspecs, None).await
        }
    };

    push(writer.clone()).await.unwrap();
    let refs = ls_remote_refs(&url, &writer).await.unwrap();
    assert_eq!(refs.get("refs/heads/main"), Some(&sha));

    work.commit(&[("a.txt", "two\n")], "second").await;
    assert!(push(reader).await.is_err());
    assert!(push(format!("gqpat_{}", "0".repeat(40))).await.is_err());
    let refs = ls_remote_refs(&url, &writer).await.unwrap();
    assert_eq!(refs.get("refs/heads/main"), Some(&sha));
    assert_eq!(branches_in_bucket(&ctx).await.1, ["refs/heads/main"]);
}
