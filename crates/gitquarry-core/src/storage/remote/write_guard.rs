use anyhow::Result;
use futures::future::BoxFuture;
use std::fmt;
use std::sync::Arc;

/// Whether whoever asked for a write still may make it, asked again right before the write that
/// publishes it: [`super::Remote::guarded_by`]. Packing and uploading what the write needs can take
/// hours after the request was let in.
///
/// A check has to read what is stored at that moment, past every cache. It answers [`AccessLost`] for
/// a refusal; any other error stops the write too.
#[derive(Clone)]
pub struct WriteGuard(Arc<dyn Fn() -> BoxFuture<'static, Result<()>> + Send + Sync>);

impl WriteGuard {
    pub fn new<F>(check: impl Fn() -> F + Send + Sync + 'static) -> Self
    where
        F: Future<Output = Result<()>> + Send + 'static,
    {
        WriteGuard(Arc::new(move || Box::pin(check())))
    }

    /// # Errors
    ///
    /// [`AccessLost`], or it couldn't be told.
    pub async fn check(&self) -> Result<()> {
        (self.0)().await
    }
}

impl fmt::Debug for WriteGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("WriteGuard")
    }
}

/// Why a [`WriteGuard`] refused a write, of which nothing was published. `Display` is a sentence for
/// whoever sent it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessLost {
    /// The session, password, token or key no longer counts, or its account is gone.
    Credential,
    /// The repo was deleted, or can't be seen any more.
    Repo,
    Permission,
    Archived,
    /// Federation can't say whether its token still counts.
    Unchecked,
}

impl fmt::Display for AccessLost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            AccessLost::Credential => "nothing was written: the credential of this request is no longer valid",
            AccessLost::Repo => "nothing was written: the repo is gone",
            AccessLost::Permission => "nothing was written: the permission for it was taken away",
            AccessLost::Archived => "nothing was written: the repo is archived",
            AccessLost::Unchecked => "nothing was written: the token can't be checked right now, try again later",
        })
    }
}

impl std::error::Error for AccessLost {}

impl AccessLost {
    pub fn of(err: &anyhow::Error) -> Option<AccessLost> {
        err.downcast_ref().copied()
    }
}
