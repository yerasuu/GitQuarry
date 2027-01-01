//! Struct definitions only — [`Permission`], [`User`], [`Team`], [`Group`] —
//! plus each entity's own `#[derive(Entity)]` storage shape (collection
//! prefix, key field, secondary indexes). Business logic (permission
//! resolution, index claims/lookups, CRUD wrappers) lives in
//! [`super::access`], which re-exports everything here so existing
//! `crate::auth::access::User`-style paths keep working.

use crate::auth::access::key_fingerprint;
use crate::auth::token_permissions::{CreateIn, Level, Subject, Within};
use crate::storage::uid::Uid;
use s3db::Entity;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::collections::BTreeSet;

/// Access level for a repo, low to high. `Ord` (declaration order) is load-
/// bearing: a user whose group tier and legacy team grants disagree on a
/// repo gets the highest one via `.max()` in `access::permissions`, and every
/// `>=`/`<` gate elsewhere (push, release upload, settings management)
/// compares against this same order.
///
/// `Guest` grants no code-read rights at all — a placeholder for future
/// issue/wiki-only access (no such feature exists yet, so `Guest` currently
/// unlocks nothing; that's intentional, not a bug). `Reporter` is read-only,
/// `Developer` adds push — the old `Read`/`Write`, kept as `serde` aliases so
/// already-stored `.conf/users/*.json`/`.conf/groups/*.json` data keeps
/// deserializing under its old field names. `Maintainer` can manage this
/// one repo's settings; `Owner` can additionally delete/transfer it and
/// grant/revoke any tier on it — see `can_manage_repo_settings` and
/// `can_manage_repo_members`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Permission {
    Guest,
    #[serde(alias = "read")]
    Reporter,
    #[serde(alias = "write")]
    Developer,
    Maintainer,
    Owner,
}

/// An ASCII-armored OpenPGP public key plus its fingerprint, computed once
/// at [`crate::auth::domain::user::add_gpg_key`] time (via `gitquarry_gpg::fingerprint`,
/// which needs the real `gpg` binary — unlike [`crate::auth::access::key_fingerprint`]
/// for SSH keys, there's no pure-Rust way to derive one here) and persisted
/// alongside the key so nothing needs to re-invoke `gpg` just to render or
/// remove-by-fingerprint a key someone already added.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct GpgKeyEntry {
    pub armored: String,
    pub fingerprint: String,
}

