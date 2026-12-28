# Changelog

Every release of GitQuarry, newest first. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
SemVer as it reads below 1.0: in `0.y.z`, `y` is the breaking slot. For a
server, "breaking" means CLI flags, `gitquarry.toml` keys, ssh/HTTP routes or
the bucket layout.

Each entry says what an operator or user will notice. The technical record —
modules, functions, constants, deploy steps — is in
[`tag-changelog/vX.Y.Z.md`](tag-changelog/), which is also what `/_changelog`
serves for the running version.

## [0.8.0] — 2026-12-27

Release notes: [`tag-changelog/v0.8.0.md`](tag-changelog/v0.8.0.md).

This release lets you run a server without the web UI, managing it from the command line, and adds release sync for external mirrors, an MCP server for AI clients and issue tracking from `gq` and the API. It also brings a large round of fixes to security, mirrors, backups and federation.

**Before upgrading**, read Breaking and Upgrade notes. It is not a rolling update: you have to stop every 0.7.0 process, take a backup you can go back to, and check your configuration. Once the new version has stored new data, 0.7.0 can no longer open the bucket.

### Breaking

- **No rolling update.** Stop every 0.7.0 process (server, hooks, commands and modules) before starting 0.8.0. A module of a different version than the server is refused on every call and shows in `/_readyz`.
- **Rollback is limited.** From the first push, upload or release (or the first start with `[artifacts]` on), 0.7.0 refuses to open the bucket. The only way back is a replica or copy made by 0.7.0 that it can still open; 0.7.0 can't restore snapshots made by 0.8.0.
- On MinIO and Cloudflare R2, and other stores that can't delete on condition, a deleted object leaves a 20-byte `s3db deleted object` marker. Remove those objects before going back to 0.7.0 or opening such a copy as a `local` bucket. See [docs/configuration.md](docs/configuration.md#endpoints-without-conditional-deletes).
- **Known limitation on MinIO:** a name that puts `.json/` inside a stored path is refused. Packages whose names end in `.json` (such as `tsconfig.json`) take no new version (publishing answers 500), subgroups can't be created under a group ending in `.json`, and a ban from a sister instance with such a name isn't taken. Existing data can be read, overwritten and deleted, but not restored once deleted. AWS S3 and RustFS are not affected.
- The `resilience` keys `base_backoff`, `circuit_breaker.open_duration` and `cache.ttl` are now `base_backoff_ms`, `circuit_breaker.open_duration_ms` and `cache.ttl_ms`. The old names still work with a warning; using both is refused.
- With `allow_push_create = true`, a repo created by an ssh push is now **private**, not public. Set `push_create_visibility = "public"` to keep the old behaviour, and review repos that earlier pushes made public.
- Merging through the API needs the new `repo:merge` token scope (or `repo:admin`); `repo:write` no longer merges. Federation tokens need the new "merge" permission to merge, and a read-only federation token can no longer open or comment on merge requests.
- Before downgrading, revoke tokens that have `repo:merge`, and federation tokens that must not merge: an older version lets every read+write federation token merge again.
- `[mirrors] asset_trusted_cidrs` is refused at startup. Set it per forge host under `[mirrors.forges."HOST"]`.
- `gitquarry-federation.toml` needs a new key, `instance_name`. Use the name other instances linked this one under, or have them delete and relink it.
- `gitquarry-federation` now refuses to start on unsafe or unknown settings it used to accept: non-loopback `listen` or `core_internal_url` without `allow_non_loopback`, a `core_internal_url` without `/_internal`, public URLs that aren't `https://` (`ssh://` for git) or point to internal addresses without `allow_insecure_peers`, `auto_link_min_sources = 0`, and unknown keys.
- A backup to a replica made by 0.7.0, scheduled ones included, now fails without writing once the live bucket holds data 0.7.0 can't read. Choose another destination, or run `gitquarry backup --raise-replica-floor` to give up that way back. **Until then you get no new backups there.**
- `gitquarry restore` now writes nothing if live branches, tags or default branch differ from the backup (for a single repo, or a snapshot with git data), and lists what differs. `--overwrite-refs` restores anyway, undoing later changes.
- `gitquarry-tracker` no longer starts on a non-loopback address without `allow_non_loopback = true`.
- Anonymous git access to a repo that doesn't exist now asks for a login, and group pages, profiles and group packages answer "not found" to non-members.
- Webhook payloads leave out `head_sha` and `merge_commit_sha` when unknown, the API hides merge request numbers from tokens that can't read them, and `gitquarry migrate --apply` exits 1 when a migration is incomplete.

### Added

**Running the server**

