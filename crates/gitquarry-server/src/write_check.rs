//! Finds out at startup that the bucket takes no writes. Reads work all the same, so
//! the server would look healthy until somebody's push fails.

use gitquarry_wire::without_contents;
use s3db::{BackendConfig, Cas};
use tracing::warn;

/// Under the prefix where `s3db` tries the endpoint out, which a backup skips. Nothing is
/// ever stored here.
const KEY: &str = ".conf/s3-delete-probe/startup";

/// No object has it.
const NO_VERSION: &str = "\"00000000000000000000000000000000\"";

/// Warns if a write to the bucket fails, and why. It never stops the server: one over a
/// replica, with credentials that may only read, is there to be read.
///
/// `s3db` checks that the endpoint honours conditional writes before the first one. This
/// makes that one a replacement of an object that isn't there, so it stores nothing. It
/// goes around the server's own backend, whose spool would keep a write that got no answer.
pub(crate) async fn warn_if_refused(bucket: BackendConfig) {
    if matches!(bucket, BackendConfig::Local(_)) {
        return;
    }
    let written = match gitquarry_config::open_bucket(&bucket) {
        Ok(backend) => backend.put_cas(KEY, Vec::new(), Some(NO_VERSION)).await,
        Err(e) => Err(e),
    };
    match written {
        Ok(Cas::Ok | Cas::Conflict) => {}
        Err(e) => warn!(
            cause = %without_contents(&e),
            "a test write to the bucket failed: until that is fixed the server can be read from, and pushes and any \
             other change fail (see \"What the bucket has to allow\" in docs/configuration.md)"
        ),
    }
}