/// A named identity: zero or more authorized SSH pubkeys, and per-repo
/// permissions that apply regardless of which of its keys authenticated the
/// connection.
#[derive(Default, Clone, Serialize, Deserialize, Entity)]
#[entity(collection = ".conf/users", without_history)]
pub struct User {
    /// Stable id, minted once at `add_user` time and never changed — what
    /// other entities (`RepoConfig::owner`, `Group::members`, ...) will
    /// reference instead of `username`, so a future rename can't strand
    /// them. Resolved back to the current `username` via [`Self::UID_INDEX`]
    /// (`.conf/users.index/uid/<uid>.json`), see `access::resolve_user_uid`.
    #[serde(default)]
    #[entity(index)]
    pub uid: Uid,
    #[entity(key)]
    pub username: String,
    /// The address OIDC signs the account in by. `auth::domain::user` claims
    /// it in [`Self::EMAIL_INDEX`]: `create` via `email_claim_op`, `set_email`
    /// via `access::claim_email`.
    #[serde(default)]
    #[entity(index(segment = "base64"))]
    pub email: Option<String>,
    /// Self-service additional emails, each independently claimed via
    /// `access::claim_secondary_email` (`access::SECONDARY_EMAIL_INDEX`) —
    /// same hand-rolled-index reasoning [`Self::pubkeys`]' own claim/release
    /// pair uses instead of `#[entity(index)]`: the derive's one-field-one-
    /// index model can't express "many values, each independently claimed"
    /// the way a `BTreeSet` needs. Unlike `email` (OIDC's own
    /// identity key), these exist purely so `auth::access::resolve_by_any_email`
    /// (commit-author-email matching for avatars/GPG verification) isn't
    /// stuck with only the one address a login-relevant `email` has to be.
    #[serde(default)]
    pub secondary_emails: BTreeSet<String>,
    /// Full openssh lines (`ssh-ed25519 AAAA... comment`). The comment is
    /// only so a human can identify the key in the UI; comparison against
    /// the key an SSH client offers is by fingerprint, not this raw string.
    #[serde(default)]
    pub pubkeys: Vec<String>,
    /// Self-service, same idea as `pubkeys` but for verifying release-asset
    /// signatures (`domain::release::verify_asset_signature`), not for
    /// authenticating a connection. No global uniqueness claim the way
    /// `pubkeys` needs (`access::claim_pubkey`): nothing resolves *who this
    /// is* from a GPG key the way an incoming `ssh://` connection resolves
    /// from a pubkey fingerprint, so two accounts happening to list the same
    /// key is harmless.
    #[serde(default)]
    pub gpg_keys: Vec<GpgKeyEntry>,
    /// Explicit per-repo grants, by repo uid — a deleted repo's stale entry
    /// simply never matches again (uids are never reused), rather than a
    /// stale name silently re-granting access to whatever unrelated new
    /// repo later claims that name.
    #[serde(default)]
    pub repos: BTreeMap<Uid, Permission>,
    /// Default permission for any repo not listed explicitly in `repos` —
    /// was a `"*"` sentinel key in that same map, split into its own field
    /// once `repos` became uid-keyed: no `Uid` value is safely reservable
    /// as an "obviously never a real repo" sentinel the way the string
    /// `"*"` was.
    #[serde(default)]
    pub default_permission: Option<Permission>,
    /// Argon2id PHC string (from [`gitquarry_auth_crypto::password::hash_password`]),
    /// never the raw password. `None`: this user can't log into the web UI
    /// with a password — still usable via SSH pubkey and/or an OIDC email
    /// that matches, same as before this field existed.
    #[serde(default)]
    pub password_hash: Option<String>,
    /// Bumped whenever this account's credentials change in a way that
    /// should not leave old sessions standing (today: `domain::user::set_password`).
    /// Every session cookie records the value current when it was issued
    /// (`auth::web::login::SessionCookie::epoch`) and
    /// `auth::web::login::current_user` rejects any cookie whose value no
    /// longer matches.
    ///
    /// The point is that sessions here are stateless sealed cookies with a
    /// 7-day TTL and no server-side store to delete from — without this
    /// counter, changing a password (the thing people do precisely because
    /// they think someone else has their session) would leave that someone
    /// else logged in for the rest of the week. `#[serde(default)]` so
    /// stored records predating the field read as `0`. Every new account
    /// starts at `0` too, so the cookie also records [`User::uid`]: the
    /// epoch alone can't tell a deleted account from a new one under its
    /// name.
    #[serde(default)]
    pub session_epoch: u64,
    /// Full access to `/_settings`, `/_users`, every repo's "settings" tab,
    /// and every `private` repo regardless of `repos`/`access::effective_permission_for`
    /// — the bucket operator role, distinct from per-repo read/write. Only
    /// meaningful for the web UI; `ssh://` already gates per-repo via
    /// `repos`/group membership regardless of this flag.
    #[serde(default)]
    pub is_admin: bool,
    /// Manage linked federation peers (`/_peers`: link/unlink/ban/
    /// access-level) without full `is_admin` — a separate, narrower
    /// delegation (`docs/federation-binary-split-concept.md` section 6).
    /// `#[serde(default)]` so existing stored records deserialize as
    /// `false`, same pattern `is_admin` itself would need if added today.
    #[serde(default)]
    pub is_federation_moderator: bool,
    /// Repo uids this user starred — purely a personal bookmark list, no
    /// bearing on `repos`/visibility/anything else. Doesn't need to stay in
    /// sync with reality: a starred repo that gets deleted just fails to
    /// render on `/_profile/<user>/favorites` and is skipped, and — unlike
    /// when this stored a name — can never end up silently pointing at a
    /// different, unrelated repo that later reuses the old name.
    #[serde(default)]
    pub starred: BTreeSet<Uid>,
    /// Repo uids this user watches — same "personal bookmark, doesn't need
    /// to stay in sync with reality" tolerance as `starred`. Purely a
    /// visible watcher-count/social signal today: no notification delivery
    /// exists in this codebase, so watching a repo doesn't yet make
    /// anything happen beyond the toggle and the count.
    #[serde(default)]
    pub watched: BTreeSet<Uid>,
    /// Account-level default for the summary tab's text-size toggle (see
    /// `crate::webui::effective_text_size`) — `"sm"`/`"md"`/`"lg"`, or empty
    /// for "no personal pick yet". Only consulted when this session has no
    /// explicit `text-size` cookie override, so a logged-in user's own pick
    /// always wins over the global default without needing to re-click the
    /// toggle every session.
    #[serde(default)]
    pub text_size_default: String,
    /// Account-level default theme (see `crate::webui::effective_theme`) —
    /// `"dark"`/`"light"`, or empty for "no personal pick yet, follow
    /// `prefers-color-scheme`". Same "cookie beats account default beats
    /// nothing" precedence as `text_size_default`.
    #[serde(default)]
    pub theme_default: String,
    /// Account-level default density (see `crate::webui::effective_density`)
    /// — `"dense"`/`"airy"`, or empty for "no personal pick yet". Unlike
    /// `theme_default`, empty has no OS-level signal to follow — it just
    /// means the site default, dense. Same "cookie beats account default
    /// beats nothing" precedence as `theme_default`.
    #[serde(default)]
    pub density_default: String,
    /// `false` (default, private) unless this user opted in — when `true`,
    /// `/_profile/<user>/favorites` is readable by anyone, not just this
    /// user's own session, and `gitquarry_webui::auth::web::profile` links to it from the
    /// public profile page. Only ever flips via this user's own
    /// `/_profile/<user>/preferences` form, same self-service-only scope as
    /// `text_size_default`/`theme_default`.
    #[serde(default)]
    pub favorites_public: bool,
    /// Base32-encoded TOTP secret, set the moment enrollment starts —
    /// `None`: 2FA was never set up (or was disabled). `Some` while
    /// `totp_enabled` is still `false` means enrollment is pending: the
    /// secret/QR has been shown but no correct code has been submitted back
    /// yet, so `gitquarry_webui::auth::web::login` must not require it. Only
    /// `auth::domain::user::enable_totp`/`confirm_totp`/`disable_totp` ever touch
    /// either of these two fields.
    #[serde(default)]
    pub totp_secret: Option<String>,
    /// `true` only once a submitted code has verified against `totp_secret`
    /// — this, not `totp_secret.is_some()`, is what login gates on, so an
    /// abandoned enrollment (secret generated, never confirmed) can never
    /// turn into an unexpected login lockout.
    #[serde(default)]
    pub totp_enabled: bool,
    /// Hashed (Argon2id, same as `password_hash`) single-use TOTP recovery
    /// codes — the self-service break-glass path for a lost device, so
    /// `auth::domain::user::disable_totp`'s own doc comment ("this app has no
    /// other account-recovery flow either") stops being true. Populated
    /// once `confirm_totp` actually turns 2FA on (never during the pending-
    /// enrollment window `totp_secret.is_some() && !totp_enabled` covers),
    /// re-populated wholesale by `regenerate_recovery_codes`, cleared by
    /// `disable_totp`. A code is removed from this list the moment
    /// `consume_recovery_code` accepts it — one-time use, never replayable.
    #[serde(default)]
    pub totp_recovery_codes: Vec<String>,
    /// Highest 30s TOTP step already spent, on a login or on confirming who is
    /// there, so the same code can't be used twice. A code is valid across its own step and one
    /// either side (`totp::SKEW_STEPS`), which without this leaves an
    /// observed code replayable for as long as that window lasts.
    /// `#[serde(default)]` — `0` for every account stored before this
    /// existed, which accepts any step from now on and starts tracking.
    #[serde(default)]
    pub totp_last_step: u64,
    /// Account-level default locale (`"es"`/`"en"`, or empty for "no
    /// personal pick yet") — see `crate::webui::effective_locale`. Same
    /// "cookie beats account default beats built-in default" precedence as
    /// `theme_default`/`text_size_default`.
    #[serde(default)]
    pub locale_default: String,
    /// Admin-set cap, in bytes, on the summed `RepoConfig::size_bytes` of
    /// every repo this user owns — `None` means unlimited (the default: no
    /// quota unless an admin sets one). Checked by
    /// `auth::access::quota::check` at the pre-receive hook and LFS upload;
    /// see that module's own doc comment for why it's a soft, already-over
    /// gate rather than predicting an incoming push's exact size.
    #[serde(default)]
    pub storage_quota_bytes: Option<u64>,
    /// MIME type of this user's uploaded avatar image (`"image/png"` /
    /// `"image/jpeg"` / `"image/webp"` — the only three
    /// `validate::sniff_avatar_content_type` accepts), or `None` if this
    /// user never uploaded one, in which case the UI falls back to a
    /// generated identicon instead. Set only by
    /// `auth::domain::user::set_avatar`/`remove_avatar`; the actual image
    /// bytes live in the bucket under [`Self::avatar_object_name`]
    /// ([`crate::app::AppContext::avatar_remote`]), not in this entity —
    /// same "small JSON entity, large blob on `Remote`" split release assets
    /// use.
    #[serde(default)]
    pub avatar_content_type: Option<String>,
    /// The object that holds the image, a new one for each upload, so that one
    /// whose write of this record loses can't replace the image in use. `None`
    /// for an avatar stored before this field existed, whose object is named
    /// after the user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_object: Option<String>,
    /// Issue-list filters this user saved, at most
    /// `auth::domain::user::MAX_SAVED_FILTERS` across all repos. Only the
    /// query string is kept, so an old record without the field loads as
    /// empty and nothing is rewritten until the user saves one.
    #[serde(default)]
    pub saved_filters: Vec<SavedFilter>,
    /// When the account was created, never changed after. A name can be taken
    /// again once its account is deleted, and this tells whether whoever has it
    /// now is who something older meant. `None` for an account from before the
    /// field, and for one that a release without it has written since.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    /// Since when an operator answers for the name having been this account's,
    /// set by [`crate::auth::domain::vouch`] on one without `created_at` and
    /// apart from it, which is a fact and this a word that can be taken back.
    /// A release without the field drops it when it writes the account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vouched_since: Option<String>,
}