- The web UI can be turned off with `[web] enabled = false`; git, LFS, API, downloads, packages, webhooks and health checks keep working. See [docs/operations.md](docs/operations.md#running-without-the-web-ui).
- New server commands cover what the web did: `gitquarry init`, `admin create`, `token`, `user`, `repo`, `webhook`, `mirror`, `publish-mirror`, `settings` and `federation`.
- `gitquarry repos grant`, `revoke` and `move --drop-grants` change permissions across selected repos; `repos list --usage` and `reconcile-usage` report and correct storage usage.
- `gitquarry fsck` finds and can repair many leftovers and inconsistencies, including lost name, email and key reservations, lost repository names, orphaned files and archived credentials. Some options only report.
- `gitquarry recreate-repo-config` gives a repo with a missing configuration a new private one without touching its branches.
- `gitquarry restore --keep-refs` restores a snapshot while keeping the git data of repos that have changed.
- New settings: `[maintenance] repack_at_packs` (automatic repacking, off by default), hook log rotation (`log_max_mib`, 16 MiB by default), `[mirrors] pack_max_memory_mib` (Linux only) and per-peer public rate limits on `/_peers`.
- Blue/green deploys now work with federation, are recorded in the audit log (with `deploy.sh --approved-by`), and have an example deploy runner setup ([docs/deploy-runner.md](docs/deploy-runner.md)). `smoke.sh --no-web-ui` covers instances without the web.
- Releases include a `vendor` source tarball so a version can be rebuilt without crates.io.

**For users**

- Post-quantum SSH keys (`ssh-mldsa44-ed25519`, OpenSSH 10.6 or later) are accepted, and the server adds a second host key of that type (`[ssh] hybrid_host_key = false` leaves it out). Keep a classical key registered too. See `docs/post-quantum.md`.
- Git and LFS over HTTP accept a personal access or federation token as the password, and the username `x-access-token`, so mirrors and GitHub-style tools work.
- Renamed or moved repositories keep answering under the old name: pages, fetches and downloads redirect, and pushes are refused with the new address (unless `allow_push_create` lets the namespace owner create a new repo there, which ends the redirect). This does not apply to moves made before this version.
- `gq mcp` is an MCP server that lets AI clients read and search code, merge requests and issues; `--allow-write` adds limited writes (never merge, review, close or delete). See `docs/cli.md`.
- Issues, milestones and the board can be managed with `gq issue`, `gq milestone`, `gq board` and the API (`tracker:read`, `tracker:write` scopes).
- Issues have a history (including merge requests that close or mention them), search queries such as `is:open label:x assignee:me`, and a Markdown Write/Preview editor. The board can be searched and narrowed to your cards or unassigned ones.
- Packages and versions can be deleted with `npm unpublish` or the API (needs maintainer of the namespace; files no longer used are removed for good).
- You can open a merge request on another instance's repository from the web, and the API now lists merge request comments, reviews and diffs page by page (`gq mr diff`).

**External mirrors**

- Releases can now sync both ways (opt-in per mirror, `sync_releases`), assets included, on GitHub, GitHub Enterprise and Gitea/Forgejo; GitLab syncs release details only. See [docs/mirror-releases.md](docs/mirror-releases.md).
- Releases a mirror deletes go to a release trash you can restore from. **A sync permanently deletes its own trashed items after 30 days** (`release_trash_retention_days`; 0 turns that off).
- Deleted or overwritten branches and tags can be restored, optionally under another name, and the deletion preview now includes releases.

### Changed

- The ssh server no longer offers the `diffie-hellman-group15` to `group18` key exchanges; only clients with no other option are affected.
- The bucket read cache is limited to 256 MiB unless `resilience.cache.max_bytes` says otherwise.
- Unknown configuration keys are now warned about at startup and by `gitquarry config check`, which also fails if an enabled module's config would stop it from starting.
- Archived repositories are fully read-only: releases, merge requests, tags, branches, default branch and mirror sync of releases and merge requests are frozen.
- Merge requests are now written `!N` (issues stay `#N`), including in commit messages and the audit log. Update anything that searches logs for `repo#N`.
- The board has a new lane-and-card layout with per-card and per-column menus; deleting a column asks to confirm.
- Required reviewers, assignees and reviewers must have real access to the repository, and guests' approvals no longer count. Code owners who only had default permission or are global admins need an explicit grant.
- A merge is stopped, with the reason, when `CODEOWNERS` can't be used (symlink, over 3 MiB or over 10,000 rules) or names someone without access.
- Below the Developer role, issue dependencies can only be edited when all affected issues are your own and unlocked.
- Fork and template copies no longer include the source's drafts, release trash, issues, board or milestones (older copies keep them).
- Copies and uploads now respect the storage quota before and during the transfer, and at most 2 repo copies per user (4 per server) run at once.
- Owner quota now counts live release assets, and moving a repo is checked against the destination's quota.
- Comments and descriptions over 64 KiB are refused, and empty comments are no longer accepted.
- Rate limits now apply to searches, issue and board changes, completion lookups, opening peers' merge requests and refused tokens.
- A new backup marks its replica; a server started on a replica doesn't purge, sync or publish mirrors, or run the scheduled backup on its own. See `docs/operations.md`.
- Mirrors report what was held back on purpose (diverged, rate limit, safety stops) apart from real failures. "Codeberg" is now shown as "Gitea/Forgejo (Codeberg)".
- `/_peers` and `/_account/tokens` are now full pages of the site.

### Fixed

- **Lost or undone work:** merges, pushes, repacks, deletions and renames happening at the same time no longer undo each other, drop commits, revive deleted branches or leave repositories unreachable or unreadable.
- **Creating and forking:** it now completes or leaves nothing behind, keeps going if you close the page, and two simultaneous creations of one name can't both succeed. Failures no longer leave private repos public or without an owner.
- **Refused git pushes:** branch or tag names that would break a repository are rejected whole, with the reason.
- **Restore and backup:** backups no longer miss files of releases, packages or repos changed mid-run, damaged objects no longer replace good replica copies, retention no longer deletes the only good copy, and restore no longer causes number collisions, lets an older version open the bucket again, or schedules live repos for purge. Damaged copies already in a replica with the right size are not detected.
- **External mirrors:** many fixes so that deletions don't come back, records needed to restore overwritten commits aren't lost, unstored pulls are retried, hung or oversized forges can't stall or exhaust the server, and forge rate limits are respected.
- **Releases on mirrors:** fixed cases where conflicts, immutable assets, unsynced tags or GitLab edits caused repeated errors or deleted an asset.
- **Peers and federation:** slow or failing peers no longer hold up pages, searches and shutdown; forking from a peer no longer times out after 15 seconds or yields an empty public repo; bans and unlinks are applied reliably.
- **Damaged records:** one unreadable issue, comment, merge request or account no longer hides itself silently or breaks whole lists and pages; you see how many are missing.
- **Accounts and groups:** emails and SSH keys can't end up stuck or shared between accounts, and deleting or creating users and groups can't lock admins out or lose groups.
- **Git LFS:** uploads and private downloads work over HTTP with stored credentials, and quota is counted correctly.
- **Behind proxies:** clone URLs, API links and LFS addresses use `https://` and the right host, including HTTP/2 and IPv6.
- **Forms and pages:** saving keeps milestones, line breaks and typed values; errors and notices follow your language; missing files and refs answer 404; dark theme, form layout and screen-reader labels are improved.
- **Right after a change:** a freshly pushed branch can be used at once for merge requests, protections and releases, and drag-and-drop on the board updates correctly.
- **Operations:** the server and modules stop cleanly on signals, don't hang on a bucket that never answers, and two servers on one bucket no longer run the same backup or mirror sync.

### Security

- **Access revocation takes effect promptly.** Removed permissions, tokens, sessions, keys and accounts stop working within about two seconds, including on open SSH connections. Writes, uploads, pushes and merges are checked again before they are published.
- **Private content no longer leaks** through deleted or restricted repositories, forks and templates, token and fork pages, merge request numbers, peer forks of unlisted repos, or error messages that revealed which users, groups or repositories exist.
- A repository whose configuration is missing is now refused, instead of being treated as public.
- A former repository name no longer keeps giving the previous owner access after a failed rename.
- Approvals and change requests only count from people who still have access, and a new account no longer inherits a deleted one's approvals or tokens.
- `CODEOWNERS` review can no longer be skipped by moving files or using unusual file names, and crafted patterns can't hang the server.
- Secrets are no longer printed in error messages, logs, reports or config errors (private keys pasted as SSH keys, stored records, config values). Private GPG keys are now refused.
- The audit log now records many actions that left no trace: tokens, keys, settings, peers, federation merges and comments, and operator commands.
- Federation is much harder to abuse: anonymous gossip can no longer auto-link an instance, bans cover the instance's address, credentials only go to the peer they were given for, and peer URLs are checked against internal addresses. Browsing peers' repos no longer lets anonymous visitors trigger fetches.
- New federation tokens always expire (90 days by default, up to `[api] max_token_lifetime_days`), name at most 256 repos, and listings aren't cached by proxies.
- New limits stop hostile or broken peers, forges, clients and content from exhausting memory, disk or request capacity. Git's memory for a forge's objects is only limited if you set `pack_max_memory_mib`.
- Calls between the server and its modules ignore HTTP proxy variables and redirects, which could expose the internal secret. The tracker now refuses a non-loopback address without `allow_non_loopback`, and `http://` module URLs to another host are warned about.
- Git calls to peers and external mirrors no longer use the server account's git config or credentials.
- `deploy.sh` refuses a world-readable `deploy.conf`.
- Markdown in a README or comment can no longer style itself to imitate other parts of the site.
- Bans between sister instances are applied and ended more reliably.

### Upgrade notes

**Before upgrading**

- From 0.4.x, stop the old server first and don't start it on the bucket again. Someone removed from a team while groups are migrating can keep access. See [docs/operations.md](docs/operations.md#from-04x).
- Sync every external mirror that pulls, and fix what it reports: an earlier version could show a branch or tag as synced without having stored it.
- Stop 0.7.0 and its modules, then back up with its `gitquarry backup --with-derived --dest bucket:NAME` to a destination used for nothing else (with modules, not a `path:` directory or `redb` bucket). Point the backup settings elsewhere before 0.8.0 starts.
- To go back using a replica made without `--with-derived`, run `gitquarry backfill-repo-index --apply` before 0.7.0 starts on it. See [docs/self-update-concept.md](docs/self-update-concept.md#rollback-blocked-by-the-reader-floor).
- On MinIO, check for packages and groups whose names end in `.json` (see Breaking).
- Set `instance_name` in `gitquarry-federation.toml`, rename the `resilience` keys, and run `gitquarry config check`.
- Delete by hand, once, the files earlier versions left in the on-disk cache's `cache.dir`.
- If you relied on the server account's git config, credential helpers or `.netrc` to reach a peer or forge, move a private CA to the system trust store, an SSH key to `~/.ssh/config`, and proxy or CA settings for mirrors to `HTTPS_PROXY`, `NO_PROXY` or `SSL_CERT_FILE`. `http.proxy` no longer applies to peers.
- Module URLs must be final addresses (no redirects) and reachable without a proxy.
- If `gitquarry-tracker` listens off loopback, set `allow_non_loopback = true` (and use a private network or TLS).
- `chmod 0600 deploy.conf`.

**Upgrading**

- Upgrade server and modules together, all stopped first, and start them with the same `--mirrors-dir`. With several instances, start first the one that synced the mirrors.
- Until the first mirror sync ends, don't push through another instance or run commands that write to a repository.
- The first sync of each mirror with `deletions` on **deletes nothing**. A branch or tag missing here is taken as new: a pulling mirror brings it back and a push-only one leaves it on the forge for good. Delete it again if you meant to (on the forge for push-only mirrors).
- Commits never stored by an earlier version may be restorable from the mirrors tab for the mirror's retention (30 days by default). If the repository is changed on another instance before you restore them, that branch or tag is dropped here: with `deletions` on it is pulled again from the forge, with `deletions` off it shows as diverged and can be pushed from a clone. Commits that neither the forge nor a clone has are lost.

**After upgrading**

- Run `gitquarry fsck`: it lists repositories without a configuration (no longer served; restore with `gitquarry restore --repo UID`, which also restores that backup's refs), stale former names and possibly mistaken permissions from the old team migration. `--apply` fixes some of them.
- `gitquarry fsck --apply` can also remove stored private GPG keys (treat them as exposed, since old backups keep them) and leftover avatars and files.
- If a log or backup report mentions a record that `is invalid: invalid type`, check it for secrets and rotate them.
- If the server ran with `HTTP_PROXY`, `HTTPS_PROXY` or `ALL_PROXY` set without a loopback `NO_PROXY`, rotate the internal token (`gitquarry rotate internal-token`).
- Review auto-linked peers on `/_peers`; earlier auto-links stay. Automatic linking pauses until enough manually linked peers are upgraded. Delete and link again peers whose URL contains credentials, and remove the extra link of any instance linked twice.
- Peers that were deleted, relinked or changed address need their credentials pasted again.
- Reviews made before this version still count by username.
- On a replica, take one more backup with this version to protect repos purged from the original.
- Optional, once you will never go back to 0.7.0: `gitquarry migrate --contract` counts, and `gitquarry migrate --contract --apply --previous-release-retired` reseals old data in the new format. Stop the server and modules and wait a minute first; objects over 64 MiB need temp space for twice the largest. Run it again after restoring an older backup.
- Servers sharing one bucket need clocks that agree well within two minutes.
- The first mirror sync runs as soon as the server starts, and later syncs delete as configured.
- Replace tokens that merge with ones that have `repo:merge` or the federation "merge" permission. A read-only federation token that opened or commented on merge requests needs a read and write one, linked again where it is used. A token limited to tracker or paths needs `repo:read` to add a merge request card.
- If `gq` reached a loopback server through a proxy, revoke its token.
- Restoring a 0.7.0 snapshot into the upgraded bucket doesn't let 0.7.0 open it again.
- Automatic peer linking needs `own_web_base_url` and `own_git_base_url`, and at least `auto_link_min_sources` manually linked peers. Peers on an earlier version are neither discovered nor linked automatically.
- **Known limitations:** while backups end as partial, nothing is deleted at the destination and it keeps growing. An instance with more than 20,000 bans of its own stops syncing bans with its sisters, and a peer with more than 20,000 public repos shows none.
## [0.7.0] — 2026-12-19

Release notes: [`tag-changelog/v0.7.0.md`](tag-changelog/v0.7.0.md).

This release adds a REST API with its `gq` command-line client, a package registry, webhooks, a richer issue tracker, unlisted repositories and stronger security. It also fixes a data loss bug when deleting releases.

**Before upgrading**, read Breaking and Upgrade notes: you have to stop 0.6.1 completely, and some tokens, settings and file permissions need attention.

### Breaking

- **No rolling update.** Stop every 0.6.1 server, hook, command and module first. Run the server and its modules from the same release.
- **Downgrading:** an older version can't read `unlisted` repos at all; change their visibility first. Revoke API tokens too: 0.6.1 accepts them for git. It also misreads new mirror records. It also drops the new tracker, board and mirror settings when it saves them.
- **Tokens:** API and git tokens are now separate. Existing tokens still clone and push but are refused by the API; create "API" tokens on `/_account/pat`. New tokens expire (see Changed).
- Accounts with two-factor authentication must use an access token for git over HTTP. Every web session is closed by the upgrade.
- Clients of the pre-release `/_api/v1` must update: repositories are now addressed by `uid`, and code, merge request and release routes moved, with no aliases.
- Merges close issues (`closes #N`) only on the default branch, unless the repo setting says any branch. `#N` now links issues only and `!N` merge requests.
- The tracker is stricter: due dates must be `YYYY-MM-DD`, closed milestones take no issues, and unknown list filters or sorts are refused.
- A tag with a release can't be deleted until the release is.
- Federation only talks to `https://` peers at public addresses. An `http://` seed stops federation from starting, and saved `http://` peers get nothing until you add them again. Peers in a lab or internal network need `allow_insecure_peers = true` (in `gitquarry.toml` under `[federation]` and in the federation config).
- External mirrors: a tag moved on one side stays diverged unless "move tags" is on; plain `http://` hosts must be listed in `mirror_extra_hosts`; push-only mirrors no longer download.
- A config file with literal secrets that group or others can write is refused: `chmod go-w`. A secret starting with `env:`, `file:` or `literal:` needs a `literal:` prefix.
- git and gpg no longer see the service environment (such as `SSH_AUTH_SOCK`, `GIT_SSH_COMMAND` or `GNUPGHOME`); proxies only apply to mirrors.
- `internal_bind` of the modules must be a loopback address, and an empty federation `internal_token` is refused.
- Docker: the image runs as uid 10001 (make configs and secrets readable, and `chown` old volumes; see [docs/docker.md](docs/docker.md)), and compose publishes the web port on `127.0.0.1` only.
- Stopping now waits up to 120 s for running clones and pushes: give the container a stop timeout over 130 s. Stop the old container cleanly, or queued writes are lost.
- Each server needs its own mirrors and disk cache directories.
- LFS uploads are limited to 2 GiB and 16 simultaneous downloads by default (`[lfs] max_object_bytes`, `max_concurrent_downloads`).
- The tracker limits text to 64 KiB, labels to 32, assignees to 16, board columns to 16, cards to 200 and bulk close or reopen to 100.
- The package registry defaults to 10 GiB per owner and 256 MiB per file, and package names go to whoever publishes first.
- With federation configured, deleting a user waits until federation is reachable.

### Added

- A full API at `/_api/v1`: repositories, code browsing and commits, merge requests, releases, search, users, groups and tokens, with scopes, path limits, rate limits, dry runs and an OpenAPI description.
- `gq`, a command-line client for that API (see `docs/cli.md`).
- A package registry for npm and raw files (optional `gitquarry-artifacts`, enabled with `[artifacts]`).
- Signed repository webhooks for pushes, issues and merge requests.
- `unlisted` repositories: anyone with the URL can read them, but they aren't listed. This is not a secret.
- Issues: workflow states, board limits, parents and dependencies, estimates, priority, kind, filtering, sorting and bulk edits.
- External mirrors: tag filters, deletion sync, restore of deleted or overwritten branches, and tools to resolve conflicts.
- Operations: `gitquarry config check`, settings overrides from the command line or environment, secrets from `env:` or `file:`, internal token rotation, `/_readyz`, and self-contained backup snapshots (optional).
- Official multi-arch Docker image and release binaries, a [Raspberry Pi guide](docs/deploy-raspberry-pi.md) and optional blue/green deploy scripts.

### Changed

- New access tokens expire after 90 days by default, and by default at most 365; set `[api] max_token_lifetime_days = 0` to allow no expiry. Existing tokens keep their expiry.
- The web UI has a new look, with "explore" and "my repos" in the top bar.
- A saved mirror token is never shown again, and changing a mirror's address requires typing it again. Keep your own copy.
- New repositories are always SHA-1.

### Fixed

- **Data loss:** deleting a release also deleted releases of nested tags (deleting `v1` removed `v1/rc1`), in every earlier version. To check, search `/_audit` for `release.delete` entries on tags that have `<tag>/...` siblings; only a backup snapshot recovers them.
- Backups and restores of LFS objects, packs, release files and packages now work, and restore checks each object first.
- Deleting the default branch by push is refused.
- Boards, milestones, bulk close and reopen, federation tokens for git, and the registry under heavy load now behave correctly.

### Security

- Stronger login throttling and token limits. Behind a proxy without `trust_forwarded_for`, 30 failed logins from anyone pause password logins for everyone for a minute.
- Webhooks, mirrors and federation are protected against reaching internal addresses, leaking credentials and path tricks.
- Config secrets no longer reach git processes, mirror errors or pushing clients; the image runs without root.
- Deleting a user revokes their federation tokens, and deleted credentials are removed from the bucket.
- Draft release files are limited to developers, and private repos answer as missing to refused requests.
- Dependencies with known advisories were updated.
- Fixed: proxy paths that reached internal routes, a deleted user's session opening a new account of the same name, an open redirect, cross-site preference changes, the bucket name shown by the API, spoofed federation announcements, terminal escape sequences in `gq` output, and size limits on compare, diff and blame.

### Upgrade notes

- Run `gitquarry config check` before starting.
- Upgrade the server with its tracker and registry together.
- Webhooks only reach public `https://` addresses unless `[webhooks]` allows more.
- Run `gitquarry fsck --archived-credentials` to find old copies of deleted credentials; `--apply` removes them.
- SHA-256 repositories stay as they are, and their mirrors need a SHA-256 target (see `docs/object-format.md`).
- **Known limitation:** `gitquarry-hook.log` in each mirror directory is not rotated; watch its size. Push errors are explained there.
- **Known limitations:** federation still sends the bucket name or path to linked peers. During a blue/green deploy, issue, board, milestone and package pages are unavailable for a while, and release verification needs the owner's key in `deploy/release-signers`.
## [0.6.1] — 2026-11-06

Release notes: [`tag-changelog/v0.6.1.md`](tag-changelog/v0.6.1.md).

This release adds publish mirrors, which publish a filtered copy of a private repository, and single-repository restore. It also stops merge request approvals from covering code the reviewer never saw.

### Added

- Publish mirrors, in the repository settings: publish a private repository to a public remote on an allowed host, choosing branches, tags and files.
- A `.gitquarry/publish.toml` file in the repository can exclude more files, never include more.
- Snapshot mode publishes one commit per run with the filtered files and no private history; it does not publish tags.
- History mode publishes the whole filtered history, including selected tags; rewritten commits and tags lose their signatures.
- Publishing is blocked if excluded files, unmapped identities, a missing licence identifier (SPDX) or suspected secrets are found.
- The secret scan reports text files over 8 MiB as unscanned.
- You can preview a publish, publish on demand, or let enabled mirrors run periodically.
- Changing what a history mirror outputs needs confirmation when saving.
- `gitquarry publish-gc` removes data from replaced history publications after 30 days by default.
- `gitquarry publish-inverse-backfill` rebuilds the commit index for publications that lack it.
- `gitquarry publish-inbound-dry-run` checks whether a public pull request could be brought back into the private repository, without changing anything.
- That check uses an optional read-only token and refuses, for example, merge commits, symlinks, submodules, excluded files and CI configuration.
- `gitquarry restore --repo UID` restores a single repository from the backup.
- Reviews made on older code are marked as outdated.

### Changed

- Backups include publish mirror data; forks and copies do not.

### Fixed

- A merge request discussion with an unreadable entry now shows an error instead of hiding comments.
- A storage failure while forking now reports a server error instead of a bad namespace.

### Security

- Approvals now apply only to the code the reviewer saw; new pushes withdraw them.
- Publish mirror tokens are never copied to forks or copies.

### Upgrade notes

- Approvals given before this version no longer count, so reviewers must approve again; requests for changes still block.
- `publish-gc` and `publish-inverse-backfill` only list what they would do unless you add `--apply`.
- `gitquarry restore --repo` needs a backup replica and deletes nothing.
- After restoring a repository, run `gitquarry backfill-repo-index --apply`.

## [0.6.0] — 2026-10-15

Release notes: [`tag-changelog/v0.6.0.md`](tag-changelog/v0.6.0.md).

This release adds passkeys, brings back federation as an optional module and fixes many security and reliability problems.

**Before upgrading**, read Breaking and Upgrade notes.

### Breaking

- Azure Blob Storage and Google Cloud Storage are no longer supported; `driver = "azure"` or `"gcs"` no longer loads.
- Pending storage writes are now kept in a different default directory, and a relative `resilience.local_dir` is read from the folder holding `gitquarry.toml`.
- Local backup destinations (`path:`) in the old format must be converted before the next backup.
- Older versions can't serve release files uploaded by this one, so don't roll back after adding any.
- Linking federation sister instances now needs both on this version, each with `own_web_base_url` and `own_git_base_url` set.

### Added

- Passkeys: sign in with a security key, your device, a password manager or a phone, or use one instead of the two-factor code.
- "Sign out everywhere" on `/_account/security` ends all your web sessions.
- Federation is back as an optional module (`gitquarry-federation`): discover other instances, browse and fork their repositories, open merge requests across them and use fine-grained tokens.
- External mirrors can sync only the branches matching your patterns; tags always sync.
- `gitquarry repack --max-pack-size` limits pack size (1 GiB by default).
- `gitquarry serve --mirrors-large-repo-threshold` (also an instance setting) keeps large local mirrors from being removed for age.

### Changed

- The first-run setup wizard is at `/_setup`.
- Activity on any branch now counts as repository activity.
- Large clones and pushes use much less memory, and a slow push no longer blocks others; pushes are limited to 16 GiB.
- Unfinished storage writes are completed automatically while the server runs.
- The server refuses to start if it can't read its stored settings, instead of using defaults.
- The federation process logs like the main server (`RUST_LOG`).

### Fixed

- Permissions granted from the admin user page appear in the repository settings and can be revoked there.
- Clones and fetches from repositories with many branches work over HTTP.
- Files whose path looks like a git address can be browsed.
- Malformed git or LFS requests get a clear error instead of a server error.
- Push webhooks and events fire for every push.
- Pushing a tag first into an empty repository no longer breaks its default branch.
- Restarting no longer empties locally cached copies of federated repositories.
- LFS locks and storage quotas are now accurate.
- Release files over 2 MiB upload.
- Deleting or restoring a busy repository no longer leaves it half hidden.
- External mirrors resync recreated branches, stop retrying merge requests the forge keeps rejecting and no longer skip imports.
- Conflicting merges, bulk close and reopen, appearance settings, access token forms and forking from another instance now work.
- Label colours, phantom "#0" merge requests and several translation gaps are fixed.
- Release actions check the tag, login returns you to repository settings, and the setup wizard loads and can be run again.
- Sister instances connect through the main server port, keep your own bans local and report errors correctly.

### Security

- The setup wizard only opens through a one-time link in the server log; before, anyone reaching the server first could take it over.
- The setup wizard no longer shows stored passwords and keys.
- Removing an SSH key or passkey signs the account out everywhere.
- Cookies are always marked `Secure` when the public URL is `https://`.
- Admin forms on a new instance are now protected against cross-site requests and work.
- Anonymous rate limiting can no longer be bypassed with a forged `X-Forwarded-For` header.
- Maintainers can no longer demote or remove owners.
- Crafted redirect links and file names can no longer send you elsewhere or inject content into pages.
- GPG uploads containing more than one key are refused.
- Imported merge requests and comments show authors as `host/login`, so a local user with the same name gets no rights over them.
- `/_peers` now needs the setup token on an instance with no login method.
- Federation was hardened against secret replacement, forged bans and announcements, unauthorised cross-instance merge requests, oversized requests and `git://` addresses.
- Updated a TLS library with known advisories (RUSTSEC-2026-0346 to 0349).
- A known RSA timing advisory (RUSTSEC-2023-0071) is accepted, because RSA is only used to verify signatures.

### Upgrade notes

- If you use Azure or GCS, move the bucket to S3, R2 or local storage with v0.5.1 first; there is no migration tool.
- The new default write directory is `~/.local/share/gitquarry/<bucket>` on Linux; to keep pending writes, point `local_dir` at the old `local` folder.
- Run `s3db-local-migrate <dir>` on an old `path:` backup destination.
- Existing permissions are indexed automatically at the first start.
- To enable passkeys, set the public URL in `/_settings/network`.
- On first run, open the `/_setup?token=…` link from the server log; the token changes at every start.
- With `trust_forwarded_for = true`, your proxy must append or set `X-Forwarded-For`.
- In Docker, mount `gitquarry.toml` when running the container; it is no longer included in the build.

## [0.5.1] — 2026-09-08

Release notes: [`tag-changelog/v0.5.1.md`](tag-changelog/v0.5.1.md).

This release improves code highlighting and side-by-side diffs, and makes error messages clearer; nothing needs doing to upgrade.

### Added

- Line numbers on both sides of the side-by-side diff.
- `default_bucket` in `gitquarry.toml` selects the bucket the server uses when others are configured for backups or mirrors.

### Changed

- Code highlighting now happens in your browser and supports many more languages.
- Long lines in side-by-side diffs wrap, and both sides stay the same width.
- A rejected action shows the reason on the page you return to.
- A merge request for a branch that doesn't exist on the server offers the branches that do.
- Commit signature badges now show only verified by a user's key, built by this instance, or unverified.
- Very large commit diffs are shown in part, with a link to the full patch.
- After an upgrade, browsers load the new scripts instead of cached ones.

### Fixed

- Creating a repository now takes you to its page.

## [0.5.0] — 2026-08-23

Release notes: [`tag-changelog/v0.5.0.md`](tag-changelog/v0.5.0.md).

This release adds backups, replaces teams with groups and nested subgroups, and adds a repository dashboard.

### Breaking

- Building from source needs Rust 1.98 or newer.

### Added

- Groups have direct members with roles and can contain subgroups; a permission on a group also applies to its subgroups and repositories.
- Each group has a page listing its repositories, subgroups and members.
- A dashboard lists your personal, group and shared repositories.
- Repositories can have a display name in addition to their URL name.
- Backups can copy the bucket to another bucket or save snapshots of the configuration, with a retention policy.
- Schedule backups in `/_settings`, or run `gitquarry backup` and `gitquarry restore`.
- `gitquarry migrate` updates stored data by hand; the server also does it automatically at startup.

### Changed

- All server messages go to standard error, and `RUST_LOG` controls the level (default `info`).

### Fixed

- Closed and merged merge requests can no longer be edited.
- A merge request form with an outdated repository reference is rejected.
- Star and watch counters update on the right repository.
- Repository names that would produce broken links are rejected.
- The repositories link has its own place in the navigation.

### Upgrade notes

- Existing teams are converted to group members automatically at the first start.

## [0.4.5] — 2026-08-22

Release notes: [`tag-changelog/v0.4.5.md`](tag-changelog/v0.4.5.md).

This release records pushes in the audit log, refreshes the repository list and adds confirmations to sensitive actions; nothing needs doing to upgrade.

### Added

- Every git push over SSH or HTTP is recorded in the audit log.
- The repository list has statistics, browsing by topic, SSH clone hints and a choice of cards or a compact table.
- There is a new repository button next to search, and a groups link in the top bar.
- An instance can show a link to its source code in the footer.
- Repository cards show the time of the last push.

### Changed

- Settings, account, admin and destructive actions ask for confirmation and no longer reload the whole page.
- Recent activity on the home page describes pushes, releases and merge requests.
- Repository and instance settings have a sidebar with one page per section.

### Fixed

- A merge into the default branch now updates the last push time.
- The creator of a group becomes its owner, and new groups appear immediately.
- An error when adding an SSH key no longer breaks the page.
- Small layout problems on the home page are fixed.
- The startup error for unreachable storage now says that retries were already made.

## [0.4.4] — 2026-08-22

Release notes: [`tag-changelog/v0.4.4.md`](tag-changelog/v0.4.4.md).

This release splits repository settings into separate pages, adds a default language per account and fixes form errors in the web UI; nothing needs doing to upgrade.

### Added

- You can set your default language (English or Spanish) in `/_account/appearance`.

### Changed

- Repository settings now have one page per section.

### Fixed

- A failed action now undoes the change shown on screen and displays the error.
- A change the server had accepted is no longer undone on screen because of a later page error.
- Quick consecutive actions on the same part of a page no longer interfere with each other.
- A failed copy to the clipboard now shows a message.
- Error pages appear in your language.

## [0.4.3] — 2026-08-21

Release notes: [`tag-changelog/v0.4.3.md`](tag-changelog/v0.4.3.md).

This release makes the server noticeably lighter and faster and adds security headers; nothing needs doing to upgrade.

### Added

- Storage retries, limits and caching can be tuned under `[buckets.<name>.resilience]` in `gitquarry.toml`.

### Changed

- Web pages are compressed, and static scripts are cached by the browser.
- Repository pages and mirror updates do less work, and unchanged mirrors are skipped.
- Recently used mirrors are refreshed in the background at startup.
- The list of visible repositories is cached for 10 seconds.
- SSH connections are more responsive.

### Security

- Responses now send `Strict-Transport-Security` (including subdomains) and a `Permissions-Policy` that blocks location, camera, microphone, payment and USB.
- Git uploads over HTTP are limited to 16 GiB.

## [0.4.2] — 2026-08-21

Release notes: [`tag-changelog/v0.4.2.md`](tag-changelog/v0.4.2.md).

This release fixes empty diffs on merged merge requests and suggests tags when creating a release; nothing needs doing to upgrade.

### Added

- The new release form suggests tags that don't have a release yet.

### Fixed

- A merged merge request whose source branch still existed showed no diff, file statistics or commits.

## [0.4.1] — 2026-08-21

Release notes: [`tag-changelog/v0.4.1.md`](tag-changelog/v0.4.1.md).

This release updates the storage inspection tool, `s3db-inspect`; nothing needs doing to upgrade.

### Added

- `s3db-inspect rebind <key> --from <old-key> [--apply]` repairs an object that reads as corrupt because it was copied or renamed in the bucket.

### Fixed

- `s3db-inspect get` now says when an object is a release file or pack, instead of reporting a decryption failure.

## [0.4.0] — 2026-08-21

Release notes: [`tag-changelog/v0.4.0.md`](tag-changelog/v0.4.0.md).

This release renames pull requests to merge requests and closes several security holes, including unprotected admin pages on a new instance.

**Before upgrading**, read Breaking and Upgrade notes.

### Breaking

- Pull requests are now merge requests, and URLs under `/_pulls` moved to `/_merges`.
- Audit log actions are now named `merge_request.*` instead of `pull_request.*`.
- The storage format of merge requests, the bucket encryption setup and the repository name index changed.
- Old and new versions can't open each other's buckets.

### Added

- `trust_forwarded_for` in `gitquarry.toml` (off by default) applies the anonymous rate limit to the client address your reverse proxy forwards.

### Changed

- Repeated wrong passwords now slow logins down (up to 10 seconds) instead of locking the account.
- Enabling or disabling two-factor authentication ends existing sessions.
- New passwords are stored with stronger hashing.

### Security

- Admin pages and repository settings were open while an instance had no login method; they now need a token printed at startup.
- Release asset uploads are refused before the file is read if you are not logged in.
- OIDC login now requires a verified email and asks for two-factor authentication.
- Mirror tokens are no longer visible in the server's process list.
- The two-factor login form is protected against cross-site requests, and codes can't be reused.
- Expired, revoked and bad GPG signatures are no longer accepted.
- Login timing no longer reveals whether a username exists.
- `/_metrics` no longer shows the version, mirror connections don't follow redirects, and download file names are cleaned.

### Upgrade notes

- If `.conf/encryption.json` in your bucket is in the old format, run `s3db-inspect … migrate-bootstrap --apply` once.
- That migration rewrites only that object, and restoring the old file reverts it.
- Run `gitquarry backfill-repo-index --bucket <name> --apply` once, or existing repositories won't be found by name; without `--apply` it only previews.
- On an empty bucket, the first start needs the token printed in the server log, entered at `/_bootstrap`.

## [0.3.0] — 2026-08-21

Release notes: [`tag-changelog/v0.3.0.md`](tag-changelog/v0.3.0.md).

This release adds external mirrors to GitHub, GitLab and Codeberg, and stops forks from copying data they should not have.

### Added

- External mirrors per repository that push, pull or both, with the status of each branch and tag in the repository settings.
- Only fast-forwards are synced; diverged branches are reported and never forced, and deletions are not copied to the other side.
- Changes pulled from a mirror must pass the same rules as a push: protected branches and tags, required signatures, LFS limit and owner quota.
- Optional two-way pull request sync, including state and comments; pull requests opened from a fork on the other side are skipped.
- Administrators can allow self-hosted mirror targets in the instance settings; the built-in forges are always allowed.
- Mirror changes and manual syncs are recorded in the audit log.

### Changed

- Mirrors sync every 15 minutes, and a clone or fetch can trigger a sync at most once a minute; a push does not trigger one.
- Configuring a mirror now needs owner permission instead of maintainer.
- Forks and template copies no longer include pull requests, LFS locks or mirrors.
- Deleting a repository stops its mirroring.

### Security

- Forking a repository no longer copies its mirror token, which gave the new owner access to the original owner's external account.

## [0.2.0] — 2026-08-20

Release notes: [`tag-changelog/v0.2.0.md`](tag-changelog/v0.2.0.md).

This release signs the merge commits the server creates, adds fast-forward merges and conflict guidance, and reorganises account settings.

### Added

- Merge commits created by the server are signed by the instance and shown as verified, in a different colour from a user's own signature.
- Such a signature means the instance built the commit, not that it wrote the code; the committer is shown as `GitQuarry`.
- Fast-forward merge keeps the author's own commits and signatures; it is disabled once the branches diverge.
- A pull request that can't be merged lists the conflicting files and the commands to resolve them.
- A footer shows the running version and links to its release notes (`/_changelog`) and the licence (`/_license`).
- You can change your primary email when OIDC login is not configured.

### Changed

- Account settings are split into profile, security and keys pages.
- SSH and GPG keys moved to `/_account/keys`.
- Account, instance and repository settings pages share one layout.

## [0.1.1] — 2026-08-19

Release notes: [`tag-changelog/v0.1.1.md`](tag-changelog/v0.1.1.md).

This release fixes the container image, which could not be built in v0.1.0.

### Changed

- The leftover `[federation]` block and federation example config are gone, as there was no module for them to configure.

### Fixed

- Building the container image with `docker build` no longer fails.

## [0.1.0] — 2026-08-19

First public release.

### Git hosting

- Git repositories served straight from S3-compatible object storage, with
  no separate git server.
- Embedded SSH server with public-key authentication against named accounts.
- Git smart-HTTP. `ssh://` and smart-HTTP are the only transports.
- Git LFS: batch API plus large-object storage and transfer.

### Web UI

- cgit-inspired browsing: summary, refs, tree, blob, log, commit diff, blame
  and stats, plus a compare view between two refs.
- Commit signature verification badge.
- Create tags from the refs tab.
- Markdown with highlighted fenced code and GitHub-style alert blockquotes
  in READMEs and release notes.
- Light/dark theme with a session toggle and a per-account default.
- GitHub-style sidebar on the repo summary (about, community, releases) and
  a per-language size bar.
- Local identicon avatars, an inline icon set and collapsible mobile
  navigation.
- Full English/Spanish UI.

### Auth & permissions

- OIDC login alongside local admin and user accounts.
- Self-service account page for SSH keys and password.
- Five-tier permission ladder (guest, reporter, developer, maintainer,
  owner) and a per-repo permission grid.
- Two-factor authentication (TOTP) with enrollment, login enforcement and an
  admin recovery path.
- CSRF tokens on authenticated forms, standard security headers and
  per-username login rate limiting.

### Repos & groups

- Create empty repos from the web UI; public, private or limited
  visibility.
- Groups as shared namespaces with inherited permissions, and repo transfer
  between namespaces.
- Default branch selector, protected branches and tags, archive, move and
  delete.
- Stars, watches, forks, topics, an activity feed and public profile pages.
- Merge requests with merge, squash and rebase; a merged one still renders
  after its source branch is deleted.
- Releases with notes and binary assets.
- Instance-wide search across file names and commit messages.

### Storage & operations

- Everything in the bucket is encrypted at rest (Argon2id-derived
  XChaCha20Poly1305) under a mandatory per-bucket passphrase.
- Storage backends: S3, Cloudflare R2, local filesystem, Azure Blob Storage
  and Google Cloud Storage.
- First-run setup wizard.
- Server settings editable from the web UI and stored in the bucket, with
  conflict detection.
- `gitquarry fsck` and `gitquarry repack`.
- Audit log of admin and repo actions.
- Idle- and size-based eviction of local repo mirrors, and graceful
  shutdown.

[0.6.1]: tag-changelog/v0.6.1.md
[0.6.0]: tag-changelog/v0.6.0.md
[0.5.1]: tag-changelog/v0.5.1.md
[0.5.0]: tag-changelog/v0.5.0.md
[0.4.5]: tag-changelog/v0.4.5.md
[0.4.4]: tag-changelog/v0.4.4.md
[0.4.3]: tag-changelog/v0.4.3.md
[0.4.2]: tag-changelog/v0.4.2.md
[0.4.1]: tag-changelog/v0.4.1.md
[0.4.0]: tag-changelog/v0.4.0.md
[0.3.0]: tag-changelog/v0.3.0.md
[0.2.0]: tag-changelog/v0.2.0.md
[0.1.1]: tag-changelog/v0.1.1.md
[0.1.0]: tag-changelog/v0.1.0.md
