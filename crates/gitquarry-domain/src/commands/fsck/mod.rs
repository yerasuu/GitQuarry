//! `gitquarry fsck`: operator command that scans every repo under
//! [`gitquarry_core::storage::REPOS_PREFIX`] for objects that don't match what gitquarry
//! or one of its modules ever writes for a repo
//! ([`gitquarry_core::backup::inventory::classify`]) — the same class of surprise that
//! broke the first `migrate-repos-prefix --apply` run: a provider's S3
//! console had left zero-byte "folder" placeholder objects (keys ending in
//! `/`) sitting inside a repo's own prefix.
//!
//! Two tiers, on purpose:
//! - a trailing-slash placeholder is unambiguously not real data (gitquarry
//!   never writes one), so `--apply` cleans it up automatically;
//! - anything else unrecognized might be someone's real (if unusual) data —
//!   reported only, never deleted automatically. Deleting real bucket data
//!   without asking isn't this command's call to make.
//!
//! It also reports a repo with no `.conf/config.json`. The server treats one
//! as if it didn't exist, because its visibility, protections and deletion
//! went with that object, so nothing else tells an operator why it vanished. A
//! repo that lost its `refs.json` is reported for the same reason, and so is a
//! `.pack` without its `.idx` or the reverse, which git can't read.
//!
//! And it reports a name a repo was moved away from and still holds, which
//! `--apply` releases, see `names`; the redirects that outlived their use,
//! which `--apply` removes, see `redirects`; the leases left on the mirrors of
//! purged repos, which it removes too, see `leases`; the secrets shared with
//! instances that are no sister any more, which it deletes, see `sister_secrets`; the permissions that a
//! group's team may have been given by mistake, see `team_grants`; the
//! accounts that hold a private GPG key, which it removes, see `gpg_private_keys`; and the users
//! and groups that lost the reservation of their name, addresses or keys, which
//! `--apply` makes again, see `reservations`; and the avatar images that no
//! user has in use, which it deletes, see `orphan_avatars`; and the bytes of release
//! assets that no release lists, which it deletes a day after it first saw them,
//! see `unlisted_assets`; and the index entries of access tokens that no longer
//! exist, which it deletes, see `token_entries`.
//!
//! `--archived-credentials` runs a different check instead, see
//! `archived_credentials`, and so does `--revoked-token-copies`, see
//! `revoked_token_copies`. `--unfinished-repos` is another one, see
//! `unfinished_repos`.
//!
//! `--inherited-data` only reports, see `inherited_data`.

mod archived_credentials;
mod git;
mod gpg_private_keys;
mod inherited_data;
mod leases;
mod names;
mod orphan_avatars;
mod redirects;
mod reservations;
mod revoked_token_copies;
mod sister_secrets;
mod team_grants;
mod token_entries;
mod trail;
mod unfinished_repos;
mod unlisted_assets;

use anyhow::{Context, Result, bail};
use gitquarry_core::backup::inventory;
use gitquarry_core::domain::unfinished_creation;
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::{config, storage};
use gpg_private_keys::GpgPrivateKeys;
use leases::OrphanLeases;
use names::FormerNames;
use orphan_avatars::OrphanAvatars;
use redirects::EndedRedirects;
use reservations::LostReservations;
use sister_secrets::SisterSecrets;
use std::collections::HashSet;
use team_grants::TeamGrants;
use token_entries::TokenEntries;
use tracing::{info, warn};
use unlisted_assets::UnlistedAssets;

const REPO_CONFIG_SUFFIX: &str = ".conf/config.json";

const USAGE: &str = "\
usage:
  gitquarry fsck [--bucket NAME] [--apply]
  gitquarry fsck --archived-credentials [--bucket NAME] [--apply]
  gitquarry fsck --revoked-token-copies [--bucket NAME] [--apply]
  gitquarry fsck --unfinished-repos [--bucket NAME] [--apply]
  gitquarry fsck --inherited-data [--bucket NAME]
  gitquarry fsck --git [--repo NAME] [--tmp-dir PATH] [--timeout SECS] [--bucket NAME]

