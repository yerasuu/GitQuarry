//! Refusing what is hidden after the same reads as what isn't there.
//!
//! A lookup reads on for as long as it finds something, so how long a refusal
//! takes would tell a private repo or group from a name nobody has. The lookup
//! goes through [`EvenReads`], which counts what it asked the bucket for, and a
//! refusal reads [as much again as is missing](EvenReads::fill) from what every
//! lookup of its kind can take at most. Whoever is let in waits for none of it.

use super::Backend;
use super::entities::RepoConfig;
use super::uid::Uid;
use super::uncached::{Tally, latest_tallied};
use crate::app::AppContext;
use crate::auth::access;
use crate::auth::entities::Group;
use anyhow::Result;
use futures::future::try_join_all;
use s3db::Entity;
use s3db::bootstrap::ENCRYPTION_META_KEY;
use std::sync::Arc;

/// What a refusal reads as groups: every level a namespace can have, one more so that
/// there is always a second round of them, and the one that an account's own namespace
/// hasn't got.
const GROUPS: usize = access::MAX_GROUP_DEPTH + 2;

/// The reads of one lookup whose outcome the caller may not be told.
pub struct EvenReads<'a> {
    ctx: &'a AppContext,
    latest: Arc<dyn Backend>,
    tally: Arc<Tally>,
    groups: usize,
    /// How many of those aren't there.
    absent_groups: usize,
}

impl<'a> EvenReads<'a> {
    pub fn new(ctx: &'a AppContext) -> Self {
        let (latest, tally) = latest_tallied(ctx.backend());
        EvenReads {
            ctx,
            latest,
            tally,
            groups: 0,
            absent_groups: 0,
        }
    }

    /// Where the lookup has to read what depends on the outcome: past the caches,
    /// which are only warm for what exists and somebody has just opened. The
    /// caches do take what it reads, so reading that again through
    /// [`AppContext::backend`] costs nothing.
    pub fn backend(&self) -> &dyn Backend {
        self.latest.as_ref()
    }

    /// `read`, with the error of a record that is there and can't be opened or
    /// parsed inside. It exists, so whoever can't see it must not get that error.
    ///
    /// # Errors
    ///
    /// The bucket didn't answer.
    pub async fn read<T>(&self, read: impl Future<Output = Result<T>>) -> Result<Result<T>> {
        match read.await {
            Err(e) if self.tally.take_failed() => Err(e),
            settled => Ok(settled),
        }
    }

    /// Reads the groups that `namespace`, which only the lookup's outcome tells, is
    /// made of, all at once, so that finding the permission it gives reads no more.
    ///
    /// # Errors
    ///
    /// The bucket didn't answer.
    pub async fn read_groups(&mut self, namespace: &str) -> Result<()> {
        let names = access::ancestor_group_names(namespace);
        let keys = names.iter().map(|name| Group::COLLECTION.key(name));
        self.read_round(keys.collect::<Result<Vec<_>>>()?).await
    }

    async fn read_round(&mut self, keys: Vec<String>) -> Result<()> {
        let backend = self.ctx.backend();
        self.groups += keys.len();
        let read = try_join_all(keys.iter().map(|key| backend.get_uncached(key))).await?;
        self.absent_groups += read.iter().filter(|(_, etag)| etag.is_none()).count();
        Ok(())
    }

    /// Reads as many groups as are left for any namespace to have taken the same
    /// two rounds and the same number of reads.
    ///
    /// As many find something, too, unless the namespace has several groups missing, as
    /// one left behind by deleted groups does: then only the number is the same.
    ///
    /// # Errors
    ///
    /// The bucket didn't answer.
    pub async fn fill_groups(&mut self) -> Result<()> {
        if self.groups == 0 {
            self.read_round(vec![ENCRYPTION_META_KEY.to_string()]).await?;
        }
        let mut keys = vec![ENCRYPTION_META_KEY.to_string(); GROUPS.saturating_sub(self.groups)];
        if self.absent_groups == 0
            && let Some(key) = keys.last_mut()
        {
            *key = Group::COLLECTION.key(Uid::new().as_str())?;
        }
        self.read_round(keys).await
    }

    /// Reads objects until `found` that are there and `missing` that aren't have been
    /// read through [`Self::backend`], one after another as a lookup does.
    ///
    /// # Errors
    ///
    /// The bucket didn't answer.
    pub async fn fill(&self, found: usize, missing: usize) -> Result<()> {
        let backend = self.ctx.backend();
        let (read, absent) = self.tally.reads();
        for _ in read..found {
            backend.get_uncached(ENCRYPTION_META_KEY).await?;
        }
        for _ in absent..missing {
            let nothing = RepoConfig::COLLECTION.key(Uid::new().as_str())?;
            backend.get_uncached(&nothing).await?;
        }
        Ok(())
    }
}
