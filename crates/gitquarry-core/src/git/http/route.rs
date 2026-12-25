//! Which paths are git or Git LFS endpoints, and whether a client is asking.

use super::ClientError;
use super::auth::basic_credentials;
use crate::validate;
use anyhow::Result;
use axum::extract::Request;
use axum::http::{Method, header};

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Kind {
    InfoRefs,
    UploadPack,
    ReceivePack,
    LfsBatch,
    LfsObject,
    LfsLocks,
    LfsLocksVerify,
    LfsLockUnlock,
}

impl Kind {
    pub(super) fn valid_method(self, method: &Method) -> bool {
        match self {
            Kind::InfoRefs => method == Method::GET,
            Kind::UploadPack | Kind::ReceivePack | Kind::LfsBatch => method == Method::POST,
            Kind::LfsObject => method == Method::GET || method == Method::PUT,
            Kind::LfsLocks => method == Method::GET || method == Method::POST,
            Kind::LfsLocksVerify | Kind::LfsLockUnlock => method == Method::POST,
        }
    }
}

const LFS_OBJECTS_INFIX: &str = "/info/lfs/objects/";

const LFS_LOCKS_INFIX: &str = "/info/lfs/locks/";

/// Strips a known git-smart-HTTP or Git LFS suffix off `path`, returning the
/// repo name (not yet sanitized), which endpoint it is, and (for
/// [`Kind::LfsObject`] only) the requested oid — `None` for every other
/// path, which the browsing UI handles as before.
pub(super) fn classify(path: &str) -> Option<(&str, Kind, Option<&str>)> {
    for (suffix, kind) in [
        ("/info/refs", Kind::InfoRefs),
        ("/git-upload-pack", Kind::UploadPack),
        ("/git-receive-pack", Kind::ReceivePack),
        ("/info/lfs/objects/batch", Kind::LfsBatch),
        ("/info/lfs/locks/verify", Kind::LfsLocksVerify),
        ("/info/lfs/locks", Kind::LfsLocks),
    ] {
        if let Some(rest) = path.strip_suffix(suffix) {
            let repo = rest.strip_prefix('/').unwrap_or(rest);
            if !repo.is_empty() {
                return Some((repo, kind, None));
            }
        }
    }
    // The oid/lock-id is a variable trailing segment, so it can't join the
    // `strip_suffix` loop above — found via the last occurrence of the
    // fixed infix instead (a repo name containing this exact substring as a
    // real path segment is an accepted, harmless ambiguity — same class
    // this module's own doc comment already calls out for the git suffixes).
    if let Some((repo, oid)) = extract_variable_segment(path, LFS_OBJECTS_INFIX, "") {
        return Some((repo, Kind::LfsObject, Some(oid)));
    }
    if let Some((repo, id)) = extract_variable_segment(path, LFS_LOCKS_INFIX, "/unlock") {
        return Some((repo, Kind::LfsLockUnlock, Some(id)));
    }
    None
}

/// Whether a `POST` to `path` is a clone or a fetch.
pub(crate) fn is_fetch(path: &str) -> bool {
    matches!(classify(path), Some((_, Kind::UploadPack, _)))
}

/// Shared by the two variable-trailing-segment cases above: `infix`'s last
/// occurrence splits off the repo name, and whatever's left after it (minus
/// `trailing`, stripped from the end if non-empty) is the segment — rejected
/// if empty or itself contains a `/` (would mean a further, unexpected path
/// segment, not a bare id).
fn extract_variable_segment<'a>(path: &'a str, infix: &str, trailing: &str) -> Option<(&'a str, &'a str)> {
    let idx = path.rfind(infix)?;
    let (head, tail) = path.split_at(idx);
    let after_infix = &tail[infix.len()..];
    let var = if trailing.is_empty() {
        after_infix
    } else {
        after_infix.strip_suffix(trailing)?
    };
    if var.is_empty() || var.contains('/') {
        return None;
    }
    let repo = head.strip_prefix('/').unwrap_or(head);
    (!repo.is_empty()).then_some((repo, var))
}

/// Whether a request [`classify`] matched comes from a git or git-lfs client.
/// The suffix alone doesn't say so: the browsing UI has pages whose path can
/// end the same way (a file named `info/refs` under
/// `/owner/repo/blob/main/`), and those must still reach it. Decided from the
/// request and never from whether the repo exists, which the answer must not
/// give away.
pub(super) fn speaks_git(kind: Kind, oid: Option<&str>, req: &Request) -> bool {
    // No page is ever asked for with Basic credentials.
    if basic_credentials(req.headers()).is_some() || req.method() != Method::GET {
        return true;
    }
    match kind {
        Kind::InfoRefs => advertised_subcommand(req.uri().query()).is_ok(),
        Kind::LfsObject => oid.is_some_and(|oid| validate::validate_lfs_oid(oid).is_ok()),
        // The LFS spec has clients send this on every call to the API
        // (<https://github.com/git-lfs/git-lfs/blob/main/docs/api/server-discovery.md>);
        // a browser never does.
        _ => req
            .headers()
            .get(header::ACCEPT)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|accept| accept.contains("application/vnd.git-lfs")),
    }
}

/// The `git <subcommand>` an `info/refs?service=` query asks to advertise.
pub(super) fn advertised_subcommand(query: Option<&str>) -> Result<&'static str, ClientError> {
    match query_param(query.unwrap_or(""), "service") {
        Some("git-upload-pack") => Ok("upload-pack"),
        Some("git-receive-pack") => Ok("receive-pack"),
        Some(_) => Err(ClientError::BadRequest("unsupported service")),
        None => Err(ClientError::BadRequest("missing ?service=")),
    }
}

pub(super) fn query_param<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == key).then_some(v)
    })
}
