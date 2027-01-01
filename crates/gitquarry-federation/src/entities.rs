//! Struct definitions only — [`Peer`], [`AccessToken`] — plus each entity's
//! own `#[derive(Entity)]` storage shape (collection prefix, key field,
//! secondary indexes). Business logic lives in [`crate::access`].
//!
//! Both used to live in `gitquarry-core`'s `src/federation/entities.rs`;
//! this is a fresh implementation, not a moved file (see
//! `docs/federation-binary-split-concept.md` section 2 — deprecate, don't
//! migrate), but the storage shape is unchanged: `.conf/peers`/`.conf/tokens`
//! stay the same collection prefixes in the same bucket, only the owning
//! *code* moved crates.

use crate::validate::instance_key;
use gitquarry_wire::Uid;
use gitquarry_wire::address::shown_url;
use s3db::Entity;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// How much a linked peer is allowed to do (section 6, moderation layer) —
/// granular in place of the old single-binary predecessor's binary
/// linked/no-linked. Ordered (`BrowseOnly < BrowseAndFork < Full`) so a
/// call site can gate on "at least this tier" with a plain comparison.
#[derive(Debug, Clone, Copy, Default, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerAccessLevel {
    BrowseOnly,
    BrowseAndFork,
    #[default]
    Full,
}

/// An admin-linked instance (federation layer 1): unidirectional, no
/// coordination with the other side — this instance "follows" it, same as
/// Mastodon following doesn't require the followed instance to do
/// anything. Never referenced by uid elsewhere (unlike `User`/`Group` in
/// core), so no `#[entity(index)]` field is needed: `name` is both the
/// display label and the S3 key segment.
#[derive(Default, Serialize, Deserialize, Entity)]
#[entity(collection = ".conf/peers", without_history)]
pub struct Peer {
    #[entity(key)]
    pub name: String,
    /// `https://otherhost:8080` — for linking to the peer's own web UI and
    /// for the `/_api/instance`/`/_api/repos` round-trip.
    pub web_base_url: String,
    /// `https://otherhost` or `ssh://otherhost:2222` — for fetching a
    /// specific repo's content (federation layer 2), never used for the
    /// discovery API itself.
    pub git_base_url: String,
    /// `format_unix_secs`-formatted, same as `AccessToken::created_at` —
    /// display only, nothing keys off it.
    #[serde(default)]
    pub linked_at: String,
    /// `Full` for an admin/moderator manual add (`domain::peer::add`'s
    /// direct caller); `BrowseOnly` for a gossip auto-link
    /// (`gossip::run_auto_link_tick`) — corroborated-by-gossip is a weaker
    /// trust signal than an explicit admin decision, so auto-link only
    /// grants the minimum capability. A moderator can raise it afterward
    /// (`/_peers`' access-level control). `#[serde(default)]` makes an
    /// existing stored `Peer` (from before this field existed) come back
    /// as `Full` — every peer that could exist before this field shipped
    /// was, by definition, a manual add.
    #[serde(default)]
    pub access_level: PeerAccessLevel,
    /// Cuts off browse/fork/PR-proxy immediately regardless of
    /// `access_level` (section 6), and every other link to the same instance
    /// with it. So an enforcement site asks [`crate::access::ban_covering`],
    /// never this field alone, and does it *before* looking at `access_level`.
    #[serde(default)]
    pub banned: bool,
    /// Mandatory, always non-empty whenever `banned` is `true` — validated
    /// at the ban action itself (`domain::peer::ban`), never left as a
    /// loose `Option` elsewhere. Always public (`GET /_api/banned-peers`,
    /// no auth) — a ban's reason is never a private admin note.
    #[serde(default)]
    pub ban_reason: Option<String>,
    /// `format_unix_secs`-formatted, same convention as `linked_at`.
    #[serde(default)]
    pub banned_at: Option<String>,
    /// Username of the admin/moderator who banned this peer — public
    /// alongside `ban_reason` (`GET /_api/banned-peers`), so it's visible
    /// *who* made the call, not just why.
    #[serde(default)]
    pub banned_by: String,
    /// Overrides the instance-wide rate-limit ceiling for requests
    /// attributed to this specific peer (section 6) — `None` means "use
    /// the instance default". Attribution is IP-based and heuristic, never
    /// a cryptographic guarantee (see `rate_limit`'s own module doc
    /// comment): whoever shares this peer's outbound IP gets the same
    /// treatment.
    #[serde(default)]
    pub rate_limit_override: Option<u32>,
    /// `true` only when `domain::peer::add` was called from
    /// `gossip::run_auto_link_tick`, never from a manual `/_peers` add —
    /// distinct from `access_level` (which a moderator can freely raise or
    /// lower afterward) because sister-instance elevation eligibility
    /// (section 7) depends on *how* this peer was originally linked, not
    /// its current access level. `#[serde(default)]` makes a
    /// pre-this-field `Peer` come back `false` (manually linked), same
    /// "every peer that could exist before this field shipped was, by
    /// definition, a manual add" reasoning `access_level`'s own doc
    /// comment uses.
    #[serde(default)]
    pub auto_linked: bool,
    /// Admin toggled "become sisters" on *this* side — section 7's mutual
    /// consent requires both sides to independently set this before
    /// [`Self::sister_confirmed`] ever becomes `true` on either.
    #[serde(default)]
    pub sister_requested: bool,
    /// `true` only once both sides have confirmed — this is what actually
    /// activates ban-list sync (`domain::sister`), never `sister_requested`
    /// alone.
    #[serde(default)]
    pub sister_confirmed: bool,
    /// `None` if this instance banned `name` itself; `Some(sister_name)` if
    /// it arrived via that sister's ban-event push or the periodic
    /// reconciliation pull (section 7) — `banned_by`/`ban_reason` still
    /// hold the *original* actor/reason either way, this field only tracks
    /// provenance. `total_bans_issued` on `/_api/instance` counts only
    /// `None` here, so two sisters' identical, mirrored ban lists don't
    /// each inflate the other's accountability count for what is really
    /// one decision.
    #[serde(default)]
    pub synced_from_sister: Option<String>,
    /// Random, minted for each link ([`crate::domain::peer::add`], a
    /// sister's ban stub) and never reused: what every
    /// [`crate::access::PeerCredential`] is bound to, so a peer unlinked and
    /// linked again under the same name never inherits the secrets users,
    /// or a sister handshake, gave the previous link. Empty only on a peer
    /// stored before this field existed, which only an equally old
    /// credential matches.
    #[serde(default)]
    pub link_id: String,
    /// An admin here lifted a ban this peer had from a sister, or it has or
    /// had one of their own next to a sister's, whichever came first:
    /// sisters' bans for it are ignored from then on,
    /// so the next reconciliation doesn't undo that decision. Unlinking drops
    /// it with the peer, so a peer linked anew follows its sisters again.
    #[serde(default)]
    pub sister_ban_overridden: bool,
    /// Where the instance a stub bans answers, as the sister said. Kept apart
    /// from [`Self::web_base_url`], which would make this a linked peer to
    /// call. Empty for a linked peer, and for a ban from a sister whose
    /// version doesn't send it, which covers the name alone.
    #[serde(default)]
    pub banned_web_url: String,
    /// [`crate::access::hash_token`] of the secret shared with a confirmed
    /// sister, so that its calls are checked against this record alone. Empty
    /// for a sister confirmed before this field existed, whose stored
    /// [`crate::access::PeerCredential`] is read instead.
    #[serde(default)]
    pub sister_secret_hash: String,
}