impl User {
    /// For telling whether something signed with a username is theirs.
    pub fn account(&self) -> gitquarry_wire::authorship::Account<'_> {
        gitquarry_wire::authorship::Account {
            username: &self.username,
            uid: &self.uid,
            created_at: self.created_at.as_deref(),
            vouched_since: self.vouched_since.as_deref(),
        }
    }
}

impl std::fmt::Debug for User {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Exhaustive on purpose: a new field has to be judged here for whether it may be printed.
        let Self {
            uid,
            username,
            email,
            secondary_emails,
            pubkeys,
            gpg_keys,
            repos,
            default_permission,
            password_hash,
            session_epoch,
            is_admin,
            is_federation_moderator,
            starred,
            watched,
            text_size_default,
            theme_default,
            density_default,
            favorites_public,
            totp_secret,
            totp_enabled,
            totp_recovery_codes,
            totp_last_step,
            locale_default,
            storage_quota_bytes,
            avatar_content_type,
            avatar_object,
            saved_filters,
            created_at,
            vouched_since,
        } = self;
        f.debug_struct("User")
            .field("uid", uid)
            .field("username", username)
            .field("email", email)
            .field("secondary_emails", secondary_emails)
            .field("pubkeys", pubkeys)
            .field("gpg_keys", gpg_keys)
            .field("repos", repos)
            .field("default_permission", default_permission)
            .field("password_hash", &password_hash.as_ref().map(|_| "***"))
            .field("session_epoch", session_epoch)
            .field("is_admin", is_admin)
            .field("is_federation_moderator", is_federation_moderator)
            .field("starred", starred)
            .field("watched", watched)
            .field("text_size_default", text_size_default)
            .field("theme_default", theme_default)
            .field("density_default", density_default)
            .field("favorites_public", favorites_public)
            .field("totp_secret", &totp_secret.as_ref().map(|_| "***"))
            .field("totp_enabled", totp_enabled)
            .field("totp_recovery_codes", &totp_recovery_codes.len())
            .field("totp_last_step", totp_last_step)
            .field("locale_default", locale_default)
            .field("storage_quota_bytes", storage_quota_bytes)
            .field("avatar_content_type", avatar_content_type)
            .field("avatar_object", avatar_object)
            .field("saved_filters", saved_filters)
            .field("created_at", created_at)
            .field("vouched_since", vouched_since)
            .finish()
    }
}