Scans every repo under repos/ looking for objects that gitquarry doesn't
write: empty-folder placeholders (key ending in '/', the same issue that
broke the first migrate-repos-prefix run) are listed and, with --apply,
deleted -- they're 0 bytes, gitquarry never writes one. Anything else
unexpected is only reported, never auto-deleted: it could be real data
even if unusual, this tool doesn't get to decide to delete it. A repo
without its .conf/config.json is reported too, never repaired: the server
answers that it doesn't exist until that object is put back. 'gitquarry
restore --repo UID' does it from a backup, and puts the repo's refs back to
that backup too (with --overwrite-refs, if they differ);
'gitquarry recreate-repo-config UID' writes a new private
one and leaves the refs alone. A repo that lost its refs.json is reported as
well ('gitquarry restore --repo UID' brings it back), and so is half a pack: a
.pack without its .idx or the reverse, normal only while a push or a repack
is under way. So is a name a repo had before a move that couldn't release
it: it opens nothing, but nobody else can take it. --apply releases it, unless
the repo's current name doesn't lead to the repo, when it is the only name it
has left. If that is because another repo took the new name during the move,
the repo opens under no name, and --apply puts it back under the former one,
with that name's owner. And so is a redirect from a former name whose repo was purged, or
whose name another repo or a group has taken: --apply removes it, except on a
backup's replica, where it exits 1 if there are any. The same goes for the
lease that a server killed during a mirror sync left on a repo purged since,
and for the secret shared with a sister instance that is unlinked or no sister
any more, which versions up to 0.7 left in a bucket on the local files engine.
One that doesn't open is only reported.

It also lists, and never changes, the permissions that the 0.5 migration from
teams to group members may have given by mistake: those on a repo with no
config.json, which count again once it has one, and those on a repo that had
left the team's group, as far as the audit trail tells. Remove a wrong one in
the repo's settings; saving a right one there again takes it off this list.

And it lists, by fingerprint and never the key, the accounts whose stored GPG
key is a private one, which versions up to 0.7 accepted. --apply removes those
keys and nothing else of the account, except on a backup's replica, and exits 1
if an account couldn't be read or changed. Snapshots and replicas made before
keep the key, so its owner should take it as exposed and revoke it.

It also lists the users and groups whose name, emails or ssh keys are no longer
reserved for them, which versions up to 0.7 could cause: another account could
take them. --apply reserves them again, except on a backup's replica. One that
two accounts have, or that a repo took as its name, is only reported, and while
a user's record can't be read no email or key is reserved, since it may be
theirs: --apply exits 1 for each it had to leave.

And it lists the avatar images that no user has in use: those of users that
don't exist, which versions up to 0.7 left in the bucket when they deleted a
user, and those that a user replaced or removed and the bucket kept. --apply
deletes them, except on a backup's replica, and never one of a user whose record
can't be read. A user uploading an avatar at that moment may have to try again.

It also lists the bytes of release assets that neither a release nor its trash
lists: the bucket kept them when the asset was deleted, or the server was killed
during the upload. Another server may still be uploading them, so it takes two
runs with --apply: the first notes them, and one at least 24 hours later deletes
those still in no release. Never on a backup's replica, nor in a repo with a
release or a trash record that can't be read.

And it lists the index entries of personal and federation access tokens that
don't exist any more, which revocations by earlier versions could leave. They
open nothing. --apply deletes them, except on a backup's replica, and never one
of a token that exists or is being created. Don't run it with --apply while a
backup is being restored into the bucket: that brings the entries back before
their tokens.

With --archived-credentials it scans nothing of the above and instead counts,
per collection, the sealed copies the storage archived of deleted users,
personal and federation access tokens, peer credentials, external or
publish mirrors and webhooks (deletes made before those were purged on
delete). Counts
only, never contents. --apply forgets them and counts again: exit 1 if any
copy is left.