/// By hand for the URLs: an old link may hold credentials in one, and a `{:?}`
/// of a peer would log them.
impl std::fmt::Debug for Peer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Peer")
            .field("name", &self.name)
            .field("web_base_url", &shown_url(&self.web_base_url))
            .field("git_base_url", &shown_url(&self.git_base_url))
            .field("banned_web_url", &shown_url(&self.banned_web_url))
            .field("access_level", &self.access_level)
            .field("banned", &self.banned)
            .field("synced_from_sister", &self.synced_from_sister)
            .field("sister_requested", &self.sister_requested)
            .field("sister_confirmed", &self.sister_confirmed)
            .field("auto_linked", &self.auto_linked)
            .finish_non_exhaustive()
    }
}

impl Peer {
    /// Whether this is only a record about a name nobody here linked: what a
    /// sister's ban of an unknown name creates, and what a local unban of it
    /// leaves to hold [`Self::sister_ban_overridden`]. Every linked peer has
    /// a web URL, validated when it was linked; a record without one must
    /// never be called.
    pub fn is_stub(&self) -> bool {
        self.web_base_url.is_empty()
    }

    /// The instance this record is about, by [`instance_key`]. `None` for a stub
    /// that only knows a name.
    pub(crate) fn instance(&self) -> Option<String> {
        instance_key(self.known_web_url())
    }

    /// The web URL to show or tell sisters, a stub's included; only
    /// [`Self::web_base_url`] is ever one to call.
    pub(crate) fn known_web_url(&self) -> &str {
        if self.is_stub() {
            &self.banned_web_url
        } else {
            &self.web_base_url
        }
    }

    /// Whether a sister can't ban this peer, nor so its instance under another
    /// name: it is, or is being made, a sister here, or a sister's ban of it was
    /// lifted here.
    pub(crate) fn is_beyond_sisters(&self) -> bool {
        !self.is_stub() && (self.sister_confirmed || self.sister_requested || self.sister_ban_overridden)
    }

    /// Whether the ban standing here is `sister_name`'s, to lift or refresh.
    pub(crate) fn is_banned_by_sister(&self, sister_name: &str) -> bool {
        self.banned && self.synced_from_sister.as_deref() == Some(sister_name)
    }
}