/// One saved issue-list filter. It is scoped to the repo by uid because a
/// query names that repo's labels, milestones and assignees, and a uid (not
/// a name) survives a rename.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedFilter {
    pub repo: Uid,
    pub name: String,
    pub query: String,
}

impl User {
    /// What [`crate::storage::remote::Remote::download_avatar`] and
    /// `delete_avatar` must be given for this user, whether or not there is an
    /// avatar ([`Self::avatar_content_type`] tells).
    pub fn avatar_object_name(&self) -> &str {
        self.avatar_object.as_deref().unwrap_or(&self.username)
    }

    /// Fingerprints of this user's pubkeys. A pubkey string that fails to
    /// parse is skipped rather than erroring the whole user out — it just
    /// can't match anything, same as if it weren't there.
    pub(crate) fn fingerprints(&self) -> impl Iterator<Item = String> + '_ {
        self.pubkeys.iter().filter_map(|k| key_fingerprint(k).ok())
    }
}

/// A long-lived, locally-scoped credential for git-smart-HTTP clone/push or,
/// with [`Self::api`] set, for `/_api/v1` — separate from federation's own
/// fine-grained `AccessToken` (`.conf/tokens`, owned by
/// `gitquarry-federation`, resolved via loopback): this one lives
/// entirely in core, so it works with no `[federation]` config at all.
/// `scopes` and `namespaces` are never both empty — same "never all repos" rule
/// federation's tokens follow — except on an API token whose scopes are
/// all `packages:*`, `account:*` or `admin:*`, which name no repo. It carries a full [`Permission`] ceiling
/// per repo instead of a single read/write bool, since core already has
/// [`Permission`]'s 5 tiers and [`User::repos`] already uses this exact map
/// shape. The ceiling never grants more than `owner_uid`'s real, current
/// permission — see `git::http::authorize_impl` and
/// `api::auth::ApiPrincipal::permission_on`, which re-derive that on every
/// request and take the lower of the two.
#[derive(Clone, Default, Serialize, Deserialize, Entity)]
#[entity(collection = ".conf/pat", without_history)]
pub struct PersonalAccessToken {
    #[serde(default)]
    #[entity(key)]
    pub uid: Uid,
    /// [`User::uid`], not username — a renamed owner keeps the token
    /// working, same reasoning as [`Group::members`].
    #[serde(default)]
    pub owner_uid: Uid,
    /// Display-only, chosen by the owner — never parsed.
    #[serde(default)]
    pub label: String,
    /// SHA256 hex of the secret (`gqpat_<40 hex>`), generated once at
    /// creation and never stored/shown again — see `access::pat::hash_token`.
    /// Fast unsalted digest, not Argon2: same reasoning as federation's
    /// `AccessToken::token_hash` — the secret is already 160 bits of
    /// randomness, never human-chosen, so a slow KDF buys nothing and would
    /// tax every git-smart-HTTP request that validates a token.
    #[serde(default)]
    #[entity(index)]
    pub token_hash: String,
    /// The repos the token names one by one (see the type's doc for when there
    /// are none).
    /// Repo uid → the `Permission` ceiling this token grants on
    /// that repo — the actual enforcement (never exceeding `owner_uid`'s own
    /// current permission) happens in `git::http::authorize_impl`.
    #[serde(default)]
    pub scopes: BTreeMap<Uid, Permission>,
    /// `format_unix_secs`-formatted.
    #[serde(default)]
    pub created_at: String,
    /// `format_unix_secs`-formatted: when its label, reach or expiry last
    /// changed. `None` if nothing did since it was made, or only before this
    /// was recorded. Using the token doesn't count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    /// `format_unix_secs`-formatted; lexicographically comparable against a
    /// fresh timestamp in the same format, no date parsing needed to check
    /// expiry.
    #[serde(default)]
    pub expires_at: Option<String>,
    /// `format_unix_secs`-formatted: the latest any token may take
    /// [`Self::expires_at`] to, itself by renewing or another by editing it.
    /// Set where an edit cut its life short, or another token renewed it or
    /// gave it more reach or time; only an edit by someone who confirmed who
    /// they are takes it past this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub renewable_until: Option<String>,
    #[serde(default)]
    pub last_used_at: Option<String>,
    /// `Some` makes this a `/_api/v1` token, `None` a git-smart-HTTP one:
    /// each is refused by the other surface, so a token handed to an agent
    /// for the API can't also clone, and the reverse. Records written before
    /// API tokens existed have no such key and stay git tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api: Option<ApiGrant>,
    /// Uid of a group, or of the token's owner for their personal namespace →
    /// the ceiling this token has on every repo there, those to come and those
    /// of the groups inside it included, as [`Self::scopes`] has on one. What it
    /// gives on a repo is `access::token_ceiling`'s to say.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub namespaces: BTreeMap<Uid, Permission>,
}

