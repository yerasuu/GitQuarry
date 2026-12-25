use gitquarry_core::storage::remote::*;
use gitquarry_core::storage::{Backend, Cas, put_json};
use gitquarry_test_support::{backend, cipher};
use serde::Serialize;
use std::sync::Arc;

const PREFIX: &str = "repos/alice/proj";

fn catalog() -> PackCatalog {
    PackCatalog {
        format: PACK_CATALOG_FORMAT,
        generation: 3,
        packs: vec![CatalogPack {
            name: "pack-abc".to_string(),
            pack_bytes: 1200,
            idx_bytes: 300,
            kind: PackKind::Geometric,
            tier: PackTier::Base,
            created_at: 1_766_000_000,
        }],
        retired: vec![RetiredPack {
            name: "pack-old".to_string(),
            bytes: 900,
            retired_at: 1_766_000_100,
        }],
    }
}

async fn put_sealed<T: Serialize>(backend: &Arc<dyn Backend>, key: &str, value: &T) {
    let outcome = put_json(backend.as_ref(), key, value, None, &cipher()).await.unwrap();
    assert!(matches!(outcome, Cas::Ok));
}

fn catalog_key(prefix: &str) -> String {
    format!("{prefix}/{PACK_CATALOG_SUFFIX}")
}

#[tokio::test]
async fn a_repo_without_a_catalog_reads_as_none() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let remote = Remote::new(backend.clone(), PREFIX.to_string(), cipher());
    let _ = remote.put_manifest(&Manifest::default(), None).await.unwrap();

    assert!(remote.get_pack_catalog().await.unwrap().is_none());
}

#[tokio::test]
async fn a_sealed_catalog_reads_back_with_its_etag() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let remote = Remote::new(backend.clone(), PREFIX.to_string(), cipher());
    put_sealed(&backend, &catalog_key(PREFIX), &catalog()).await;

    let (read, etag) = remote.get_pack_catalog().await.unwrap().unwrap();
    assert_eq!(read, catalog());
    assert_eq!(Some(etag), backend.get(&catalog_key(PREFIX)).await.unwrap().1);
}

#[tokio::test]
async fn an_unknown_format_is_a_hard_error() {
    #[derive(Serialize)]
    struct Future {
        format: u32,
        generation: u64,
        shards: Vec<String>,
    }
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let remote = Remote::new(backend.clone(), PREFIX.to_string(), cipher());
    let future = Future {
        format: PACK_CATALOG_FORMAT + 1,
        generation: 1,
        shards: vec!["x".to_string()],
    };
    put_sealed(&backend, &catalog_key(PREFIX), &future).await;

    let err = remote.get_pack_catalog().await.unwrap_err();
    let unsupported = err
        .downcast_ref::<UnsupportedPackCatalog>()
        .unwrap_or_else(|| panic!("{err:#}"));
    assert_eq!(unsupported.found, Some(PACK_CATALOG_FORMAT + 1));
}

#[tokio::test]
async fn a_catalog_without_format_is_a_hard_error() {
    #[derive(Serialize)]
    struct NoFormat {
        generation: u64,
    }
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let remote = Remote::new(backend.clone(), PREFIX.to_string(), cipher());
    put_sealed(&backend, &catalog_key(PREFIX), &NoFormat { generation: 1 }).await;

    let err = remote.get_pack_catalog().await.unwrap_err();
    assert_eq!(err.downcast_ref::<UnsupportedPackCatalog>().unwrap().found, None);
}

/// The AAD is the object's key: a catalog moved from another repo's key
/// must not open here, and must not read as "no catalog" either.
#[tokio::test]
async fn a_catalog_sealed_under_another_key_does_not_open() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let remote = Remote::new(backend.clone(), PREFIX.to_string(), cipher());
    let other = catalog_key("repos/bob/proj");
    put_sealed(&backend, &other, &catalog()).await;
    let (sealed, _) = backend.get(&other).await.unwrap();
    assert!(matches!(
        backend.put_cas(&catalog_key(PREFIX), sealed, None).await.unwrap(),
        Cas::Ok
    ));

    assert!(remote.get_pack_catalog().await.is_err());
}

#[tokio::test]
async fn copy_contents_to_reseals_the_catalog_under_the_new_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let src = Remote::new(backend.clone(), PREFIX.to_string(), cipher());
    let dest = Remote::new(backend.clone(), "repos/bob/proj".to_string(), cipher());
    let _ = src.put_manifest(&Manifest::default(), None).await.unwrap();
    put_sealed(&backend, &catalog_key(PREFIX), &catalog()).await;

    src.copy_contents_to(&dest, |_| true).await.unwrap();

    assert_eq!(dest.get_pack_catalog().await.unwrap().unwrap().0, catalog());
}

/// A pack that fails to copy stops the copy before the catalog, so the destination never names a pack it lacks.
#[tokio::test]
async fn copy_contents_to_writes_no_catalog_when_a_pack_fails() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let src = Remote::new(backend.clone(), PREFIX.to_string(), cipher());
    let dest = Remote::new(backend.clone(), "repos/bob/proj".to_string(), cipher());
    let _ = src.put_manifest(&Manifest::default(), None).await.unwrap();
    put_sealed(&backend, &catalog_key(PREFIX), &catalog()).await;
    let corrupt = format!("{PREFIX}/objects/pack/pack-abc.pack");
    assert!(matches!(
        backend.put_cas(&corrupt, b"not sealed".to_vec(), None).await.unwrap(),
        Cas::Ok
    ));

    assert!(src.copy_contents_to(&dest, |_| true).await.is_err());

    assert!(dest.get_pack_catalog().await.unwrap().is_none());
    assert_eq!(dest.get_manifest().await.unwrap().1, None);
}