/// The account a token acts for, as core names it. The two go together in every
/// call to core: a username alone may be another account's since.
#[derive(Debug, Clone, PartialEq)]
pub struct TokenOwner {
    pub username: String,
    pub uid: Uid,
}

/// Fine-grained personal access token (federation layer 4) — created by a
/// user, scoped to an explicit repo list plus a ceiling: reads, and
/// whichever of [`Self::write`] and [`Self::merge`] it was given. Never a
/// permission grant of its own: the *real* access decision is always made by `gitquarry-core` via `POST /_internal/authorize`,
/// which re-checks `owner`'s actual current permission on every request —
/// this token can't outlive or exceed whatever access `owner` genuinely has
/// at the moment it's used, and federation never even receives that
/// permission value, only a yes/no.
#[derive(Default, Serialize, Deserialize, Entity)]
#[entity(collection = ".conf/tokens", without_history)]
pub struct AccessToken {
    #[serde(default)]
    #[entity(key)]
    pub uid: Uid,
    /// Username — federation never resolves this to a `User`
    /// (it has no such type at all); it's forwarded verbatim, next to
    /// [`Self::owner_uid`], in every `/_internal/*` call to core, which does
    /// the actual resolution.
    #[serde(default)]
    pub owner: String,
    /// The account that made it, since another one may have the name by now:
    /// core serves the token only while `owner` is still this account. Empty
    /// in a token stored by 0.8.0 or earlier, or last written by one of them,
    /// which [`crate::access::resolve_by_token`] refuses: nothing says whose
    /// it was.
    #[serde(default)]
    pub owner_uid: Uid,
    /// Display-only label the owner chose ("peer A - browsing") — never
    /// parsed, never shown to anyone but `owner`.
    #[serde(default)]
    pub label: String,
    /// SHA256 hex of the secret, generated once at creation and never
    /// stored/shown again — see `access::tokens::generate_secret`. Fast
    /// unsalted digest, not Argon2: the secret is already 160 bits of
    /// randomness, never a human-chosen value, so a slow KDF buys nothing
    /// here and would tax every API request that validates a token.
    /// `#[entity(index)]` gets this struct a generated
    /// `find_by_token_hash`/`token_hash_claim_op`/`release_token_hash` for
    /// free — see `s3db-macros`.
    #[serde(default)]
    #[entity(index)]
    pub token_hash: String,
    /// Never empty and never "all repos" — the whole point of "fine-
    /// grained": a token lists exactly which repos (by core's own uid) it
    /// can touch.
    #[serde(default)]
    pub repos: BTreeSet<Uid>,
    /// `false` = can't push, open a merge request or comment, whatever
    /// `owner`'s real tier. `true` = can, capped only at `owner`'s own real
    /// permission — never higher. Merging is [`Self::merge`]'s. The actual
    /// enforcement of this ceiling lives in whichever web handler calls
    /// `/_internal/authorize` (federation never computes a `Permission`
    /// itself, see this struct's own doc comment).
    #[serde(default)]
    pub write: bool,
    /// Lands merge requests through `/_api/pulls/merge`, if `owner` may. Not
    /// implied by [`Self::write`], so a token can propose changes without
    /// landing them, nor implying it. Absent, so `false`, in a token stored
    /// before this existed: merging is only ever granted on purpose.
    #[serde(default)]
    pub merge: bool,
    /// `format_unix_secs`-formatted, same as `Peer::linked_at`.
    #[serde(default)]
    pub created_at: String,
    /// `format_unix_secs`-formatted; lexicographically comparable against
    /// a fresh timestamp in the same format, no date parsing needed to
    /// check expiry.
    #[serde(default)]
    pub expires_at: Option<String>,
    #[serde(default)]
    pub last_used_at: Option<String>,
}

impl AccessToken {
    /// Whether it opens nothing until it is replaced, for not saying which
    /// account made it ([`Self::owner_uid`]).
    pub fn is_ownerless(&self) -> bool {
        self.owner_uid.is_empty()
    }

    /// Whether `owner` may see and revoke it: it is theirs, or was stored with
    /// their name and no account. One an earlier account of the name made is not.
    pub fn is_listed_for(&self, owner: &TokenOwner) -> bool {
        self.owner == owner.username && (self.is_ownerless() || self.owner_uid == owner.uid)
    }
}

impl std::fmt::Debug for AccessToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Exhaustive on purpose: a new field has to be judged here for whether it may be printed.
        let Self {
            uid,
            owner,
            owner_uid,
            label,
            token_hash: _,
            repos,
            write,
            merge,
            created_at,
            expires_at,
            last_used_at,
        } = self;
        f.debug_struct("AccessToken")
            .field("uid", uid)
            .field("owner", owner)
            .field("owner_uid", owner_uid)
            .field("label", label)
            .field("token_hash", &"***")
            .field("repos", repos)
            .field("write", write)
            .field("merge", merge)
            .field("created_at", created_at)
            .field("expires_at", expires_at)
            .field("last_used_at", last_used_at)
            .finish()
    }
}