impl std::fmt::Debug for PersonalAccessToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Exhaustive on purpose: a new field has to be judged here for whether it may be printed.
        let Self {
            uid,
            owner_uid,
            label,
            token_hash: _,
            scopes,
            created_at,
            updated_at,
            expires_at,
            renewable_until,
            last_used_at,
            api,
            namespaces,
        } = self;
        f.debug_struct("PersonalAccessToken")
            .field("uid", uid)
            .field("owner_uid", owner_uid)
            .field("label", label)
            .field("token_hash", &"***")
            .field("scopes", scopes)
            .field("created_at", created_at)
            .field("updated_at", updated_at)
            .field("expires_at", expires_at)
            .field("renewable_until", renewable_until)
            .field("last_used_at", last_used_at)
            .field("api", api)
            .field("namespaces", namespaces)
            .finish()
    }
}

impl PersonalAccessToken {
    /// Whether it says something releases up to 0.8.0 don't read: they would
    /// take it for a token that may do less, and drop the rest when they write
    /// it back, as each use of it does. A git token over named repos only does
    /// once an edit has cut its life short.
    pub fn is_new_form(&self) -> bool {
        let by_permissions = self.api.as_ref().is_some_and(|grant| !grant.permissions.is_empty());
        by_permissions || !self.namespaces.is_empty() || self.renewable_until.is_some()
    }
}

/// What an API [`PersonalAccessToken`] may do beyond naming its repos
/// (decision #144). Both caps apply on top of the per-repo ceiling in
/// [`PersonalAccessToken::scopes`] and the owner's live permission, so
/// neither can raise anything.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(from = "StoredGrant")]
pub struct ApiGrant {
    /// What the token may do as releases up to 0.8.0 stored it, and as a caller
    /// may still ask for it. Where it isn't empty it is all that counts, by
    /// [`ApiGrant::translated`]; a token made or edited since has it empty and
    /// [`Self::permissions`] instead. Always written, since those releases can't
    /// load a record without it.
    pub scopes: BTreeSet<ApiScope>,
    /// One of the two is never empty for a stored token:
    /// `domain::pat::create_api` refuses it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub permissions: BTreeMap<Subject, Level>,
    /// Repo uid → the subtrees the token is confined to on that repo; a repo
    /// absent here is open in full. Every entry passed
    /// `validate::validate_tree_path` and is never empty (the root), and
    /// every key is also a key of [`PersonalAccessToken::scopes`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub paths: BTreeMap<Uid, BTreeSet<String>>,
    /// Where [`Subject::RepoCreate`] is held.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub create_in: Option<CreateIn>,
    /// Where [`Subject::Packages`] is held.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub packages_in: Option<Within>,
    /// Where [`Subject::Groups`] is held, those inside each group included.
    #[serde(rename = "groups_in", default, skip_serializing_if = "Option::is_none")]
    pub groups: Option<Within>,
    /// Whether the token may name, by itself, the repos it made.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub adds_created: bool,
}