With --revoked-token-copies it lists the sealed copies the storage archived of
the index entries of personal and federation access tokens revoked by earlier
versions: whose each token was, and which repos it made. --apply deletes them, notes it in the
audit log and looks again: exit 1 if any is left. Refused on a backup's
replica. It never deletes those of a token that exists, nor what doesn't open,
isn't named as expected or is of a token with no record of its deletion, which
it lists instead. The archived events of a revoked token's own audit trail are
counted and kept, since part of what they say is nowhere else.

With --unfinished-repos it lists what forks and other repo creations left
under repos/<uid>/ when the server was killed before the repo existed: objects
with no refs.json and no .conf/config.json, which no page or quota shows.
Another instance may still be copying them, so it takes two runs with --apply:
the first notes what is there, and one at least 24 hours later deletes it if
nothing changed since. Without --apply nothing is written, and it says how long
each one has left. A repo that lost its refs.json is listed too, never deleted,
and so is what holds issues, a board, milestones or release trash.
--apply is refused on a backup's replica.

With --inherited-data it lists the forks and repos made from a template that
hold draft releases, release trash or issues, comments, board and milestones
of the repo they were copied from: copies took them until that was fixed.
Each finding says how sure it is ('certain', 'likely' or 'possible') and why.
Report only, nothing is written or deleted, keys and counts but never
contents. Exit 0 with or without findings, 1 if something couldn't be read.

With --git it checks that every object each repo's refs reach is in the
bucket's packs ('git fsck --connectivity-only' on a temporary local copy),
for --repo NAME or, without it, every repo. Report only, nothing is written
or deleted; exit 1 if any repo has problems or can't be rebuilt. Each repo is
downloaded whole under --tmp-dir (default: the system temp dir, often a tmpfs;
make sure it has room for the largest repo) and git gets --timeout seconds
(default 900) per repo before it is killed. It can run beside the server: a
repo that looks broken but changed during its check (a push, a repack) is
checked again, and reported if it never stays still.";

const DEFAULT_GIT_TIMEOUT_SECS: u64 = 900;

enum Finding {
    /// Zero-byte, key ends in `/` — safe to auto-delete with `--apply`.
    EmptyFolderMarker,
    /// Doesn't match any known shape — reported only.
    Unexpected,
}

