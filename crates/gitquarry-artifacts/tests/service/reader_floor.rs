//! `gitquarry-artifacts` on a bucket that a later release has written to.

use gitquarry_test_support::module_process::ModuleProcess;

#[tokio::test(flavor = "multi_thread")]
async fn a_bucket_above_this_release_is_refused_without_writing() {
    let dir = tempfile::tempdir().unwrap();
    ModuleProcess::assert_honours_the_reader_floor(
        env!("CARGO_BIN_EXE_gitquarry-artifacts"),
        "GITQUARRY_ARTIFACTS_CONFIG",
        dir.path(),
        "",
    )
    .await;
}
