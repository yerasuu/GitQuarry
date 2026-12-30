//! The copies s3db archived of the index entries of revoked tokens, personal and
//! of federation, from when a revocation still kept them. Nothing reads them and
//! no later revocation reaches them, so they stay until an operator has them
//! purged (`gitquarry fsck --revoked-token-copies --apply`).
//!
//! A copy goes only with everything known about it: its key has the exact shape
//! of one, it opens under that key, the token it names isn't stored, and s3db
//! recorded the deletion of that token. The last one tells a revoked token from
//! one whose record was lost or is still to be restored. Whatever lacks any of
//! that is told and left alone.
//!
//! The copies of a token's own audit trail (`storage::token_audit`) are only
//! counted: they hold the `Idempotency-Key` of each write, and say which token
//! made those from before the instance-wide trail named it, and nothing else in
//! the bucket has either.

use crate::auth::access;
use crate::auth::entities::PersonalAccessToken;
use crate::auth::federation_token::{self, StoredToken};
use crate::backup::replica_mark;
use crate::storage::uid::Uid;
use crate::storage::{INDEX_PREFIX, audit, is_stored, list_all_keys};
use crate::validate::is_minted_uid;
use anyhow::{Context, Result, bail};
use futures::stream::{self, StreamExt};
use gitquarry_wire::without_contents;
use s3db::{Backend, Cipher, Collection, Entity, ErrorKind};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use tracing::warn;

const READS_AT_ONCE: usize = 16;
/// As `storage::token_audit` does.
const TRAILS: &str = "pat-audit";
const HISTORY: &str = "/.history/";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    Personal,
    Federation,
}

impl TokenKind {
    fn tokens(self) -> Collection {
        match self {
            TokenKind::Personal => PersonalAccessToken::COLLECTION,
            TokenKind::Federation => StoredToken::COLLECTION,
        }
    }

    fn indexes(self) -> &'static [Indexes] {
        match self {
            TokenKind::Personal => &[Indexes::Owner, Indexes::Created],
            TokenKind::Federation => &[Indexes::FederationOwner],
        }
    }
}

/// The indexes whose entries name a token.
#[derive(Clone, Copy)]
enum Indexes {
    /// [`access::owner_index`].
    Owner,
    /// [`access::created_index`].
    Created,
    /// [`federation_token::owner_index`].
    FederationOwner,
}

impl Indexes {
    /// Under [`INDEX_PREFIX`].
    fn folder(self) -> &'static str {
        match self {
            Indexes::Owner => "pat-owner",
            Indexes::Created => "pat-created",
            Indexes::FederationOwner => "token-owner",
        }
    }

    /// The index of `scope`, if one could be of it.
    fn of(self, scope: &str) -> Option<Collection> {
        match self {
            Indexes::Owner => is_minted_uid(scope).then(|| access::owner_index(&Uid::from(scope.to_string()))),
            Indexes::Created => is_minted_uid(scope).then(|| access::created_index(&Uid::from(scope.to_string()))),
            // Federation names the owner by username. s3db keeps its own records
            // under names that start with a dot.
            Indexes::FederationOwner => (access::validate_username(scope).is_ok() && !scope.starts_with('.'))
                .then(|| federation_token::owner_index(scope)),
        }
    }
}

/// One archived version of an index entry: the copy, the record of when it was
/// archived, or both.
struct Version {
    index: Collection,
    /// Of the entry in `index`.
    name: String,
    version: String,
    /// What there is of it, the copy first.
    keys: BTreeSet<String>,
}

/// The archived versions of the entries of each token.
type ByToken = BTreeMap<String, BTreeMap<String, Version>>;

/// A token that was deleted, and the archived copies that may go.
pub struct RevokedToken {
    pub kind: TokenKind,
    pub uid: Uid,
    versions: Vec<Version>,
}

impl RevokedToken {
    /// How many index entries it has archived versions of.
    pub fn copies(&self) -> usize {
        self.versions.len()
    }
}

/// Something under the `.history/` of an index that is never deleted.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Skipped {
    /// The folder it is in, escaped for a terminal. Without the name of the
    /// object, which has a hash of what is stored in it.
    pub folder: String,
    pub reason: &'static str,
}

/// What [`ArchivedTraces::find`] saw.
#[derive(Default)]
pub struct ArchivedTraces {
    /// Whose copies [`Self::purge`] deletes.
    pub revoked: Vec<RevokedToken>,
    /// Archived versions of tokens that exist.
    pub of_live_tokens: usize,
    pub skipped: Vec<Skipped>,
    /// Archived events of the trails of tokens that don't exist.
    pub trail_events: usize,
}

/// What [`ArchivedTraces::purge`] did.
#[derive(Debug, Default)]
pub struct CopiesPurged {
    pub tokens: usize,
    pub copies: usize,
    /// Tokens stored again since the copies were listed. Theirs were left.
    pub back: Vec<Uid>,
    /// What couldn't be deleted, by token, and why.
    pub failed: Vec<(Uid, String)>,
}

