//! The SIGTERM drain of the real `gitquarry-tracker` binary: a request in flight finishes
//! and the process exits 0 within the grace, no new connection is accepted
//! meanwhile, a request past the grace is cut, and a second signal doesn't wait.

use gitquarry_test_support::module_process::{HeldRequest, ModuleProcess};
use std::time::{Duration, Instant};

const EXE: &str = env!("CARGO_BIN_EXE_gitquarry-tracker");
const CONFIG_ENV: &str = "GITQUARRY_TRACKER_CONFIG";

fn start(dir: &std::path::Path, grace: u64) -> ModuleProcess {
    ModuleProcess::start(
        EXE,
        CONFIG_ENV,
        dir,
        "http://127.0.0.1:1/_internal",
        &format!("shutdown_grace_secs = {grace}"),
    )
}

/// A request whose body is half sent, so the server holds it until `finish`.
fn hold(port: u16) -> HeldRequest {
    // The `Json` extractor reads the whole body before the handler runs and
    // rejects this one, and a push isn't asked of core first as the other writes
    // are, so no core is needed to complete the request.
    HeldRequest::open(
        port,
        "POST",
        "/_internal/tracker/merge-request-referenced",
        "Content-Type: application/json\r\n",
        br#"{"nope":true}"#,
        5,
    )
}

#[test]
fn a_request_in_flight_finishes_and_the_process_exits_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let mut module = start(dir.path(), 30);
    let held = hold(module.port);
    held.wait_served(module.pid());

    module.sigterm();
    module.wait_refusing();
    assert!(module.is_running(), "exited before the request finished");

    let response = held.finish();
    assert!(
        response.starts_with("HTTP/1.1 422"),
        "no answer: {response:?}\n{}",
        module.log()
    );
    let began = Instant::now();
    let status = module.wait_exit(Duration::from_secs(5));
    assert!(status.success(), "{}", module.log());
    assert!(began.elapsed() < Duration::from_secs(5));
    assert!(
        module.log().contains("drain finished, nothing was cut"),
        "{}",
        module.log()
    );
    ModuleProcess::assert_no_process_left(dir.path());
}

#[test]
fn a_request_past_the_grace_is_cut_and_the_process_exits() {
    let dir = tempfile::tempdir().unwrap();
    let mut module = start(dir.path(), 1);
    let held = hold(module.port);
    held.wait_served(module.pid());

    let began = Instant::now();
    module.sigterm();
    let status = module.wait_exit(Duration::from_secs(8));
    assert!(status.success(), "{}", module.log());
    assert!(began.elapsed() >= Duration::from_millis(900), "didn't give the grace");
    assert!(held.response_without_finishing(Duration::from_secs(2)).is_empty());
    assert!(module.log().contains("drain grace expired"), "{}", module.log());
    ModuleProcess::assert_no_process_left(dir.path());
}

#[test]
fn a_second_signal_exits_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let mut module = start(dir.path(), 60);
    let held = hold(module.port);
    held.wait_served(module.pid());

    module.sigterm();
    module.wait_refusing();
    module.sigterm();
    let status = module.wait_exit(Duration::from_secs(5));
    assert_eq!(status.code(), Some(1), "{}", module.log());
    assert!(module.log().contains("second shutdown signal"), "{}", module.log());
    ModuleProcess::assert_no_process_left(dir.path());
}

#[test]
fn a_module_nobody_reads_the_log_of_stops_on_a_signal() {
    let dir = tempfile::tempdir().unwrap();
    ModuleProcess::assert_stops_without_a_log_reader(EXE, CONFIG_ENV, dir.path(), "");
}

/// The bucket takes the connection and never answers.
#[test]
fn a_module_that_waits_for_its_bucket_stops_on_a_signal() {
    let dir = tempfile::tempdir().unwrap();
    let (mut module, _bucket) = ModuleProcess::start_on_a_silent_bucket(EXE, CONFIG_ENV, dir.path(), "");

    module.sigterm();

    let status = module.wait_exit(Duration::from_secs(5));
    assert!(status.success(), "{}", module.log());
}

/// Whoever runs the process can restart it or alert on its exit, which one
/// that waits for good never gives.
#[test]
#[ignore = "waits out the two minutes a call to the bucket is given"]
fn a_module_whose_bucket_never_answers_gives_up() {
    let dir = tempfile::tempdir().unwrap();
    let (mut module, _bucket) = ModuleProcess::start_on_a_silent_bucket(EXE, CONFIG_ENV, dir.path(), "");

    let status = module.wait_exit(Duration::from_secs(180));

    assert_eq!(status.code(), Some(1), "{}", module.log());
    assert!(module.log().contains("didn't answer within"), "{}", module.log());
}