pub async fn run(rest: &[String]) -> Result<()> {
    let mut bucket_arg: Option<String> = None;
    let mut apply = false;
    let mut archived_credentials = false;
    let mut revoked_copies = false;
    let mut unfinished = false;
    let mut inherited = false;
    let mut git_check = false;
    let mut repo_arg: Option<String> = None;
    let mut tmp_dir: Option<std::path::PathBuf> = None;
    let mut timeout_secs: Option<u64> = None;
    let mut it = rest.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--bucket" => bucket_arg = Some(it.next().cloned().context("--bucket needs a value")?),
            "--apply" => apply = true,
            "--archived-credentials" => archived_credentials = true,
            "--revoked-token-copies" => revoked_copies = true,
            "--unfinished-repos" => unfinished = true,
            "--inherited-data" => inherited = true,
            "--git" => git_check = true,
            "--repo" => repo_arg = Some(it.next().cloned().context("--repo needs a value")?),
            "--tmp-dir" => tmp_dir = Some(it.next().context("--tmp-dir needs a value")?.into()),
            "--timeout" => {
                let secs: u64 = it
                    .next()
                    .context("--timeout needs a value")?
                    .parse()
                    .context("--timeout takes a whole number of seconds")?;
                if secs == 0 {
                    bail!("--timeout must be at least 1 second");
                }
                timeout_secs = Some(secs);
            }
            "--help" | "-h" => {
                println!("{USAGE}"); // stdout, not tracing, because --help output is the CLI's answer
                return Ok(());
            }
            other => bail!("unexpected argument: {other}\n\n{USAGE}"),
        }
    }

    if repo_arg.is_some() && !git_check {
        bail!("--repo only goes with --git\n\n{USAGE}");
    }
    if (tmp_dir.is_some() || timeout_secs.is_some()) && !git_check {
        bail!("--tmp-dir and --timeout only go with --git\n\n{USAGE}");
    }
    if git_check && (apply || archived_credentials) {
        bail!("--git only reports: it doesn't combine with --apply or --archived-credentials\n\n{USAGE}");
    }
    if unfinished && (git_check || archived_credentials) {
        bail!("--unfinished-repos doesn't combine with --git or --archived-credentials\n\n{USAGE}");
    }
    if inherited && (apply || archived_credentials || git_check || unfinished) {
        bail!("--inherited-data only reports, on its own: it doesn't combine with --apply or another check\n\n{USAGE}");
    }

    if revoked_copies && (archived_credentials || git_check || unfinished || inherited) {
        bail!("--revoked-token-copies doesn't combine with another check\n\n{USAGE}");
    }

    let config_path = config::Config::resolve_path()?;
    let conf =
        config::Config::load_from(&config_path).with_context(|| format!("couldn't read {}", config_path.display()))?;
    let bucket = match bucket_arg {
        Some(b) => b,
        None => conf
            .default_bucket_name()
            .map(str::to_string)
            .context("--bucket NAME required (config has more than one bucket and no default_bucket)")?,
    };
    let bucket_cfg = conf.bucket(&bucket)?.clone();
    let backend = storage::build_backend(&bucket_cfg)?.backend;
    if git_check {
        let cipher =
            gitquarry_core::crypto::bootstrap::open_cipher(backend.as_ref(), bucket_cfg.passphrase.expose()).await?;
        gitquarry_core::migrations::ensure_readable(backend.as_ref(), &cipher).await?;
        let limits = git::Limits {
            tmp_dir,
            timeout: std::time::Duration::from_secs(timeout_secs.unwrap_or(DEFAULT_GIT_TIMEOUT_SECS)),
        };
        return git::run(backend, cipher, repo_arg.as_deref(), &limits).await;
    }
    if revoked_copies {
        // Never creates one: a bucket that isn't initialized has no tokens.
        let cipher =
            gitquarry_core::crypto::bootstrap::open_cipher(backend.as_ref(), bucket_cfg.passphrase.expose()).await?;
        gitquarry_core::migrations::ensure_readable(backend.as_ref(), &cipher).await?;
        return revoked_token_copies::run(backend.as_ref(), &cipher, apply).await;
    }
    if unfinished {
        // Never creates one: a bucket that isn't initialized has no leftovers.
        let cipher =
            gitquarry_core::crypto::bootstrap::open_cipher(backend.as_ref(), bucket_cfg.passphrase.expose()).await?;
        gitquarry_core::migrations::ensure_readable(backend.as_ref(), &cipher).await?;
        return unfinished_repos::run(&backend, &cipher, apply).await;
    }
    if inherited {
        // Never creates one: a report leaves the bucket as it was.
        let cipher =
            gitquarry_core::crypto::bootstrap::open_cipher(backend.as_ref(), bucket_cfg.passphrase.expose()).await?;
        gitquarry_core::migrations::ensure_readable(backend.as_ref(), &cipher).await?;
        return inherited_data::run(&backend, &std::sync::Arc::new(cipher)).await;
    }
    if archived_credentials {
        return archived_credentials::run(backend.as_ref(), bucket_cfg.passphrase.expose(), apply).await;
    }

    let repos = storage::remote::list_repo_paths(backend.as_ref()).await?;
    let mut markers = Vec::new();
    let mut unexpected = Vec::new();
    let mut without_config: Vec<&Uid> = Vec::new();
    let mut half_packs = Vec::new();
    let mut with_releases = Vec::new();
    for repo in &repos {
        let prefix = format!("{}/{repo}/", storage::REPOS_PREFIX);
        let keys = storage::list_all_keys(backend.as_ref(), &prefix).await?;
        if !keys
            .iter()
            .any(|key| key.strip_prefix(&prefix) == Some(REPO_CONFIG_SUFFIX))
        {
            without_config.push(repo);
        }
        half_packs.extend(unpaired_packs(&keys));
        let releases = format!("{prefix}releases/");
        if keys.iter().any(|key| key.starts_with(&releases)) {
            with_releases.push(repo.as_str());
        }
        for (key, finding) in scan_repo(keys, &prefix) {
            match finding {
                Finding::EmptyFolderMarker => markers.push(key),
                Finding::Unexpected => unexpected.push(key),
            }
        }
    }

    let without_refs = unfinished_creation::repos_without_manifest(&backend).await?;
    let former_names = FormerNames::find(backend.as_ref(), &bucket_cfg).await?;
    let ended_redirects = EndedRedirects::find(backend.as_ref(), &bucket_cfg).await?;
    let orphan_leases = OrphanLeases::find(backend.as_ref(), &bucket_cfg).await?;
    let team_grants = TeamGrants::find(backend.as_ref(), &bucket_cfg).await?;
    let gpg_private_keys = GpgPrivateKeys::find(backend.as_ref(), &bucket_cfg).await?;
    let reservations = LostReservations::find(backend.as_ref(), &bucket_cfg).await?;
    let sister_secrets = SisterSecrets::find(backend.as_ref(), &bucket_cfg).await?;
    let orphan_avatars = OrphanAvatars::find(backend.as_ref(), &bucket_cfg).await?;
    let unlisted_assets = UnlistedAssets::find(&backend, &bucket_cfg, &with_releases).await?;
    let token_entries = TokenEntries::find(backend.as_ref(), &bucket_cfg).await?;

    if markers.is_empty()
        && unexpected.is_empty()
        && without_config.is_empty()
        && without_refs.is_empty()
        && half_packs.is_empty()
        && former_names.is_empty()
        && ended_redirects.is_empty()
        && orphan_leases.is_empty()
        && team_grants.is_empty()
        && gpg_private_keys.is_empty()
        && reservations.is_empty()
        && sister_secrets.is_empty()
        && orphan_avatars.is_empty()
        && unlisted_assets.is_empty()
        && token_entries.is_empty()
    {
        info!("gitquarry: fsck clean -- {} repo(s) checked, nothing odd.", repos.len());
        return Ok(());
    }

    if !without_config.is_empty() {
        warn!("repos without a config.json (served to nobody, see 'gitquarry fsck --help'):");
        for repo in &without_config {
            warn!("  - {}/{repo}", storage::REPOS_PREFIX);
        }
    }
    if !without_refs.is_empty() {
        warn!("repos without a refs.json ('gitquarry restore --repo UID' brings one back from a backup):");
        for repo in &without_refs {
            warn!("  - {}/{repo}", storage::REPOS_PREFIX);
        }
    }
    if !half_packs.is_empty() {
        warn!("packs without their other half, .pack or .idx (check again once no push or repack is under way):");
        for key in &half_packs {
            warn!("  - {key}");
        }
    }
    if !markers.is_empty() {
        info!("empty-folder placeholders (0 bytes, key ending in '/'):");
        for key in &markers {
            info!("  - {key}");
        }
    }
    if !unexpected.is_empty() {
        warn!("unexpected objects (NOT auto-deleted, review by hand):");
        for key in &unexpected {
            warn!("  - {key}");
        }
    }

    former_names.report();
    ended_redirects.report();
    orphan_leases.report();
    team_grants.report();
    gpg_private_keys.report();
    reservations.report();
    sister_secrets.report();
    orphan_avatars.report();
    unlisted_assets.report();
    token_entries.report();

    if !apply {
        info!(
            "(dry-run -- run again with --apply to delete the placeholders, put back or release the former names, \
             remove the redirects, leases, sister secrets, private GPG keys, unused avatar images, index entries of \
             revoked tokens and, 24 hours after a first --apply, release assets in no release, and restore the lost \
             reservations)"
        );
        return Ok(());
    }
    if markers.is_empty()
        && former_names.is_empty()
        && ended_redirects.is_empty()
        && orphan_leases.is_empty()
        && gpg_private_keys.is_empty()
        && reservations.none_lost()
        && sister_secrets.none_orphan()
        && orphan_avatars.none_orphan()
        && unlisted_assets.none_unlisted()
        && token_entries.none_orphan()
    {
        info!("nothing --apply can fix (what was found is left untouched).");
        return Ok(());
    }

    if !markers.is_empty() {
        let deleted = backend.delete_many(&markers).await.and_then(storage::all_deleted);
        deleted.context("deleting placeholders")?;
        info!("gitquarry: {} placeholder(s) deleted.", markers.len());
    }
    let stranded = former_names.put_back(backend.as_ref()).await?;
    let unreleased = former_names.release(backend.as_ref()).await;
    let unremoved = ended_redirects.remove(backend.as_ref()).await?;
    let leases_left = orphan_leases.remove(backend.as_ref()).await?;
    let unreserved = reservations.restore(backend.as_ref()).await?;
    let secrets_left = sister_secrets.delete(backend.as_ref()).await?;
    let avatars_left = orphan_avatars.delete(backend.as_ref()).await?;
    let assets_left = unlisted_assets.delete(&backend).await?;
    let entries_left = token_entries.delete(backend.as_ref()).await?;
    let may_hold_private_keys = gpg_private_keys.remove(backend.as_ref()).await?;
    if stranded > 0 {
        bail!("{stranded} repo(s) couldn't be put back under a name that opens them, see above");
    }
    if unreleased > 0 {
        bail!("{unreleased} former name(s) couldn't be released, see above");
    }
    if unremoved > 0 {
        bail!("{unremoved} redirect(s) weren't removed, see above");
    }
    if leases_left > 0 {
        bail!("{leases_left} lease(s) weren't removed, see above");
    }
    if unreserved > 0 {
        bail!("{unreserved} lost reservation(s) weren't restored, see above");
    }
    if secrets_left > 0 {
        bail!("{secrets_left} sister secret(s) weren't deleted, see above");
    }
    if avatars_left > 0 {
        bail!("{avatars_left} avatar image(s) weren't deleted, see above");
    }
    if assets_left > 0 {
        bail!("{assets_left} unlisted release asset(s) weren't noted or deleted, see above");
    }
    if entries_left > 0 {
        bail!("{entries_left} index entr(y/ies) of revoked tokens weren't deleted, see above");
    }
    if may_hold_private_keys > 0 {
        bail!("{may_hold_private_keys} account(s) may still hold a private GPG key, see above");
    }
    Ok(())
}