impl ArchivedTraces {
    /// Looks for them and changes nothing.
    ///
    /// # Errors
    ///
    /// The bucket couldn't be read, or a record of a deleted token is damaged:
    /// nothing says then which tokens were revoked.
    pub async fn find(backend: &dyn Backend, cipher: &Cipher) -> Result<Self> {
        let mut found = ArchivedTraces::default();
        for kind in [TokenKind::Personal, TokenKind::Federation] {
            let by_token = found.list(backend, kind).await?;
            let trails = match kind {
                TokenKind::Personal => trail_events(backend).await?,
                TokenKind::Federation => Vec::new(),
            };
            found.sort_out(backend, cipher, kind, by_token, &trails).await?;
        }
        found.skipped.sort();
        found.skipped.dedup();
        Ok(found)
    }

    /// What is archived of the entries that name a token of `kind`.
    async fn list(&mut self, backend: &dyn Backend, kind: TokenKind) -> Result<ByToken> {
        let mut by_token = ByToken::new();
        for &indexes in kind.indexes() {
            let root = format!("{INDEX_PREFIX}/{}/", indexes.folder());
            let keys = list_all_keys(backend, &root)
                .await
                .with_context(|| format!("listing {root}"))?;
            for key in keys {
                let Some(archived) = archived_under(&root, &key) else {
                    continue;
                };
                let Some((token, version)) = archived.and_then(|parts| parts.version(indexes)) else {
                    self.skip(&key, "not a name gitquarry gives");
                    continue;
                };
                let id = format!("{}/{}/{}", version.index.prefix, version.name, version.version);
                let versions = by_token.entry(token.to_string()).or_default();
                versions.entry(id).or_insert(version).keys.insert(key);
            }
        }
        Ok(by_token)
    }

    /// Tells the tokens of `by_token`, all of one `kind`, that were revoked from the
    /// rest, and counts those of `trails` that don't exist.
    async fn sort_out(
        &mut self,
        backend: &dyn Backend,
        cipher: &Cipher,
        kind: TokenKind,
        mut by_token: ByToken,
        trails: &[String],
    ) -> Result<()> {
        if by_token.is_empty() && trails.is_empty() {
            return Ok(());
        }
        // Listed after the copies: a token is stored before any of its is archived.
        let tokens = kind.tokens();
        let live: HashSet<String> = tokens.list_names(backend).await?.into_iter().collect();
        self.trail_events += trails.iter().filter(|token| !live.contains(*token)).count();
        by_token.retain(|token, versions| {
            let is_live = live.contains(token);
            self.of_live_tokens += if is_live { versions.len() } else { 0 };
            !is_live
        });
        if by_token.is_empty() {
            return Ok(());
        }
        let deleted: HashSet<String> = tokens
            .list_tombstones(backend, cipher)
            .await
            .context("reading the records of deleted tokens, without which nothing says which were revoked")?
            .into_iter()
            .map(|(token, _)| token)
            .collect();
        for (token, versions) in by_token {
            if !deleted.contains(&token) {
                for key in versions.values().flat_map(|version| &version.keys) {
                    self.skip(key, "its token isn't there, and nothing says that it was revoked");
                }
                continue;
            }
            let versions = self.openable(backend, cipher, versions.into_values()).await?;
            if !versions.is_empty() {
                self.revoked.push(RevokedToken {
                    kind,
                    uid: Uid::from(token),
                    versions,
                });
            }
        }
        Ok(())
    }

    /// The copies [`Self::purge`] deletes.
    pub fn copies(&self) -> usize {
        self.revoked.iter().map(RevokedToken::copies).sum()
    }

    /// Those of `versions` that open, each under its own key: what doesn't may be
    /// something else, put there by hand or from another key.
    async fn openable(
        &mut self,
        backend: &dyn Backend,
        cipher: &Cipher,
        versions: impl Iterator<Item = Version>,
    ) -> Result<Vec<Version>> {
        let mut checks = stream::iter(versions)
            .map(|version| async move {
                let opens = opens(backend, cipher, &version).await;
                (version, opens)
            })
            .buffered(READS_AT_ONCE);
        let mut openable = Vec::new();
        while let Some((version, opens)) = checks.next().await {
            if opens? {
                openable.push(version);
            } else if let Some(key) = version.keys.first() {
                self.skip(key, "damaged, or sealed under another key");
            }
        }
        Ok(openable)
    }

    fn skip(&mut self, key: &str, reason: &'static str) {
        let folder = key.rsplit_once('/').map_or(key, |(folder, _)| folder);
        self.skipped.push(Skipped {
            folder: folder.escape_debug().to_string(),
            reason,
        });
    }