/// [`ApiGrant`] as it may be in the bucket.
#[derive(Deserialize)]
struct StoredGrant {
    scopes: BTreeSet<ApiScope>,
    #[serde(default)]
    permissions: BTreeMap<Subject, Level>,
    #[serde(default)]
    paths: BTreeMap<Uid, BTreeSet<String>>,
    #[serde(default)]
    create_in: Option<CreateIn>,
    #[serde(default)]
    packages_in: Option<Within>,
    #[serde(default)]
    groups_in: Option<Within>,
    /// What `groups_in` was called while `account:write` was still translated
    /// into running groups. Nothing else gave that then, so whoever has this
    /// never asked for it, and only reads them (see #1342).
    #[serde(default)]
    groups: Option<Within>,
    #[serde(default)]
    adds_created: bool,
}

impl From<StoredGrant> for ApiGrant {
    fn from(stored: StoredGrant) -> Self {
        let StoredGrant {
            scopes,
            mut permissions,
            paths,
            create_in,
            packages_in,
            groups_in,
            groups,
            adds_created,
        } = stored;
        if groups.is_some()
            && let Some(level) = permissions.get_mut(&Subject::Groups)
        {
            *level = Level::Read;
        }
        ApiGrant {
            scopes,
            permissions,
            paths,
            create_in,
            packages_in,
            groups: groups_in.or(groups),
            adds_created,
        }
    }
}

/// The scope names are the wire form in stored tokens and in `/_api/v1`
/// answers, so a released one is never renamed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ApiScope {
    #[serde(rename = "repo:read")]
    RepoRead,
    #[serde(rename = "repo:write")]
    RepoWrite,
    /// Merges merge requests, and reads the repo to do so. Not implied by
    /// [`Self::RepoWrite`], so a token can propose changes without landing
    /// them, nor implying it.
    #[serde(rename = "repo:merge")]
    RepoMerge,
    #[serde(rename = "repo:admin")]
    RepoAdmin,
    /// Makes empty repos in the owner's own namespace and the groups they own,
    /// and nothing on any repo, those it made included. Newer than the twelve
    /// others and spelled as its permission: no stored token has it among its
    /// names, and [`Self::RepoAdmin`], which makes repos only for an instance
    /// admin, doesn't include it.
    #[serde(rename = "repo:create")]
    RepoCreate,
    #[serde(rename = "tracker:read")]
    TrackerRead,
    #[serde(rename = "tracker:write")]
    TrackerWrite,
    /// Downloads from `/_packages/*` (kb #197). Package scopes cap the
    /// owner's permission over a user or group namespace, not over a repo,
    /// so they ignore [`PersonalAccessToken::scopes`].
    #[serde(rename = "packages:read")]
    PackagesRead,
    /// Publishes to `/_packages/*`; implies [`Self::PackagesRead`].
    #[serde(rename = "packages:write")]
    PackagesWrite,
    /// Reads the owner's own account through `/_api/v1`: their profile,
    /// their tokens, the groups they may see.
    #[serde(rename = "account:read")]
    AccountRead,
    /// Changes the owner's own account: preferences, and editing, revoking and
    /// renewing their tokens; implies [`Self::AccountRead`]. Never the groups
    /// they run, whose members reach repos the token doesn't name: that takes
    /// `groups:write`, which no name here says.
    #[serde(rename = "account:write")]
    AccountWrite,
    /// Instance administration reads (every user, group and token), only
    /// while the owner is an instance admin: the scope alone grants nothing.
    #[serde(rename = "admin:read")]
    AdminRead,
    /// Instance administration writes, under the same condition as
    /// [`Self::AdminRead`], which it implies.
    #[serde(rename = "admin:write")]
    AdminWrite,
}

impl ApiScope {
    pub const ALL: [ApiScope; 13] = [
        ApiScope::RepoRead,
        ApiScope::RepoWrite,
        ApiScope::RepoMerge,
        ApiScope::RepoAdmin,
        ApiScope::RepoCreate,
        ApiScope::TrackerRead,
        ApiScope::TrackerWrite,
        ApiScope::PackagesRead,
        ApiScope::PackagesWrite,
        ApiScope::AccountRead,
        ApiScope::AccountWrite,
        ApiScope::AdminRead,
        ApiScope::AdminWrite,
    ];

    /// Whether the scope reaches every user, group and token of the instance,
    /// so that a leaked token of an admin is worth more than their own account.
    pub fn is_instance_admin(self) -> bool {
        matches!(self, ApiScope::AdminRead | ApiScope::AdminWrite)
    }

    /// Whether the scope is about repos (and so needs the token to name at
    /// least one), as opposed to package namespaces or accounts.
    pub fn is_repo_bound(self) -> bool {
        matches!(
            self,
            ApiScope::RepoRead
                | ApiScope::RepoWrite
                | ApiScope::RepoMerge
                | ApiScope::RepoAdmin
                | ApiScope::TrackerRead
                | ApiScope::TrackerWrite
        )
    }