/// The `.pack` and `.idx` keys among `keys` whose other half isn't there.
fn unpaired_packs(keys: &[String]) -> Vec<String> {
    let present: HashSet<&str> = keys.iter().map(String::as_str).collect();
    keys.iter()
        .filter(|key| {
            let other = match key.strip_suffix(".pack") {
                Some(base) => format!("{base}.idx"),
                None => match key.strip_suffix(".idx") {
                    Some(base) => format!("{base}.pack"),
                    None => return false,
                },
            };
            key.contains("/objects/pack/pack-") && !present.contains(other.as_str())
        })
        .cloned()
        .collect()
}

/// Classifies whichever of `keys`, all under `prefix` (one repo's own
/// `repos/<repo>/`), isn't one of the shapes gitquarry itself writes.
fn scan_repo(keys: Vec<String>, prefix: &str) -> impl Iterator<Item = (String, Finding)> {
    keys.into_iter().filter_map(move |key| {
        let finding = classify(&key, key.strip_prefix(prefix)?)?;
        Some((key, finding))
    })
}

/// `None` for anything gitquarry or one of its modules writes for a repo,
/// which backup's inventory already has to know. That one takes everything
/// under `objects/pack/` for git data; only pack pairs are, retired ones
/// included.
fn classify(key: &str, suffix: &str) -> Option<Finding> {
    if suffix.is_empty() || suffix.ends_with('/') {
        return Some(Finding::EmptyFolderMarker);
    }
    let known = match suffix.strip_prefix("objects/pack/") {
        Some(name) => name.starts_with("pack-") && (name.ends_with(".pack") || name.ends_with(".idx")),
        None => inventory::classify(key) != inventory::Class::Unknown,
    };
    (!known).then_some(Finding::Unexpected)
}
