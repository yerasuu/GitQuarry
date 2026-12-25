//! What `gitquarry-federation` does next to a core of another release.

use gitquarry_test_support::module_process::{ModuleProcess, peer_at_another_wire_version};

#[tokio::test(flavor = "multi_thread")]
async fn a_core_at_another_wire_version_is_reported_at_startup() {
    let dir = tempfile::tempdir().unwrap();
    let core = peer_at_another_wire_version().await;
    let mut module = ModuleProcess::start(
        env!("CARGO_BIN_EXE_gitquarry-federation"),
        "GITQUARRY_FEDERATION_CONFIG",
        dir.path(),
        &format!("{core}/_internal"),
        "instance_name = \"old-core\"",
    );
    module.wait_log("gitquarry runs another wire protocol version").await;
    assert!(module.is_running());
}