    /// Whether a token with this scope can already do everything `other` lets
    /// it, on the same repos.
    pub fn implies(self, other: ApiScope) -> bool {
        self == other
            || match self {
                ApiScope::RepoAdmin => {
                    matches!(other, ApiScope::RepoRead | ApiScope::RepoWrite | ApiScope::RepoMerge)
                }
                ApiScope::RepoWrite | ApiScope::RepoMerge => other == ApiScope::RepoRead,
                ApiScope::TrackerWrite => other == ApiScope::TrackerRead,
                ApiScope::PackagesWrite => other == ApiScope::PackagesRead,
                ApiScope::AccountWrite => other == ApiScope::AccountRead,
                ApiScope::AdminWrite => other == ApiScope::AdminRead,
                ApiScope::RepoRead
                | ApiScope::RepoCreate
                | ApiScope::TrackerRead
                | ApiScope::PackagesRead
                | ApiScope::AccountRead
                | ApiScope::AdminRead => false,
            }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            ApiScope::RepoRead => "repo:read",
            ApiScope::RepoWrite => "repo:write",
            ApiScope::RepoMerge => "repo:merge",
            ApiScope::RepoAdmin => "repo:admin",
            ApiScope::RepoCreate => "repo:create",
            ApiScope::TrackerRead => "tracker:read",
            ApiScope::TrackerWrite => "tracker:write",
            ApiScope::PackagesRead => "packages:read",
            ApiScope::PackagesWrite => "packages:write",
            ApiScope::AccountRead => "account:read",
            ApiScope::AccountWrite => "account:write",
            ApiScope::AdminRead => "admin:read",
            ApiScope::AdminWrite => "admin:write",
        }
    }
}

/// One WebAuthn credential (passkey) a user registered — a second factor
/// after the password, and, being a discoverable credential, a way to sign
/// in on its own. Keyed by [`Self::key`] (a digest of the credential id,
/// see `access::passkey_key`) rather than the id itself: an id may run to
/// 1023 bytes, which base64-encoded no longer fits an S3 key.
#[derive(Debug, Default, Clone, Serialize, Deserialize, Entity)]
#[entity(collection = ".conf/passkeys", without_history)]
pub struct Passkey {
    #[serde(default)]
    #[entity(key)]
    pub key: String,
    /// The credential id as the browser sends it (base64url) — compared
    /// against the one a sign-in names before this record is trusted, so a
    /// digest collision can't hand one user's record to another's key.
    #[serde(default)]
    pub credential_id: String,
    /// [`User::uid`], not username, so a renamed owner keeps the passkey.
    #[serde(default)]
    pub owner_uid: Uid,
    /// The COSE_Key as registered, base64url — re-parsed on every sign-in.
    #[serde(default)]
    pub public_key: String,
    /// The authenticator's signature counter after its last use; a value
    /// that doesn't move forward is refused (see `webauthn::verify_assertion`).
    #[serde(default)]
    pub sign_count: u32,
    /// Display-only, chosen by the owner — never parsed.
    #[serde(default)]
    pub label: String,
    /// A synced (multi-device) passkey rather than one bound to a single
    /// hardware key. Shown to the owner, never used to decide anything.
    #[serde(default)]
    pub backup_eligible: bool,
    /// `format_unix_secs`-formatted.
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub last_used_at: Option<String>,
}