    /// Deletes the copies of [`Self::revoked`], as `actor`, looking again right
    /// before those of each token whether it is still gone. The instance-wide
    /// audit trail says that it starts, before anything is deleted, and how it
    /// ended. What another purge has deleted meanwhile is no error.
    ///
    /// # Errors
    ///
    /// The bucket is a backup's replica, or that couldn't be told, or the start
    /// couldn't be audited; nothing was deleted then. What fails for one token is
    /// in [`CopiesPurged::failed`], and the rest go on.
    pub async fn purge(&self, backend: &dyn Backend, cipher: &Cipher, actor: &str) -> Result<CopiesPurged> {
        const ACTION: &str = "pat.purge_copies";
        if replica_mark::is_replica(backend).await? {
            bail!(
                "this bucket is a backup's replica ({} is there): what it holds may be the last copy, so nothing is \
                 deleted from it",
                replica_mark::KEY
            );
        }
        let mut purged = CopiesPurged::default();
        if self.revoked.is_empty() {
            return Ok(purged);
        }
        let planned = format!("tokens={} copies={}", self.revoked.len(), self.copies());
        audit::try_record(
            backend,
            cipher,
            actor,
            &format!("{ACTION}.start"),
            "revoked tokens",
            Some(planned),
        )
        .await
        .context("the purge couldn't be audited, so nothing was deleted")?;
        for token in &self.revoked {
            match forget(backend, token, &mut purged.copies).await {
                Ok(true) => purged.tokens += 1,
                Ok(false) => purged.back.push(token.uid.clone()),
                Err(e) => purged.failed.push((token.uid.clone(), without_contents(&e))),
            }
        }
        let action = match purged.failed.is_empty() {
            true => ACTION.to_string(),
            false => format!("{ACTION}.failed"),
        };
        let done = format!(
            "tokens={} copies={} failed={}",
            purged.tokens,
            purged.copies,
            purged.failed.len()
        );
        if let Err(e) = audit::try_record(backend, cipher, actor, &action, "revoked tokens", Some(done)).await {
            warn!(error = %without_contents(&e), "the end of the purge couldn't be audited, only its start was");
        }
        Ok(purged)
    }
}

/// `false`, with nothing deleted, if the token is there again.
async fn forget(backend: &dyn Backend, token: &RevokedToken, copies: &mut usize) -> Result<bool> {
    let key = token.kind.tokens().key(token.uid.as_str())?;
    if is_stored(backend, &key).await.context("looking for the token")? {
        return Ok(false);
    }
    for Version {
        index, name, version, ..
    } in &token.versions
    {
        index.forget_history_version(backend, name, version).await?;
        *copies += 1;
    }
    Ok(true)
}

/// Whether all there is of `version` opens. What is gone since it was listed
/// says nothing against the rest.
async fn opens(backend: &dyn Backend, cipher: &Cipher, version: &Version) -> Result<bool> {
    for key in &version.keys {
        let (sealed, etag) = match backend.get_uncached(key).await {
            Ok(read) => read,
            Err(e) if ErrorKind::of(&e) == ErrorKind::Corrupt => return Ok(false),
            Err(e) => return Err(e.context("reading an archived copy of a revoked token's index entry")),
        };
        if etag.is_some() && cipher.open(key, &sealed).is_err() {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The parts of `<root><scope>/.history/<name>/<file>`.
struct Parts<'a> {
    scope: &'a str,
    name: &'a str,
    file: &'a str,
}

impl<'a> Parts<'a> {
    /// The version it is of in one of the `indexes`, and the uid of its token.
    fn version(&self, indexes: Indexes) -> Option<(&'a str, Version)> {
        let file = self.file;
        // s3db uses the second on a store that refuses a key as long as the first.
        let version = file
            .strip_suffix(".meta.json")
            .or_else(|| file.strip_suffix(".time"))
            .or_else(|| file.strip_suffix(".json"))?;
        let is_shaped = !version.is_empty() && !version.starts_with('.');
        if !is_shaped || !is_minted_uid(self.name) {
            return None;
        }
        let index = indexes.of(self.scope)?;
        let token = match indexes {
            Indexes::Owner | Indexes::FederationOwner => self.name,
            Indexes::Created => self.scope,
        };
        let version = Version {
            index,
            name: self.name.to_string(),
            version: version.to_string(),
            keys: BTreeSet::new(),
        };
        Some((token, version))
    }
}

/// `None` for a key that is no archived version, `Some(None)` for one that is in
/// a `.history/` and isn't shaped as s3db does.
fn archived_under<'a>(root: &str, key: &'a str) -> Option<Option<Parts<'a>>> {
    // From the slash that ends it, for a `.history/` right under the root.
    let under = key.get(root.len() - 1..)?;
    if !under.contains(HISTORY) {
        return None;
    }
    let parts = under[1..].split_once(HISTORY).and_then(|(scope, rest)| {
        let (name, file) = rest.split_once('/')?;
        (!file.contains('/')).then_some(Parts { scope, name, file })
    });
    Some(parts)
}

/// The token of each event archived of a token's trail.
async fn trail_events(backend: &dyn Backend) -> Result<Vec<String>> {
    let root = format!("{INDEX_PREFIX}/{}/", TRAILS);
    let keys = list_all_keys(backend, &root)
        .await
        .with_context(|| format!("listing {root}"))?;
    Ok(keys
        .iter()
        .filter(|key| key.ends_with(".json") && !key.ends_with(".meta.json"))
        .filter_map(|key| Some(archived_under(&root, key)??.scope.to_string()))
        .collect())
}