/// A shared namespace multiple users can push into — a repo lives at
/// `<group>/<repo>` the same way a personal one lives at
/// `<username>/<repo>`. Membership is direct and GitLab-shaped:
/// [`Self::members`] maps a user uid to the one [`Permission`] they hold on
/// *every* repo in the group, with no per-repo entry for any of them.
/// [`Permission::Owner`] in that map is also what "may run the group
/// itself" means (see `access::can_manage_group`), so there is no separate
/// owner list beside it.
///
/// [`Self::name`] is the group's *full path* (`parent/child` for a
/// subgroup), which is simultaneously its repo namespace and its own
/// storage key — so the ancestor chain of any group is readable straight off
/// the name (`access::ancestor_group_names`) instead of walking
/// [`Self::parent`] pointers on a permission check, which is a hot path.
/// `parent` is still stored: it keys the child-group index
/// (`access::child_group_index_op`), which is the only way to enumerate a
/// group's subgroups without scanning every group in the bucket.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize, Entity)]
#[entity(collection = ".conf/groups", without_history)]
pub struct Group {
    /// Same idea as [`User::uid`] — minted once at `add_group` time,
    /// resolved back to the current `name` via [`Self::UID_INDEX`]
    /// (`.conf/groups.index/uid/<uid>.json`), see `access::resolve_group_uid`.
    #[serde(default)]
    #[entity(index)]
    pub uid: Uid,
    #[entity(key)]
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    /// User uid → the tier that user holds across the whole group, not
    /// usernames: a deleted user simply stops resolving (via
    /// `access::resolve_user_uid`) instead of a stale username silently
    /// matching whichever *different* user later claims that name.
    #[serde(default)]
    pub members: BTreeMap<Uid, Permission>,
    /// The enclosing group's uid, `None` for a top-level group. Only ever
    /// set at creation (`auth::domain::group::create`) — there is no
    /// move-subgroup flow, since [`Self::name`] carries the path and moving
    /// one would mean rewriting every descendant's name, namespace claim and
    /// owned repos' `full_name` in one non-atomic sweep.
    #[serde(default)]
    pub parent: Option<Uid>,
    /// Same cap as [`User::storage_quota_bytes`], for every repo this group
    /// owns instead of a personal namespace. Not inherited by a subgroup,
    /// which owns its own repos: `access::quota::check` compares against
    /// whichever group actually owns the repo being pushed to.
    #[serde(default)]
    pub storage_quota_bytes: Option<u64>,
    /// Pre-[`Self::members`] membership, kept only so that upgrading a
    /// bucket doesn't silently revoke everyone: [`Self::role_of`] still
    /// honors it, and `migrations::group_members` (applied automatically at
    /// server startup) folds it into `members` — subset-scoped teams become
    /// explicit per-repo grants on each member's own `User::repos`, the only
    /// lossless place for them — then clears both fields. Renamed rather than dropped so every
    /// call site that used to read them is a compile error instead of
    /// silently reading an empty default.
    #[serde(default, rename = "owners", skip_serializing_if = "BTreeSet::is_empty")]
    pub legacy_owners: BTreeSet<Uid>,
    /// See [`Self::legacy_owners`].
    #[serde(default, rename = "teams", skip_serializing_if = "Vec::is_empty")]
    pub legacy_teams: Vec<Team>,
}

impl Group {
    /// `user_uid`'s tier across every repo in this group — the direct
    /// [`Self::members`] entry, raised by whatever the legacy fields still
    /// grant: a `legacy_owners` entry reads as [`Permission::Owner`], and a
    /// legacy team covering *every* repo in the group (`Team::repos` unset)
    /// reads as that team's own tier. A legacy team scoped to a subset of
    /// repos is deliberately absent here — group-wide is not what it
    /// granted; see [`Self::legacy_repo_role`].
    pub fn role_of(&self, user_uid: &Uid) -> Option<Permission> {
        let legacy_owner = self.legacy_owners.contains(user_uid).then_some(Permission::Owner);
        let legacy_team = self
            .legacy_teams
            .iter()
            .filter(|t| t.repos.is_none() && t.members.contains(user_uid))
            .map(|t| t.permission)
            .max();
        [self.members.get(user_uid).copied(), legacy_owner, legacy_team]
            .into_iter()
            .flatten()
            .max()
    }

    /// Every user with a group-wide tier here, [`Self::members`] raised by
    /// whatever the legacy fields still grant — what the group page renders
    /// and what the `group-members` data migration writes back into `members`. A user
    /// whose only legacy grant is a subset-scoped team is deliberately
    /// absent: they hold no group-wide tier at all (see
    /// [`Self::legacy_repo_role`]).
    pub fn effective_members(&self) -> BTreeMap<Uid, Permission> {
        let mut out = self.members.clone();
        let legacy = self
            .legacy_owners
            .iter()
            .chain(self.legacy_teams.iter().flat_map(|t| t.members.iter()));
        for uid in legacy {
            // `role_of` already folds this user's own `members` entry in, so
            // whatever it returns is never lower than what's already there.
            if let Some(perm) = self.role_of(uid) {
                out.insert(uid.clone(), perm);
            }
        }
        out
    }

    /// What the legacy subset-scoped teams alone grant `user_uid` on one
    /// specific repo — the half of [`Self::legacy_teams`] that
    /// [`Self::role_of`] can't express, since it applies to `repo_uid` and
    /// nothing else in the group.
    pub fn legacy_repo_role(&self, user_uid: &Uid, repo_uid: &Uid) -> Option<Permission> {
        self.legacy_teams
            .iter()
            .filter(|t| t.members.contains(user_uid))
            .filter(|t| t.repos.as_ref().is_some_and(|set| set.contains(repo_uid)))
            .map(|t| t.permission)
            .max()
    }
}

/// Pre-[`Group::members`] membership: a subset of a group's members sharing
/// one [`Permission`] on either every repo in the group (`repos: None`) or a
/// specific list of them (`repos: Some(..)`, repo uids). Nothing creates
/// these any more — see [`Group::legacy_teams`] for why they're still read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Team {
    pub name: String,
    /// User uids — see [`Group::members`]'s doc comment for why not usernames.
    #[serde(default)]
    pub members: BTreeSet<Uid>,
    pub permission: Permission,
    #[serde(default)]
    pub repos: Option<BTreeSet<Uid>>,
}
