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

Technical notes: [`tag-changelog/v0.8.0.md`](tag-changelog/v0.8.0.md).

### Breaking

- Not a rolling update: stop every 0.7.0 process, modules and hooks included, before starting this version. Packs, LFS objects, release files and package files are stored in a format that 0.7.0 can't read, so from the first push, upload or release (or from the first start, with `[artifacts]` on) 0.7.0 refuses to open the bucket. The only way back is a replica, or a copy of the bucket, made by 0.7.0 that 0.7.0 can still open. See the upgrade notes. A snapshot made by this version can't be restored by 0.7.0 either.
- What earlier versions stored stays readable and is never rewritten on its own. `gitquarry migrate --contract --apply --previous-release-retired` seals it again in the new format, which also stops whoever can write to the bucket from splicing two versions of one object. It is optional, and a run without `--apply` counts what it would rewrite. Stop the server and its modules, and wait a minute, before running it. An object over 64 MiB goes through the temp dir, which needs room for twice the largest one. Run it again after restoring a backup of an earlier version: it seals what that brought back.
- On a store that can't delete on condition (MinIO and Cloudflare R2 among them), what is deleted leaves an object of 20 bytes, `s3db deleted object`, at its key until something is created there again. This version takes it for no object, but 0.7.0 and tools that copy the bucket as it is don't: remove those objects before going back to 0.7.0 or opening such a copy as a `local` bucket. A delete no longer loses a change made meanwhile. See [docs/configuration.md](docs/configuration.md#endpoints-without-conditional-deletes).
- On MinIO, names that put `.json/` inside the path of what is stored are refused. A package whose name ends in `.json`, such as `tsconfig.json`, `@scope/pkg.json` or a raw package `data.json`, takes no new version: publishing answers 500 (`internal`). Nor can a subgroup be created under a group whose name ends in `.json`, and a ban from a sister instance with such a name isn't taken. What is already stored can still be read, overwritten and deleted, but not restored once deleted. Publish under another name. AWS S3 and RustFS are not affected.
- The keys `base_backoff`, `circuit_breaker.open_duration` and `cache.ttl` under `resilience` are now `base_backoff_ms`, `circuit_breaker.open_duration_ms` and `cache.ttl_ms`. The former names work with a warning at startup; a file that has both names is refused.
- An on-disk read cache (`resilience.cache.backing`) lives in a directory of its own for each process and is deleted with it. Delete by hand, once, the files that earlier versions left in `cache.dir`.
- With `allow_push_create = true`, an ssh push to a repo that doesn't exist creates it private, no longer public. The new `push_create_visibility` (`private`, `limited`, `unlisted` or `public`; `private` by default) chooses it: set `push_create_visibility = "public"`, or `GITQUARRY__PUSH_CREATE_VISIBILITY=public`, to go back. Instances that don't set `allow_push_create` still refuse such a push. Repos that exist keep their visibility: review those that pushes created as public.
- Merging through the API needs the new `repo:merge` scope (or `repo:admin`); `repo:write` no longer merges. Existing `repo:write` tokens keep everything else but get a 403 on merge: create a new token with `repo:merge` where merging is wanted. An older server can't read a token that has the new scope, so revoke those before downgrading.
- The loopback contract between core and the tracker changed: every issue
  write now carries the acting user (`IssueChangeRequest` is `{actor,
  change}`), so core and `gitquarry-tracker` must be upgraded together.
- The loopback wire version between core and its modules is now 2: core, `gitquarry-federation`, `gitquarry-tracker` and `gitquarry-artifacts` must be upgraded together. A module of 0.7.0 next to a newer core, or the other way round, is refused with a 409 on every call, shows in `/_readyz` as `module:<name>`, and is logged as an error by whichever side of this version starts (`runs another wire protocol version`); neither process exits.
- `[mirrors] asset_trusted_cidrs` is refused at startup, because it opened its
  ranges to every forge. Declare them for the forge host that needs them:
  `[mirrors.forges."ghes.example.com"] asset_trusted_cidrs = ["10.0.0.0/8"]`.
- A read-only federation token (created without "read+write") can no longer
  open a merge request or comment through `/_api/pulls*`: it gets a 403.
  Create a read+write token for that, and link it again on the instances
  that use it as a peer credential.
- A federation token needs the new "merge" permission to merge through `/_api/pulls/merge`; "read+write" no longer does. Existing read+write tokens keep everything else but get a 403 on merge: where merging is wanted, create a new token with "merge" on `/_account/tokens` and revoke the old one. Nothing changes between instances, which never merge on each other. An earlier version ignores the permission and lets every read+write token merge again, so revoke the ones that must not before downgrading.
- `gitquarry-federation` refuses to start on a `gitquarry-federation.toml` it
  used to accept: `listen` or `core_internal_url` off loopback (set
  `allow_non_loopback = true` to keep it), a `core_internal_url` without the
  `/_internal` path (the shipped example had that mistake, and `/_api/repos`
  then listed nothing), an `own_web_base_url` or `own_git_base_url` that is not
  `https://` (`ssh://` for git) or names an internal address without
  `allow_insecure_peers`, `auto_link_min_sources = 0`, and any key it doesn't
  know.
- `gitquarry-federation.toml` needs a new key, `instance_name`: what this
  instance calls itself in gossip and in a sister handshake, instead of its
  bucket's name or path. Set it to the name other instances linked this one
  under (until now the bucket's), or have them delete it and link it again
  under the new one; confirmed sisters are not affected.
- A backup to a replica that 0.7.0 made, scheduled ones included, fails with nothing written there once the live bucket holds what 0.7.0 can't read: it would shut 0.7.0 out of the replica too, which may be the only way back. The error, in the log and at `/_settings/backup`, names the ways out: another destination, or `gitquarry backup --raise-replica-floor` once, by hand, to give the way back up. **There are no new backups there until you choose one.** A new destination, and a replica that this version started, need nothing.
- `gitquarry restore --repo UID --apply` refuses, with nothing written, when the live repo's branches, tags or default branch aren't the backup's, and lists them. The new `--overwrite-refs` restores all the same, which undoes what was pushed, moved or deleted since the backup. A repository that is gone or whose `refs.json` is damaged is restored as before.
- `gitquarry restore SNAPSHOT --apply` refuses in the same way when the snapshot holds git data (`backup_snapshot_blobs`, or `gitquarry backup --snapshot-blobs`) and any live repo's branches, tags or default branch aren't the snapshot's: it lists those repos and writes nothing. `--overwrite-refs` restores all the same. Repositories that are gone or whose `refs.json` is damaged don't stop it, and a snapshot without git data restores as before. A push that lands while the restore runs is no longer overwritten: that repository keeps its live refs and is listed as a failure.

### Added

- SSH keys of the post-quantum hybrid type `ssh-mldsa44-ed25519` (`ssh-keygen -t mldsa44-ed25519`, OpenSSH 10.6 or later) are accepted wherever a user's key is: the web, the API, the commands and the ssh server. An earlier version on the same bucket can't read them, so keep a classical key registered too.
- The ssh server has a second host key, of that type, for the clients that ask for it; the Ed25519 one stays as it was and no client sees a change. It is made at the first start, in `.conf/ssh_host_key_mldsa44_ed25519.json`, and `[ssh] hybrid_host_key = false` (default `true`) leaves it out. See `docs/post-quantum.md`.
- Blue/green deploys cover instances with federation: `deploy/docker-compose.bluegreen.yml` has a federation service per colour, and `RUNTIME_MODULES` accepts `federation`.
- Git and Git LFS over HTTP take a personal access token or a federation token as the password too, next to the username of its owner (`alice` and the token), as git's prompt and most forges ask for it. Until now it only worked as the username, which still does. The username `x-access-token`, which mirrors and tools made for GitHub send, goes with anybody's token, so a publish mirror can push to another GitQuarry instance; it got a 401. With anyone else's username it is refused like an unknown token, and it counts as a refused token, never as a failed login.
- A merge request can be opened on a repository of another instance from the web: "new merge request" on its merge request tab (`/_remote/<peer>/<repo>?view=new_merge`), for whoever has linked a credential for that peer, with the token's account there as its author. Both branches must already be on the peer, in that repository or in a fork of it there. It is audited as `merge_request.create`, and counts with the visits to that tab and the comments sent for the limit of 120 a minute per account. It needs core and `gitquarry-federation` of this version.
- `GET /_api/pulls`, the merge requests of a repository as other instances read them, takes `before=N` for those numbered below N, so the ones past the newest 500 can be read. When some are left out, the `X-Gitquarry-Next-Before` header says the `before` that lists the next of them. The merge request tab of a remote repository links to the next page; from a peer of an earlier version, which sends no such header, it still says how many are missing.
- The API lists a merge request's reviews page by page too (`GET /_api/v1/repos/{uid}/merges/{number}/reviews`), and its view says how many there are in `reviews_total`.
- The API lists a merge request's comments page by page (`GET /_api/v1/repos/{uid}/merges/{number}/comments`) and answers its diff from the merge base, for a fork too (`GET .../merges/{number}/diff`). `gq mr diff` shows it, and `gq mcp` has `get_merge_request_diff`.
- The form that moves a repository can also remove every permission given to users on it, as `repos move --drop-grants` does; it is audited as `repo.batch.move`.
- The web UI can be turned off: `[web] enabled = false` (default `true`).
  Pages, web login, settings and their assets answer 404, while git over ssh
  and HTTP, LFS, the API, `gq mcp`, raw and release downloads, packages,
  webhooks, the routes other instances call, the licence at `/_license` and
  `/_healthz`, `/_readyz` and `/_metrics` keep working. With no config, a bucket nobody initialised or no
  user, the server refuses to start and names the commands to run instead of
  serving the setup wizard. What only a browser can do is in
  [docs/operations.md](docs/operations.md#running-without-the-web-ui).
- `gitquarry init`, `gitquarry admin create NAME` and `gitquarry token
  create|list|revoke` initialise a bucket, create an administrator and manage
  an account's access tokens on the server, with the web UI on or off. A
  password is asked for on the terminal or read from stdin or
  `--password-file`, never taken as an argument; a new token is printed once.
  `admin create --pubkey KEY` or `--pubkey-file FILE` gives the administrator an
  ssh key, so the first push needs neither a page nor a second account.
- `gitquarry federation peer|sister|token` links and manages peer instances
  and issues federation tokens on the server, as `/_peers` and
  `/_account/tokens` do.
- `gitquarry settings` shows and changes the instance's settings as `/_settings`
  does: footer, network, mirrors cache, external mirror hosts, OIDC and
  backups. The OIDC client secret is read from a terminal, stdin or a file and
  never shown.
- `gitquarry user` manages an account that exists: password, ssh and GPG keys,
  2FA with its recovery codes, sessions, email addresses, admin and moderator
  roles, quota and permissions. Passkeys, which only a browser can make, are
  listed and removed.
- `gitquarry repo` creates a repo, empty or from a template, moves it, grants
  permissions on it and changes every setting of its settings tab.
- `gitquarry webhook` adds, edits and removes a repo's webhooks, rotates their
  secret, lists deliveries and sends one again.
- `gitquarry mirror list|show|add|edit|sync|delete` manages a repo's external
  mirrors beside the deletion queue commands it already had, and `mirror
  forced|restore-forced` lists and puts back what a forced sync overwrote.
- `gitquarry publish-mirror` manages a repo's publish mirrors: settings, a
  preview of what would be published, publishing now and deletion.
- `smoke.sh --no-web-ui` and `SMOKE_WEB_UI=no` in `deploy.conf` deploy an
  instance whose web UI is off.
- The deletion preview of a mirror also names the releases and release assets the next run would delete or queue, and says when the first run, the cap or too many releases missing at once would hold them back.
- The release status on the mirrors tab tells a conflict, a tag that is not synced and an immutable release apart from other skipped releases (`data-state` `conflict`, `tag_not_synced` and `immutable`, where all were `skipped`), and gives the reason in the page's language.
- A release's page names the mirrors it is synced with, to those who may manage them.
- A repo that is moved or renamed keeps answering under its former name: its
  pages and its git and LFS reads over HTTP redirect to the new address, an SSH
  fetch is served from it, and a push is refused with the new name until the
  remote is updated. Only who can see the repo under its new name is
  redirected; anyone else gets the answer of a name that never existed. The
  redirect ends for good when a new repo or a group takes the name, or when the
  repo is purged. Moves made before this version left no redirect.
- `/_raw/` links (files, patches, diffs, snapshots, atom feeds, release assets)
  and `GET /_api/v1/repos?full_name=` redirect from a repo's former name too,
  to the same readers; an API token needs the repo in its scope. An entry of
  `POST /_api/v1/batch` now carries the read's `location` header.
- With `allow_push_create = true`, an SSH push under a former name by an owner
  of its namespace creates a new repo there, with `push_create_visibility` or the
  visibility of the one that moved, whichever is stricter, and ends the redirect. Any other push under it is still refused.
- `gitquarry fsck` lists the redirects from a former name that should be gone
  (the repo was purged, or something else took the name) and `--apply` removes
  them, except on a backup's replica.
- `gitquarry fsck` lists the repos that open under no name, because another repo
  took the new one during a move that couldn't be undone, and `--apply` puts
  them back under the former name, with the owner that name has. Only an admin's
  bulk move got them back.
- `gitquarry fsck` lists the leases that a server killed during a mirror sync
  left on repos purged since, and `--apply` removes them, except on a backup's
  replica.
- `gitquarry repos grant USER PERMISSION` and `gitquarry repos revoke USER`
  give or take away one user's permission on every repo selected, with the
  same plan, `--plan-digest` and audit entries as the other bulk actions.
  `gitquarry repos move NAMESPACE --drop-grants` removes the permissions users
  were given on each repo it moves (without the flag they are kept, as
  before); the plan lists whose, in a new `drops_grants_of` column. It moves
  nothing while any user's record can't be read, since that user may hold one.
- Releases carry `gitquarry-X.Y.Z-vendor.tar.gz`, every dependency source the
  build needs, so a tag can be rebuilt with crates.io
  unreachable (`scripts/release-build.sh --vendor`, or
  `docker build --build-context vendor=DIR`). The release workflow builds from
  it, pins its base images by digest and checks that a second build of the
  binaries gives the same sha256.
- `gq mcp`: an MCP server over stdio that lets an AI client read and search code, merge requests and issues on a server (14 tools that read; the issue ones need `tracker:read`). It takes `GQ_HOST` and `GQ_TOKEN` from the environment only and refuses tokens with any scope but `repo:read`, `repo:write`, `tracker:read`, `tracker:write`, `packages:read` and `packages:write`. With `--allow-write` it adds `create_commit` (never to the default branch or a protected one), `create_merge_request`, `comment_merge_request`, `create_issue` and `comment_issue`, each with `dry_run` and an `Idempotency-Key` that keeps a retry from writing twice; nothing merges, reviews, closes or deletes. A line on stdin that isn't JSON is answered with a JSON-RPC parse error (-32700, `id` null). See `docs/cli.md`.
- `tracker:read` and `tracker:write` tokens now reach the issue tracker area of
  `/_api/v1` (`GET /_api/v1/repos/{uid}/tracker` reports the permission); the
  issue routes follow. A missing or unreachable tracker answers
  `tracker_unavailable` (503).
- The tracker records an issue's history as events (title, labels,
  assignees, milestone, state, parent and dependencies, who closed it and
  why). A merge request that closes an issue adds a `ClosedByMergeRequest`
  event instead of a comment.
- An issue's history shows the merge requests that mention it: opening one, or editing its title or description, with `#N` adds a `referenced_by_merge_request` event to issue N, once per merge request. Merge requests imported from another forge add none, and the API leaves the event out for a token that can't read the repository's merge requests. It needs core and `gitquarry-tracker` of this version.
- Packages and versions can be deleted: `npm unpublish`, and for both formats
  `DELETE /_api/v1/packages/{namespace}/{format}/{package}` and
  `.../versions/{version}` (`packages:write`, with `?dry_run=true`). The
  user must be at least a maintainer of the namespace. The namespace's quota
  gets the bytes back, **files no version uses any more are deleted from the
  bucket**, and each delete is in the audit log. Upgrade core and
  `gitquarry-artifacts` together. Several `gitquarry-artifacts` of the same
  release may share a bucket.
- The issue list takes a query (`is:open label:x assignee:me`) with quick
  filters, and the issue forms have a Write/Preview markdown composer.
- `gq issue`, `gq milestone` and `gq board` drive the issue tracker from the
  command line over `/_api/v1`: list (with `--q`), view (`--timeline`),
  create, edit, close, reopen, comment and batch (up to 100 operations from a
  file or stdin); milestones; and the board's cards. Edits take `--if-match`
  (a stale version is exit 5, `edit_conflict`), every write takes `--dry-run`
  and `--idempotency-key`, and `--json` prints the server's answer.
- The audit log records every blue/green deploy (`server.deploy`: previous
  release, digest, result, who approved it) and rollback (`server.rollback`).
  `deploy.sh` takes `--approved-by NAME` and writes them with the new
  `gitquarry record-deploy`.
- Example setup for the runner that starts a deploy, in `deploy/runner/`:
  systemd unit, restricted ssh key, sshd and `deploy.conf` examples. Users,
  secrets and rotation: [docs/deploy-runner.md](docs/deploy-runner.md).
- Release sync for external mirrors, with `sync_releases` on: title, notes,
  draft and prerelease flags and assets, both ways, in the periodic sweep and
  on "sync now" (never before serving a request). GitHub (and GitHub
  Enterprise Server) and Gitea/Forgejo sync releases and assets; GitLab
  syncs release metadata only (no drafts, prereleases or files); "Other"
  none. Guide: [docs/mirror-releases.md](docs/mirror-releases.md).
- Release conflicts follow the mirror's `on_diverge` levels (`releases`);
  the overwritten version is kept in the release's link (the last 3) and
  audited as `mirror.release.force`. The mirrors tab shows each release's
  state and each asset's state.
- Release and asset deletions follow the mirror's `deletions` mode, within
  the per-run cap, with a circuit breaker that holds every release deletion
  when most linked releases vanish from one listing. Under `confirm` they
  wait in the deletion queue, approved or discarded in the mirrors tab or
  with `gitquarry mirror approve|cancel --release TAG [--asset NAME]`.
- A release trash: what a mirror deletes here is kept, bytes included, and
  restored or purged from the mirrors tab or with `gitquarry mirror
  releases-trash list|restore|purge` (`mirror restore --release TAG`).
  **A mirror's sync deletes for good what that mirror put in the trash more
  than 30 days ago**, freeing its quota. The mirror's new setting
  `release_trash_retention_days` changes the days (up to 365), and 0 turns the
  purge off. What a user or a removed mirror left there is never purged
  automatically.
- `[mirrors.forges."HOST"] asset_trusted_cidrs`: private ranges an asset
  download redirect from that forge may reach, for one whose asset storage is
  on a private network.
- `gitquarry mirror restore ... --expect SHA` restores the record at that sha, as `mirror deletions` lists it, instead of the newest one of the ref.
- A branch or tag that a mirror deleted, or whose commits it kept because the forge rewrote them, can be restored under another name when its own is taken again: the name field next to the button in the mirrors tab, or `gitquarry mirror restore ... --as REF`. The ref that has the name now isn't touched, and one that already has the new name is never overwritten.
- `gitquarry restore SNAPSHOT --apply --keep-refs`: restores the whole snapshot except the git data (branches, tags, default branch and packs) of the live repos whose refs differ from it, and lists them. It excludes `--overwrite-refs` and doesn't go with `--repo`.
- On a server started on a backup's replica, both mirror pages of a repo's settings say that its mirrors don't sync on their own.
- On such a server `/_settings/backup` says that the scheduled backup doesn't run there.
- `gitquarry fsck --unfinished-repos [--apply]` lists what a fork left in the
  bucket when the server was killed half-way. It is deleted only by a run with
  `--apply` at least 24 hours after another one that found it exactly the same.
  What holds issues, a board, milestones or release trash is listed and never
  deleted.
- `gitquarry fsck --inherited-data` lists the forks and repos made from a template that still hold drafts, release trash, issues, board or milestones of the repo they were copied from, and how sure each finding is. It deletes nothing.
- `gitquarry fsck` lists the users and groups whose name, email addresses or SSH keys are no longer reserved for them, which a bug up to 0.7 could cause: another account could take them, and nobody could log in by a lost key or email. `--apply` reserves them again, unless somebody else has them too, a user's record can't be read (for emails and keys) or the bucket is a backup's replica; it exits 1 if it left any.
- `gitquarry fsck` lists the permissions that the migration from teams to group members may have given by mistake: on repositories with no `config.json`, and on those that had been moved out of the team's group. It changes none of them.
- `gitquarry repos list --usage` and `gitquarry repos reconcile-usage`.
- `gitquarry recreate-repo-config UID [--name NAMESPACE/NAME] [--apply]`: gives a repository whose `config.json` is missing a new one, private and with no owner, without touching its refs. For a repository with no backup to restore it from, or whose refs must not go back to the backup's. It lists the accounts that still reach the repository through a grant of their own.
- `/_peers` sets a linked peer's own public rate limit (requests per window
  for callers at the address of its web or git URL); an empty field returns
  it to the instance's limit. It applies to the next request.
- `[mirrors] pack_max_memory_mib`: the most memory each git process that reads or writes the packs exchanged with an external forge, or the pack a history publish mirror keeps in the bucket, may take. A run that goes over it is stopped, and the mirror's refs show an error that names the key. There is no limit by default. Linux only. `gitquarry config check` prints it.
- `[maintenance] repack_at_packs`: after a push, or a pull of an external mirror, that leaves a repository with that many packs, the server consolidates them as `gitquarry repack` does, which also deletes the packs of pushes that failed after their upload and corrects the repository's size. Off by default. Clones and pushes of that repository wait meanwhile.

### Changed

- The ssh server no longer offers the key exchanges `diffie-hellman-group15` to `group18` by default, as its library dropped them for what they cost it. The post-quantum hybrid, curve25519, `group-exchange-sha256` and `group14-sha256` stay; only a client that has none of those is refused.
- The in-memory read cache of a bucket holds 256 MiB at most unless `resilience.cache.max_bytes` says otherwise.
- `gitquarry fsck` and every other command fail, instead of going on, when the bucket doesn't confirm a delete.
- The board is laid out as lanes with cards: each card shows its labels, number, kind, estimate, assignees and state warnings, and the filters sit in one toolbar, with the assignee picked from those on the board. The actions of a column or of a card are in its "⋯" menu, "create card" sits at the foot of each column and "add column" at the end of the row; deleting a column now asks to confirm.
- The board can be searched by text and narrowed to your own or to unassigned cards. The label and assignee filters now keep the merge request cards that match, instead of hiding them all.
- A key that `gitquarry.toml` doesn't have, such as a misspelt `push_create_visiblity`, is warned about by name in the log at startup and in `gitquarry config check`, wherever the file is found and for `--set` and `GITQUARRY__*` too. It was ignored without a word and its default stayed in force. The server still starts; `[api]`, `[lfs]`, `[web]`, `[webhooks]` and `[mirrors]` go on refusing theirs.
- `gitquarry-tracker` and `gitquarry-artifacts` likewise warn by name, at startup, about a key their `gitquarry-tracker.toml` or `gitquarry-artifacts.toml` doesn't have, and start. It was ignored without a word.
- `POST /_api/pulls` and `POST /_api/pulls/comment` refuse a description or comment over 64 KiB, or holding a NUL character, with a 422 naming the field: the limit `/_api/v1` already had. Peers and token clients that send longer text are now rejected.
- The external mirrors tab tells what a sync held back on purpose (diverged refs, deletions a breaker stopped, release conflicts, the forge's rate limit) apart from a failed sync, and words it in the page's language. `gitquarry mirror list` adds a `NOTICE` column and `mirror show` a `last-notice` line with its kind; `-` means the last error is a real failure, or there is none.
- The mirror provider "Codeberg" is now shown as "Gitea/Forgejo (Codeberg)", since it works with any Gitea or Forgejo host. Existing mirrors are unchanged.
- A backup marks its replica with `.conf/replica.json`, and a server started on
  a marked bucket never purges deleted repos on its own; purging one by hand
  still works. See `docs/operations.md` for a replica that takes over for good.
- The container image builds with Rust 1.98, like the release binaries, instead
  of 1.99.
- `/_peers` and `/_account/tokens` are full pages of the site, with its menus
  and theme, instead of unstyled fragments; a peer's access level is sent with
  a button.
- The owner's storage quota counts live release assets as well as the
  trash and git/LFS data.
- Moving a repo is checked against the destination owner's quota, and moving
  it out needs the right to manage the source namespace.
- Webhook payloads leave out `head_sha` and `merge_commit_sha` when they
  aren't known.
- `gitquarry config check`, and with it the deploy, fails when `gitquarry.toml`
  enables a module whose own config would stop it from starting, such as a
  `gitquarry-federation.toml` without `instance_name` or a
  `gitquarry-tracker.toml` without `passphrase`. Each file is held to every
  rule its binary applies at startup. It is a warning when the module isn't
  enabled, and when the file or one of its secrets can't be read from where the
  check runs.
- A mirror sweep writes all the branches and tags it pulls with one pack and
  one manifest update instead of one of each per ref, so pulling many new tags
  uploads far less. If that write fails, none of them is pulled in that run.
- The issue list only asks the tracker for the rows it shows, so a visit to
  a repo with many issues no longer transfers all of them.
- The list of public repositories that other instances ask for reads up to 16 of them from the bucket at once. One after another, an instance with many on a slow bucket ran out of time and answered an error.
- `/_api/repos` with a federation token reads the token's owner once and their groups a few times at most, and two objects for each repository the token names, instead of five or more: about 520 reads for a token with 256 repositories of one group, where it took 1280. Every permission is still checked on each request.
- An archived repository is read-only for its releases and merge requests too, not only for pushes, API commits and LFS uploads: creating, editing or deleting a release or its files, restoring one from the release trash, and opening, editing, commenting on, reviewing, closing, reopening or merging a merge request are refused with a 403 by the web and the API, and the pages no longer offer those forms. External mirrors stop syncing the repository's releases and merge requests, in both directions, and say so in the mirrors tab; they carry on once it is unarchived. Reading, unarchiving, deleting the repository and purging its release trash work as before.
- An archived repository also keeps its tags, branches and default branch: the web refuses to create or delete a tag, delete a branch or choose another default branch with a 403 that says the repository is archived, and no longer shows those forms, and `gitquarry repo set REPO default-branch` is refused as well. The default branch could be changed, and the forms for the rest were offered though saving them failed. Unarchive the repository first; its other settings, unarchiving and deleting it work as before.

### Fixed

- A forced sync of an external mirror that overwrites a branch or tag here, or a deletion that it brings here, and that is reported as failed because the bucket didn't take the write, no longer lands minutes later without the record that keeps the old commits restorable: `gitquarry repack` could then delete them. If the bucket can't tell whether it will land, the record stays.
- A branch or tag that an external mirror deletes on the forge, when the forge's answer is lost, no longer goes without the record that keeps its commits restorable: `gitquarry repack` could then delete them. The forge is asked again; if the ref is gone the deletion counts as made, and if the forge can't tell, the record stays.
- A member removed from a group while a data migration was turning its old teams into permissions (`gitquarry migrate --apply`, or a server starting) no longer keeps access to that team's repositories.
- A server or `gitquarry migrate --apply` no longer stops with an error when a running server raises the bucket's reader floor at the moment a data migration is recorded as done.
- `gitquarry fsck --git` checks a repository again when a push or a repack changed it during the check. It reported healthy ones as broken.
- Uploading an avatar while another change to the same account lands no longer replaces the image in use, nor leaves one stored that no account shows. The upload was refused, but its image was already in the place of the other.
- Submitting the setup page filled in from an existing `gitquarry.toml` keeps the `resilience` settings of its bucket, the on-disk cache included. The server ran with the defaults until its next restart.
- The setup page that opens filled in from an existing `gitquarry.toml` says that it never writes to that file. What is changed on it holds only until the server restarts, and after the submit the page and the log name the keys to change in the file. It invited to edit them and answered "Configuration saved", so they were lost at the next restart.
- A server that stops cleanly deletes its on-disk read cache (`resilience.cache.backing`). It stayed on disk, up to `max_bytes`, until another start on the same directory.
- `gitquarry migrate --apply` exits 1 when a migration is left incomplete, and with `--contract` the audit trail says so too, where it counted that migration as applied. The step has to run with the server and its modules stopped, which its output now says. The dry run names each rewrite once.
- A backup no longer counts the bucket's own record of a finished `migrate --contract` (`.conf/reencrypted/`) as unclassified.
- After restoring a snapshot into the same bucket, or one repository into itself, new issues, merge requests, milestones and LFS locks no longer fail with a "number collision": the restore keeps the live counter when it is ahead of the backup's. A repository where an earlier version already rewound it recovers by itself: the first issue, merge request, milestone or LFS lock that meets a number already taken moves its counter past all of them. For LFS locks that includes the released ones, except those taken after the backup in a repository that was purged and restored from it.
- Restoring a snapshot into a bucket that still has a `migrate --contract` migration pending no longer marks it as done when the snapshot is of a bucket that had finished it. It stays pending, and `gitquarry migrate` goes on listing it.
- One repository whose configuration can't be read no longer keeps the server from starting on a bucket that a release before 0.7.0 left. The `reader-floor` migration failed on it; now it stays pending, the log names the repository, and the next start or `gitquarry migrate --apply` tries again.
- Nor does a repository configuration, a group or a user that can't be read, on a bucket that a release before 0.5.0 left. The `group-members` migration failed on it; now it stays pending and the log names the record. The members of a team limited to some repositories get their own permission on one only once what decides it can be read, and the team goes on giving them its access until then. A group whose members can't be brought to the new form, because reading it again or writing it fails, waits in the same way. So does one whose teams an older process still running changes meanwhile, so nobody added to a team at that moment loses access.
- `gitquarry migrate` without `--apply` counts among the items it would leave alone the permissions of a team limited to some repositories that `group-members` can't give yet because the user or a parent group can't be read. It listed them as ready to give.
- Locking an LFS file no longer answers that the new lock itself already holds it, and leaves the file unlocked, when the bucket still had a claim on the path from a lost lock with the same number, as an earlier restore could leave.
- `gitquarry migrate --contract --apply` that ends in an error leaves its entry in the audit trail too, with how many migrations it applied and which one stays pending. It left none, although those already applied stay so.
- `gitquarry restore` of a snapshot into a bucket in use, a single repository from a replica included, no longer lowers the mark in the bucket that keeps out the releases that can't read it. After restoring a snapshot taken before the upgrade, 0.7.0 opened the bucket and served errors for what had been pushed since. A replica keeps its mark too when an older copy of the bucket is backed up over it.
- Setting or removing an avatar while another change to the same account lands says so and asks to try again. It told the user it was done, and recorded it in the audit log, with nothing saved.
- Submitting the setup page again for the same endpoint keeps `allow_insecure_http`. It dropped it, so an `http://` endpoint allowed in the config was refused.
- `gitquarry-tracker`, `gitquarry-artifacts` and `gitquarry-federation` refuse to start on a bucket that needs a later release, as the server does, instead of reading and writing data they may not understand.
- A server built without the `tracker` feature no longer carries the server side of the issue tracker.
- A repository moved back to its old name while another server was still finishing the first move no longer loses that name, which left it unreachable by any.
- The sweep that purges deleted repositories no longer forgets one that another process deleted while the sweep was looking at it, which then stayed in the bucket for good.
- Planning the tag of a release (the API's dry run, and creating a release with `target`) asks the bucket whether the tag already has a release. For up to `resilience.cache.ttl_ms` after another server or a command deleted one, its tag was refused another.
- The dry run of creating or editing an issue through the API (also in a batch) refuses a label, assignee, milestone, priority or kind that the repository doesn't have, a closed milestone and too many labels or assignees, with the message the write gives. It previewed them as accepted.
- A release whose metadata the bucket held truncated to nothing was read as an empty release, and the next edit stored it like that. Any object left empty is now an error that names it.
- A release, or any other change, that the bucket stored but whose answer was lost was reported as a conflict with somebody else, and the files uploaded for it could be dropped.
- On a local bucket, unlocking an LFS file at the same moment as someone else could free the lock a third person had just taken on it.
- The server stops on SIGTERM and SIGINT while the setup wizard runs, and at any point of its startup. In a container it ignored them until it was up, so `docker stop` or `podman stop` waited the whole timeout and killed it (exit 137). A setup form being submitted gets `shutdown_grace_secs` to finish, and a second signal doesn't wait.
- `gitquarry-tracker`, `gitquarry-artifacts` and `gitquarry-federation` stop on SIGTERM and SIGINT while they wait at startup for a bucket that doesn't answer. They only logged the signal and kept waiting.
- The server and its modules keep working, and stop on SIGTERM and SIGINT, once nothing reads their log any more (the program their stderr was piped to has ended). Each line they logged then ended the work that wrote it: the modules ignored every signal until killed.
- A merge request can be opened for a branch right after pushing it. For up to `resilience.cache.ttl_ms` (30 seconds by default) the form and the API answered that it wasn't a branch of the repository and to retry.
- The retention of a scheduled backup (`backup_delete_grace_days`, "snapshots to keep") no longer deletes the only copy of something that a command or another server had made needed again up to 30 seconds before: a branch or tag whose restore period was just extended, a branch just pushed, a file just added to a release or package version. The server judged by its read cache.
- Deleting an external mirror asks for the confirmation, and a sync keeps the records of deleted and overwritten refs and the release trash, when the mirror's retention was extended a moment before from a command or another server, or while that sync was running.
- Purging a trashed release keeps the files that a restore made by a command or another server has just put back.
- Merge requests are written `!N` everywhere (issues stay `#N`): the title of a merge request, local or on a peer, its confirmations and error messages, the recent activity list, board cards (searching the board for one takes `!N` now) and the table of a mirror's linked merge requests, where a GitLab number is `!N` too.
- The commit a merge request merge or squash creates names it `!N`, not `#N`, which reads as an issue. Existing commits keep their message.
- The audit log writes a merge request as `repo!N` too. Entries already written keep `repo#N`, and the recent activity list reads both; anything of your own that searches the log for a merge request has to match both.
- A dry run of closing or reopening an issue through the API previews the close reason the write would leave: `manual` for a close, none for a reopen. It showed the stored one.
- The rest of what looks at a branch or tag right after a push no longer goes by the refs from before it, for up to `resilience.cache.ttl_ms`: choosing the default branch, protecting branches and tags, requiring signed commits and releasing a tag were refused, and the merge request page could show a conflict already solved, or none where there was one. A merge landed the source branch as it was before the push, also past an `If-Match` read before it, or merged a request just closed on another instance.
- Security: a request left half sent to the setup wizard, which needs no token, no longer keeps the server from starting once the setup is done. It waits 5 seconds at most for the requests still open.
- `gitquarry-tracker`, `gitquarry-artifacts` and `gitquarry-federation` fail a call that the bucket doesn't answer in two minutes, as the server does; at startup they end with an error. They waited for good. Uploads get longer by their size, and a download goes on while it keeps moving.
- The retention of a backup no longer loads a whole pack (up to 1 GiB) into memory to find out whether an object it had noted as deleted is back in the bucket.
- A sync of an external mirror that settles conflicts by itself ("on divergence") no longer overwrites again a branch or tag that a command or another server restored, protected or made the default up to 30 seconds before.
- A backup uses the settings stored when it starts. For up to 30 seconds after a command or another server changed them it still ran a schedule just turned off, or deleted by a grace period just raised.
- A dry run of closing or reopening an issue through the API (also in a batch) previews the workflow `state` the write would leave, and refuses to close a closed issue or reopen an open one as the write does.
- Merging a merge request, and its dry run, goes by the required reviewers stored at that moment. For up to 2 seconds after a command or another server changed them it could still merge without one just required.
- Creating a tag, deleting a tag or a branch, and planning the tag of a new release (the API's dry run included) go by the refs and protections stored at that moment. For up to `resilience.cache.ttl` after a push, a tag just deleted couldn't be created again, one just pushed couldn't be deleted, and the page of its release said that the tag no longer existed; a tag or branch just protected could be deleted for up to 2 seconds.
- Security: a forced sync of an external mirror, and its preview, check the protected branches and tags, the default branch and whether the repository is archived as stored at that moment. After a command or another server changed them, a branch just protected could still be overwritten for up to 2 seconds, and one just made the default was overwritten without its confirmation for up to `resilience.cache.ttl`.
- What a backup deletes at its destination goes by what is stored at that moment: a retention raised while the run was copying is obeyed, and the redirects and deleted repositories of a replica are judged past the read cache.
- A server running on a bucket that has just become a backup's replica stops deleting from it (deleted repositories, expired records of its mirrors) and syncing its mirrors at once, not up to `resilience.cache.ttl` later.
- The dry run of an issue batch (`POST /_api/v1/repos/{uid}/issues/batch?dry_run=true`) checks each operation against what the ones before it would leave. It checked them all against the stored issues, so closing an issue twice, or editing it twice with the same `if_match`, previewed two successes and the batch then refused the second.
- A server that opened a repository while `gitquarry repack` was running on it no longer keeps the deleted packs in its local copy until the next push.
- Dragging a card between board columns updates both columns' counters and the over-limit mark, without reloading. A move the server refuses, or a drag cancelled halfway, puts the card back where it was.
- The "move to column" list of a card names the columns instead of numbering them.
- Error pages keep your own header when you are signed in, and a change refused because a repository is archived says so instead of "You don't have access to this".
- Somebody without a high enough permission on a repository is told that on its settings, not that they are no admin.
- The repository settings no longer mention `git://`, and say that permissions apply to HTTP, the web and the API as well as ssh.
- A refused save of the backup settings keeps what you typed.
- Dark label colours are readable on the dark theme.
- The front page says "1 repository", "1 user" and "1 namespace".
- Failed badges and code inside error messages are readable in the dark theme.
- Adding an issue comment through the API (`POST /_api/v1/repos/{uid}/issues/{number}/comments`, or a `comment` of the batch) answers its `id` and `etag`, also as the `ETag` header, and adding a merge request comment answers its `id`. They were `null`, so editing a comment just added took listing them. In a dry run they still are. Core and `gitquarry-tracker` must be of the same version, as they already must for this release.
- The preview of a snapshot publish mirror counts the one commit it would publish (none when unchanged or for a tag), not the whole history, and no longer reports commits that collapse.
- The publish mirror forms (repo settings) stack each label over its field instead of running them together on one line.
- The external mirror and webhook forms (repo settings) stack each label over its field too, and the external mirror's provider and direction lists are now labelled.
- The publish mirror preview of a snapshot mirror no longer shows a public head or a list of published paths for a tag, which a snapshot run never publishes.
- The preview of a snapshot publish mirror applies the checks its run applies: it scans and audits the head of each branch (not the whole history or its commit messages), requires a publisher instead of mapped identities, ignores tags, does not pass a mirror matching no branch, and blocks content one branch excludes and another publishes. A run reports that last case as blocked by the blob-set audit, and no longer fails on an empty file excluded in one place and published in another.
- The labels of the publish mirror forms are tied to their fields, so screen readers name them and clicking one focuses its field.
- With `allow_push_create = true`, an ssh push to the former name of a repo that was moved and then deleted creates one no more open than the deleted one, as for a repo that was only moved. It took `push_create_visibility` alone, so the push of an old clone of a private repo could publish it where that is `public`.
- The merge requests of a peer's repo that the peer doesn't list as public (unlisted, limited or private) open again under `/_remote/<peer>/<repo>` for a user with a credential for that peer on `/_account/tokens`, as long as the peer accepts it for the repo. They answered 404 to everyone. The rest of such a repo still does, and so do its merge requests without a credential or with one the peer rejects.
- A merge request whose reviews are over `[api] max_response_bytes`, alone or with its comments, can be viewed the same way: the view holds the oldest reviews that fit, and `gq mr view` and `gq mcp` fetch the rest.
- A merge request whose comments are over `[api] max_response_bytes` (1 MiB) can be viewed through the API, `gq mr view` and `gq mcp`, which answered `response_too_large`. The view holds the oldest comments that fit and says how many there are in `comments_total`; `gq` fetches the rest.
- A repository filled by an external mirror takes the forge's default branch as its own. It took the first branch by name, and kept it. Only a repository without a default branch yet is given one, and the first branch pulled is still the choice when the mirror's patterns leave the forge's out. One that already has the wrong branch is changed under `Settings`, `Default branch`.
- An external mirror with more refs than its record holds says so in `Settings`, `Mirrors`, in `gitquarry mirror list|show` (`refs_unrecorded`) and when synced by hand, and names them. Only the server's log did, and one of those refs deleted on one side can come back from the other.
- `/_peers` and the log of `gitquarry-federation` at startup point out an instance linked under two names, which versions up to 0.7 allowed.
- A ban covers every link to the same instance, one made by a sister's ban included: banning one of two names left the other working, with its access level, its credentials and its sister sync. Bans already in place cover the other links from the upgrade on. Unbanning any of the links lifts the ban from all of them and resets them all to `browse_only`; if only some of the bans could be lifted, it says so and the instance stays banned. `gitquarry federation peer list` shows the ban on every link it covers.
- Linking one federation instance under two names at the same moment, by hand or through gossip, no longer leaves it linked twice: one of the links is refused, or both, and then linking it again works. Nor does linking it just as it is banned under another name.
- `gitquarry fsck --archived-credentials` also finds the copies of deleted sister secrets in a bucket on the local `files` engine.
- `gitquarry fsck` lists the secrets shared with a sister instance that is unlinked, or no sister any more, and `--apply` deletes them: unlinking a peer left them in a bucket on the local `files` engine. One that doesn't decrypt, or whose peer doesn't, is listed and never deleted, and nothing is on a backup's replica.
- Sister instances keep working after a bucket is moved from the local `files` engine with `s3db-local-migrate`: each side's calls were refused until the peer was unlinked and the handshake repeated. The secret goes back to its place the first time it is read.
- A backup of a bucket on the local `files` engine carries the secrets shared with sister instances. Every run failed to copy them, ended as partial, and left them out of the replica and of the snapshots.
- The deletion preview of an external mirror says that the first run with `deletions` on deletes and queues nothing, instead of listing what it would delete.
- An issue or merge request page looks all the `#N`/`!N` mentions of its thread up in one go instead of comment by comment, and links at most 200 distinct ones per page.
- Checking a GPG key or signature no longer starts `gpg-agent` and `scdaemon` for its scratch keyring; they could stay running when the server or a command stopped before removing it.
- The milestones page looks up all the issues its descriptions mention in one call to the tracker, instead of one call per mention, and links at most 200 mentions; the ones past that stay plain text. Anyone who can read the repository can open it.
- An entry of the tracker's issue index that decrypts but can't be parsed is rebuilt in the background. It made every view that needed it read all the repository's issues, for good. One that can't be decrypted is left in place and logged as an error; the views that need it read the issues instead.
- `gitquarry restore --repo` of a purged repository also brings back the redirects from its former names, except from a name that another repository or a group has taken since, and lists them. A redirect of the backup that can't be read is named, and the command ends with an error once the rest of the repository is restored.
- A package version whose file fails to copy to the backup's replica is withheld from it until the file is copied, as a repo's `refs.json` is for its packs: the run ends as partial and names it. The replica used to keep the version without its file for good if it was deleted before the next backup.
- `gitquarry restore --repo` from the replica alone, with no snapshot of the repository, no longer brings back a redirect from a former name that something else had taken: each backup now takes such a redirect off the replica while the name is held. One whose name was taken and free again between two backups can't be told apart, so the command warns about the redirects it restores from there.
- A backup lists the package versions that its replica keeps without some of their files, and that were deleted at the source since: replicas written by earlier versions may hold some, and no backup can copy those files any more. They are in the command's output and in `/_settings/backup`, don't make the run partial, and nothing is removed.
- A backup also lists the package versions still published on the server that lack one of their files there, or that can't be read, and how many of the missing files the replica holds. Nothing said so until someone downloaded one. They are in the command's output and in `/_settings/backup`, and don't make the run partial; see `docs/operations.md` for how to put a file back.
- With "delete grace days" set, a backup's retention no longer deletes the replica's copy of something the server lost but still needs: a file of a published package version, a release's file, a user's avatar, or a repository's LFS objects, packs, `refs.json` or configuration. It was the last good copy. "Snapshots to keep" likewise keeps the newest snapshot that holds the only copy of one. When that can't be told, because a record can't be read or a listing fails, the copy is kept. Each run lists what it kept and why, in the command's output and in `/_settings/backup`. A run may now rebuild a repacked repository in the temporary directory before it deletes the old packs; see `docs/operations.md`.
- That retention also keeps the packs, and the newest snapshot with the only copy of them, that a branch or tag an external mirror deleted or overwrote is restored from, for as long as `gitquarry mirror restore` or `mirror restore-forced` can bring it back. If the server had lost such a pack, the backup's copy was deleted and the ref could no longer be restored. If a mirror's records can't be read, the packs of its repository are kept.
- A package version deleted and published again under the same name while a backup runs is withheld from that backup, which ends as partial and names it; the next run copies it. The old record was stored without its files.
- A dry-run merge through the API no longer waits for the clones and pages reading the repository, nor makes them wait.
- A server started on a backup's replica no longer runs the scheduled backup, whose settings, copied from the source, name the replica itself as destination. A backup asked for by hand still runs, and so does the schedule once the mark is deleted: see `docs/operations.md`.
- A repository whose old name isn't a valid path no longer takes, when a list first shows it, a cleaned-up name that a group or an account already has. Both would have answered at the same address.
- The sync of an external mirror before a clone, when it runs out of time, no longer leaves a branch or tag locked in the local mirror, where nothing could write it until the repository changed.
- An external mirror remembers the branches and tags it had just pulled when the sync before a clone ran out of time. One deleted on either side before the next sync came back from the other.
- Mirrors that share a forge token ask the forge one request at a time between
  them, not each on its own, so a sweep of several no longer trips GitHub's
  secondary rate limits.
- `gq mr view` says when the server left a damaged comment or review out.
- Redirects from a moved repository's former name (web, raw, git and the API) say `Cache-Control: no-store`, so a browser or client doesn't keep following one after the name is reused.
- The notices after saving a repository's labels, topics, default branch, protections, required reviewers, LFS limit or signed commits, and the error for a new name with no letter or digit, follow the reader's language.
- Creating a user with an SSH key on `/_users` records the key's fingerprint in the audit log.
- A tracker that answers 404 to a listing (milestones, comments, the board, ...) is reported as an error instead of read as empty.
- `/_groups`, `/_users` and the permissions of a repository's settings say how many accounts or groups are damaged and can't be parsed, and the log says which. They left them out in silence. `GET /_api/v1/groups` counts them in a new `unreadable` field, and `gitquarry repo permission list` exits 1. A user or group record that can't be decrypted or fetched is not counted: `/_groups`, `/_users`, `GET /_api/v1/groups` and the other pages that list users or groups answer an error.
- An account whose record or email claim can't be decrypted (another key, corruption) fails, with a 500 and an error in the log that names it, every page that shows its picture: a repository's issue and merge request lists, a merge request, summary, tree, log, activity and compare, and the front page of a peer's repository. It passed for an account with no picture, or for none. It also fails the suggestions of people in a comment, the answer to a change saved in the repository's settings (the change is stored) and `gitquarry repo permission list`, which left it out with a count. One that decrypts but can't be parsed is still left out. So does, on the summary, log, tree and compare pages, a signed commit's cached signature verdict, or the account it names, that can't be decrypted or fetched: it showed as unverified.
- A commit made through the API (`POST /_api/v1/repos/{uid}/commits`) whose client leaves before the answer is still finished, with its `code.commit` audit entry and its push event (webhooks). If the branch had already moved, both were lost.
- Any other change made through the API or the web UI, a merge among them, is also finished if its client leaves before the answer, with its audit entry and its events (webhooks), and so is one federation or artifacts asked core for and stopped waiting for. A merge cut after the target branch had moved was left open, with no audit entry.
- A push over HTTP whose client leaves once its pack has arrived is finished, as over SSH, with its push event (webhooks) and the repository's language and search index updated. It could land without them.
- A push over SSH whose client leaves once its pack has arrived keeps its push event (webhooks) and its language and search index update even if git still had more to answer than fits at once, as for a push of hundreds of refs. It could land without them.
- `GET /_api/v1/users` no longer answers 500 because one damaged user record can't be parsed: it lists the rest and counts it in a new `unreadable` field, on every page. A record that can't be decrypted still fails the list, now on every page and not only on its own.
- `gitquarry backfill-repo-index` exits 1 when a user's record can't be parsed, after indexing the rest, and stops before writing anything when one can't be decrypted. It said the indexes were complete.
- A damaged merge request comment or review no longer fails the API's merge request view or a peer's copy of the page: both show the rest and count what is missing in a new `unreadable` field.
- A merge request's page still loads, edit form included, while the tracker is down; it says that the tracker's data is unavailable.
- The "saved" notices of the account pages, `/_users` and a repository's general settings, and the number errors of the backup form, follow the reader's language.
- When a forge's rate limit stops an external mirror's merge request or release sync, the syncs after it leave the forge's API alone until the time it gave, and the mirrors page keeps saying so. Each one asked again with the limit still on, which can make it longer. "Sync now", a new token or a new URL asks at once. A merge request the limit kept from being opened on the forge no longer uses up one of its five attempts.
- An external mirror's merge request and release syncs wait as long as the forge asks when it gives `Retry-After` with a server error, or as a date; the wait was ignored. They also send a forge one request at a time, reads included, and say so when it answers 304 to a request that wasn't conditional, instead of "malformed JSON". A server error asking for more than a minute holds the mirror until then, for a day at most, as a rate limit does, and the mirrors page words it as one. A release asset download does too when the host the forge redirects it to answers with a rate limit (429) or with such a server error.
- Unlinking a peer on `/_peers`, or changing its access level or rate limit, says so when it isn't linked any more. It looked done.
- `gitquarry mirror force` and `gitquarry mirror restore-forced`, and the same from the web, take the repo's mirror lease like the syncs do, and wait up to 20 seconds for it. Run while a server was syncing that repo's mirrors, they could rewrite a ref under it.
- A merge request description, comment or review typed on the web, a comment on a peer's merge request included, is held to the API's rules: up to 64 KiB, with no NUL. Longer texts were stored. Their line breaks are stored and counted as one character (LF), not the two a browser sends. A description filled in from the source branch's last commit is cut at 64 KiB, and one already stored over the limit no longer blocks editing the rest of the merge request unless the description itself changes.
- Issue descriptions and comments typed on the web are stored with LF line breaks, not the CRLF a browser sends. Saving an issue or a merge request no longer drops a blank first line of its description.
- Milestone descriptions, release notes, GPG keys and release asset signatures typed on the web are stored with LF line breaks too. Saving a milestone or a release no longer drops a blank first line of its text, and the edit field of a merge request comment shows it.
- A group description typed on the web is held to the API's rules: up to 1024 bytes, with no control characters. Any text was stored.
- The external mirrors and backup settings pages say that a change applies without a restart. They asked for one that was never needed.
- A repository description typed on the web is held to the API's rules: up to 1024 bytes, with no control characters. Any text was stored.
- Adding a GPG key the account already has is refused; `/_account/keys` stored it twice. Removing an SSH key, a GPG key or an additional email the account doesn't have now says so, and no longer ends the account's web sessions. It was reported as saved.
- The success notices of the server settings pages follow the reader's language.
- A merge request can no longer be moved onto a closed milestone with a hand-made request, as for issues.
- Saving a merge request whose milestone cannot be read keeps the milestone instead of answering "does not exist"; a tracker failure while moving it to another shows as a server error.
- A damaged comment or review no longer fails the whole merge request page: the rest is shown and the page says how many cannot be read.
- A board card whose merge request cannot be read says so, and the server log has why, instead of "(broken reference)".
- A tracker that answers 404 to an issue listing shows as an error, not as a repo with no issues.
- A mirrored branch or tag that diverged or failed, and then went back to the commit both sides last agreed on, shows as in sync again. It kept its old status, which for a tag also held its release back.
- An asset that an immutable GitHub release refuses to take or to replace is asked once, not on every sweep, and shows as "immutable" instead of an error. "Sync now" asks again.
- A release already on both sides of a mirror is no longer updated, and its assets no longer copied, while its tag points at different commits on the two sides. It waits as "tag not synced".
- "Sync now" goes on to merge requests and releases after a branch or tag failed or diverged, as the periodic sweep does, and still reports the failure. Also when the branches and tags could not be synced at all. Once the forge's rate limit stops the merge requests, it no longer asks for the releases.
- A deletion of a release's asset that a user discarded stays discarded while the release itself is in conflict or waits for its tag. It was forgotten, and with `deletions = auto` the asset was then deleted.
- An edit made here reaches a release on a GitLab mirror again when the forge's release list had not changed since the last sync. It failed with "was not listed by this client" until something changed on GitLab.
- A release deleted on one side of a mirror no longer takes with it an asset the other side got since the last sync. With `deletions = auto` such an asset was gone from the forge for good. The release is now a conflict and stays, also when its deletion was already approved under `confirm`, and so does a GitLab release that has links.
- An external mirror waits at least a second, then two, then four, before it asks a forge again after a rate-limit answer. When the forge named a wait of zero, or a reset time this server's clock already counted as past, it sent all four attempts at once.
- With two servers on one bucket, as during a blue-green deploy, a scheduled
  backup that is due could be started by both, and both could sync or publish
  the same repo's mirrors at once. Each now takes a lease in the bucket first
  (`.conf/leases/`), so one runs the backup and one at a time syncs a repo;
  a lease whose server was killed expires after two minutes. A server that is
  being stopped starts neither. "Sync now" and "publish now" wait up to 20
  seconds for the other server and then ask to try again. Servers sharing a
  bucket need clocks that agree to well within two minutes. See
  `docs/operations.md`.
- The setup wizard keeps what was typed when it refuses a submit, except the passwords, the passphrase and the secret keys. It came back empty.
- Why a comment on a peer's merge request couldn't be sent (peer not linked, banned or not allowed, no linked credential, unreadable) follows the viewer's language. It was in English only.
- On `/_users`, an email or SSH key already in use is reported as just that. It asked the admin to check that it was theirs.
- A dry run of `POST /_api/v1/users` answers 409 for a primary email or an SSH key already in use, as the real request does. It previewed the account as if it could be created.
- A large repository of a peer can be fetched on a machine with many processors. Git used more memory there the more of them it found, up to past the limit of a fetch, and the peer was taken for one that floods the server.
- Forking a peer's repository no longer keeps its other visitors waiting while the fork is uploaded to the bucket.
- Creating or forking a repository no longer deletes it when the bucket fails in the last step, once it can already be found and pushed to. The error is still shown, and the repository is there.
- A repository that another process has just finished creating or forking no longer loses its name to a second one created with the same name within 30 seconds.
- Git and LFS over HTTP with a federation token answer 503 while the federation module is down or can't read the bucket. They answered 401, which made git forget the token, and counted it as a wrong password. Passwords and personal access tokens don't depend on it.
- Banning or unbanning a peer waits 10 seconds at most for sisters that don't answer, instead of 10 for each one, and so does stopping `gitquarry-federation` meanwhile.
- A federation token used in the last 10 minutes keeps working from an address that sent too many unknown ones, as several instances behind one proxy do. It got a 429 along with the rest. Only a hash of the token is kept, in memory, and each use still checks that it hasn't been revoked or expired.
- An approval by a guest of the repo, directly or through a group, no longer counts for its required reviewers or `CODEOWNERS`, and a guest can't be made a required reviewer. The refused merge and the required reviewers page name the ones already asked for: give them a higher role or remove them. A guest's request for changes still blocks the merge.
- The setup wizard refuses an admin username that is already a repo's or a group's and asks for another. A repo's name was accepted, so its page and the account's shared an address; with a group's, setup finished without creating any admin.
- Why a comment on a peer's merge request wasn't posted follows the viewer's language. It was in English only.
- Why a peer couldn't be checked on `/_peers` follows the viewer's language. The technical part was in English only.
- Moving a repository is in the audit trail (`repo.move`, and `repo.batch.move` for a bulk move) also when its old name couldn't be released or its new one couldn't be confirmed, and the entry says which. Such a move left no trace there.
- A move whose write reached the bucket without an answer is finished and audited. It was reported as failed, with the old name still taken and no trace in the audit trail. One that couldn't be undone after another repository took the new name is audited too, and the entry says so.
- Creating a user on `/_users` with an email or SSH key that is already in use says so. It said that the name was taken.
- Adding a note to a board whose notes already hold 240 KiB is refused with the reason. It failed as a server error a little past that.
- Linking a peer credential twice at once keeps the last one, or says that it wasn't stored. It said it was linked with the other secret in place.
- One damaged merge request, issue or milestone no longer hides itself nor takes its whole list down. The lists show the rest and say how many are missing: a warning on the web pages, `unreadable` (0 when nothing is missing) in `/_api/v1` lists of merge requests, issues and milestones and in `/_api/v1/search`, a note from `gq`, and the `X-Gitquarry-Unreadable` header in `GET /_api/pulls`. The server's log names each one. One that can't be decrypted, or a bucket that can't be read, still fails the list, and what writes from a list (mirror sync, milestone counters, deleting a workflow state) still stops at a damaged record.
- A comment or a change of an issue that can't be read no longer vanishes in silence. The issue page says how many are missing, and `GET /_api/v1/repos/{uid}/issues/{number}/comments` and `/timeline` answer `unreadable`, as the other lists do; the tracker's log names each one. One that can't be decrypted fails the list instead: the issue page and those routes answer an error, and a change that can't be decrypted leaves the page without its history, which it says.
- One damaged issue no longer takes down the issue pages of its repository nor the merge request pages, which list the issues that mention them. They show the rest and warn that related issues may be missing, and the index behind those lists is built around the damaged issue instead of being tried again and again. Editing an issue's parent or dependencies still stops at a damaged issue, and the form keeps the links to it.
- The board opens when the issue behind one of its cards is damaged: the card says that it can't be read and the page warns of it. It answered an error until the issue was repaired.
- A push raises the "updated" webhook of every open merge request on the branch even if another merge request of the repository is damaged. One damaged record silenced them all; now only its own is missing.
- Saving the edit form of a merge request that is on a closed milestone keeps it there. The form didn't offer that milestone, so any change took the merge request off it.
- A commit's "verified" badge is worked out again after a GPG key or an email changes even if the bucket fails once right then. It could go on vouching for a key its account had removed.
- A push that lands while the repository's settings are being saved counts against its owner's storage quota. Its size was left out for good.
- Deleting a repository fails, with nothing changed, when it can't be listed for the purge that follows its grace window. It used to be deleted anyway and its data stayed in the bucket for good.
- An email address claimed by an account that ended up without it, after a crash or two edits at once, can be set on another account or used to create one, and so can an ssh key when creating an account. It stayed refused as already taken for good.
- An address that one account sets as its email while another adds it as an additional one stays with one of them. Both could end up with it, and the commits of one were shown as the other's.
- A merge request edited at the very moment it was merged shows as merged. It stayed open, with its commit already on the target branch.
- A group can no longer be deleted while a subgroup of it is being created, which left the subgroup without its parent and its name free for whoever took the parent's next. A group and a repository created with the same path at the same time no longer both succeed: only one stays.
- Deleting a group while a subgroup of it is being created no longer deletes it for a moment and puts it back: a failure in between lost the group for good.
- An account can no longer be created under the name of a repository that has no namespace, which became the new account's. Of an account, or the setup wizard's administrator, and such a repository created at the same moment, the account stays.
- `gitquarry recreate-repo-config --name` refuses a name that a group takes while it runs, instead of leaving both with it.
- `gitquarry fsck` no longer lists LFS objects, releases, merge requests, issues, webhooks and mirror records as unexpected. Only objects gitquarry never writes are left in that list.
- `gitquarry backfill-repo-index --apply` names each index entry it couldn't write and exits 1. It said the indexes were rebuilt.
- An instance with no password user left offers the bootstrap URL again at startup when its count of them was left too high by a crash or a storage failure. Before, it kept asking for a login nobody had.
- Removing your star or watch from a deleted repository no longer changes that repository. If it is restored, its star or watcher count still includes the one removed.
- A merge refused because `CODEOWNERS` asks for someone with no access granted on the repo, or with no account, now names them (the first 20 people it asks for are checked) and says to grant them access or change the file. It only said their approval was missing.
- A connection closed before the SSH handshake started, such as a TCP health check, is no longer logged as the error `SSH session failed error=Disconnected`, only at debug.
- External mirror log lines identify the mirror by repo uid and mirror id (with its label) as structured fields, instead of by a label that can be empty.
- A mirror or publish mirror with no label is shown as the host and path of its remote, without credentials, instead of an empty name.
- Merging a merge request no longer undoes pushes that landed just before it:
  branches and tags created, moved or deleted meanwhile are kept, and if the
  target branch itself moved the merge is refused as a race.
- A push that races another change to the repo no longer brings back branches
  or tags deleted meanwhile, undoes a change of default branch, or deletes a
  branch that has just become the default.
- Merging with "delete the source branch" keeps the branch if someone pushed to
  it meanwhile, instead of deleting it with the commits that weren't merged. The
  API answers `source_branch_deleted: false`.
- A push that fails because the bucket does says so ("internal server error", a
  500 in the API) instead of blaming another push and asking to retry.
- `gitquarry repack` beside a running server no longer loses a push or a merge
  that was landing at that moment, nor leaves a pushed branch without part of
  its history, and an offline repack no longer lets the server restore at its
  next start a push it had queued and whose objects are gone. The push or merge
  notices the repack and uploads again. The server must run this version too:
  stop an older one before repacking.
- On an S3 bucket, adding a user or group that already exists no longer frees
  the existing one's name, email and SSH key for someone else to claim; nor do
  two simultaneous creates of the same name, or two simultaneous changes of a
  user to the same email. Claims lost to this earlier are not restored.
- Deleting a user, group, passkey, personal access token, federation token,
  webhook, external or publish mirror, or peer credential that the bucket
  refuses to delete is an error that says it is still there, instead of
  being reported done. A user or group kept this way also keeps its name.
  Lifting a peer's ban fails the same way.
- Deleting a merge request or issue comment that the bucket refuses to delete
  is an error too. A mirror's queued deletion that the bucket won't drop
  stops that run's deletions, so its approval can't be used again later.
- Deleting a group that doesn't exist no longer frees the name of a user
  called the same.
- A repository listing that filled in a missing slug no longer shows the update
  time from before the write.
- An assignee, reviewer or required reviewer who no longer holds a grant on
  the repo no longer makes saving the merge request, issue or repo setting
  fail: stored names are kept, and only newly added ones need a grant.
- A required reviewer who lost access to the repo no longer blocks its merges
  without explanation: the refused merge and the repo's required reviewers
  page name them. Their approval is still required until they are removed from
  the list.
- A repo's owners and maintainers can open its required reviewers page
  (`?view=settings_reviewers`), which they could already save but only
  instance admins could open.
- A publish refused for the quota or the version limit said to delete
  packages or versions, which nothing could do; it now says how.
- `/_search` says it shows only the first 100 commit matches when a single repository has more.
- `gitquarry-webui` builds again with `--no-default-features`.
- A push git refuses after the server accepted it (a branch that isn't a commit, `a/b` next to `a`, a name too long or malformed, a locked ref) is no longer stored. The client saw it fail, the bucket kept the ref, and one no clone could hold left the repository unreadable. One such ref now refuses the whole push, with the reason.
- A branch deleted from another host while a push was being stored no longer comes back.
- A server whose copy of a repository was behind can follow a branch replaced by one inside its name (`a` by `a/b`); it failed to open the repository.
- Creating a tag or a release whose tag can't exist next to another (`v1/rc1` with a `v1`), or is too long, is refused instead of leaving the repository unreadable.
- `POST /_api/pulls` with a branch that doesn't exist answers 422 with the
  reason instead of 200 with an empty merge request, and a comment or merge on
  a merge request that doesn't exist answers 404 instead of 502. Any other
  error from core is a 502, never a success.
- Core's loopback API for federation answers 500 when storage fails, instead of a
  400 with the storage error or a 404, so a bucket that can't be read no longer
  passes for a public repo that doesn't exist.
- Federation tells core's own "not found" from a bare 404 (a wrong
  `core_internal_url`, a core of another version): the PR API and the token form
  answer that they can't tell, not that the repo or merge request doesn't exist.
- `/_api/repos` with a token answers 502 when one of the token's repos can't be
  read, instead of a 200 that leaves it out.
- Commenting on a peer's merge request answers 503 when the peer or the
  credential can't be read, instead of saying there is none.
- `/_account/tokens` answers 503 when it can't be read, instead of showing no
  tokens, peers or credentials. A token just created still shows its secret.
- Unlinking a peer that the bucket failed to delete says it is still linked,
  instead of reporting it done.
- A federation token that can't be looked up because the bucket fails is no
  longer reported as invalid: federation answers core with a 503.
- A `seed_peers` entry that is down when federation starts is contacted again
  after 10 s, then at doubling intervals, up to 10 times in about two and a half
  hours, instead of never until the next restart.
- Stopping `gitquarry-federation` no longer waits for sisters that don't answer
  (up to 10 s each): the call under way is dropped and no other is made. A ban
  list already received is still applied.
- A repo forked from a peer counts against its owner's storage quota from the
  start, instead of as 0 bytes. One made before this keeps its count until the
  repo is repacked.
- Downloading a package file whose content is gone from the bucket answers a
  404 that says so and how to get it back, instead of a 500, and a `HEAD` for
  it answers 404 too, instead of 200.
- Two deletes of the same package running at once in different
  `gitquarry-artifacts` processes (a client that timed out and tried again) no
  longer remove what is published under that name once the first one ends. The
  one that ends last answers 404.
- Deleting a package with an invalid name, version or body no longer tells an
  existing namespace you can't read (400) from one that doesn't exist (404).
- Publishing a version that is deleted before the publish ends answers 409
  `package_deleting` instead of 201, and its files are no longer left stored and
  charged.
- Deleting packages or versions lists the registry's records half as often, and
  a long delete no longer makes every other one wait until it ends.
- `gitquarry restore <snapshot-id>` copies from the replica the package files
  that the restored packages need and the live bucket lacks, after verifying
  them, and lists the ones the backup doesn't hold. It used to bring back
  packages that could not be downloaded. A live file is never overwritten.
- `GITQUARRY_ACTOR` enters the audit trail cut to 128 characters and with
  control characters replaced by `?`; it was stored as it came.
- `gitquarry restore <snapshot-id>` puts back a package file that a running
  `gitquarry-artifacts` deletes during the restore. Stopping it first is still
  the way to restore packages.
- A backup taken during a push, a repack or a package publish no longer ends up
  with a `refs.json` or a package version whose pack or file it lacks. If a pack
  of a repo can't be copied, the replica keeps that repo's previous `refs.json`,
  a snapshot leaves it out, and the run ends as partial and names it.
- A package version deleted while a backup runs is no longer in that snapshot,
  from which a restore brought it back without its files.
- The same now holds for releases: a backup taken while an asset is uploaded or
  deleted no longer ends up with a release that lists an asset it lacks. A
  repack or a deletion that falls between two pages of the bucket listing, which
  the run could not see, is caught too.
- `gitquarry restore --repo` leaves a live LFS object that is intact as it is
  instead of overwriting it, and refuses one of the replica whose content does
  not match its oid.
- `gitquarry restore --repo` lists the LFS objects and release assets that the
  restored repo needs and that neither the live bucket nor the replica holds,
  dry run included. It used to say nothing. The check downloads the repo's packs
  once more, into the temporary directory.
- Restoring a snapshot taken while a repo was deleted no longer gets the repo
  purged at the next start once 30 days have passed. If the repo is live now it
  stays live; otherwise it comes back deleted with a new 30-day window. `gitquarry
  restore` lists those repos, dry run included.
- Starting gitquarry on a backup replica no longer wipes the repos that had been
  purged from the original instance: they stay there, deleted and recoverable.
  It takes one more backup with this version for an existing replica.
- A server started on a backup replica no longer syncs external mirrors with
  their real remotes, nor publishes to them, on its own, and no longer purges
  the release trash or the records of deleted and overwritten refs. "Sync now"
  still works. A replica that takes over for good syncs again once its mark is
  deleted: see `docs/operations.md`.
- A live object that got truncated or corrupted no longer replaces the good copy
  in the backup replica: a backup opens it before it overwrites anything, keeps
  the replica's copy if it doesn't decrypt, and ends as partial naming it. The
  same check applies to a repo's `refs.json`, `packs.json` and release metadata
  every time they are stored. Before, the run replaced the copy and ended as ok.
- A damaged pack, LFS object or release file is no longer stored as the first
  copy in the backup replica, where it passed for a good one and stayed even
  after the live object was repaired: every object has to decrypt before it is
  stored. The run ends as partial naming it, and the next one tries again. A
  repo's new `refs.json` waits for its packs, so a repo with a damaged pack and
  no earlier backup has none at the replica. Damaged copies that a replica
  already holds at the right size are not detected: see docs/operations.md.
- Backup retention (days to keep deleted objects, snapshots to keep, audit
  months) only runs after a backup with no failures. It used to delete packs
  that the replica's own `refs.json` still needed because their replacement had
  failed to copy, and the last complete snapshot. While backups end as partial,
  nothing is deleted at the destination and it keeps growing.
- With a class unticked, that retention no longer deletes at the replica the
  objects of that class, nor packs, LFS objects and package files when git or
  the configuration is what is unticked, since the replica's older copy of it
  still names them.
- A fork from a peer never ends as an empty public repo. A fetch that was cut
  or failed no longer counts as fetched, for a fork or for browsing the peer's
  repo; an empty repo can't be forked; and a fork that fails removes what it
  wrote and frees the name.
- A fork from a peer is no longer cut after 15 seconds: it is waited for up to
  15 minutes, and goes on in the background if the browser leaves first.
- Creating a repo, forking one or using a template either finishes or leaves
  nothing. When storing the new repo's settings failed, it was reported as
  created: a private repo was then public with no owner, and a fork kept the
  source's name and owner. A copy that failed half-way also kept the name.
- A fork, a repo from a template or a new repo goes on in the background if the
  browser or API client leaves before it is done, and reaches the audit log.
  Before, it was cut there, and what it had copied stayed in the bucket with
  no repo. A restart waits for it within the shutdown grace.
- Two creations of the same name at once no longer both succeed: one of them
  is told that the name is taken, instead of getting a repo its name doesn't
  lead to.
- A git that was killed (a server that went down, a fetch from a peer past its
  time limit) no longer leaves the repo's local mirror refusing every later
  browse, clone, push or refresh: its lock files are removed once nothing has
  written to them for 10 seconds.
- Views of the same peer repo, and searches in it, no longer wait for one
  another: only a refresh of its local mirror makes them wait.
- A search no longer reads a peer's repo whose last fetch was cut, and no
  longer misses matches in a repo whose local mirror is refreshed or removed
  from the cache while it is being searched.
- The first view or clone of a repo after a push no longer makes every other
  one wait until it ends, only until the local mirror is up to date.
- `GET /_api/v1/repos/{uid}/merges/{number}` no longer waits for the clones and
  views of the repo that are under way, nor makes them wait.
- A merge request from a fork shows its changes again after its branch is force
  pushed. Before, its page failed until the next push to the target repo.
- A purge of the release trash, automatic or by hand, that stops before
  deleting anything (the release kept changing, or a record couldn't be read)
  leaves the record restorable. Before, it stayed marked as being purged and
  every restore was refused.
- A mirror pull no longer overwrites a push to the same branch that landed
  from another host while the sweep ran: the ref shows an error and the next
  run compares it again. A push to another ref no longer makes the pull fail.
- A pull whose write to the bucket failed is retried by the next sweep; it
  could be recorded as in sync without ever having been stored.
- A mirror pull or a restore into a repo without a default branch no longer
  makes a tag the default "branch", which left clones on a detached `HEAD`. One
  already left that way moves to the next branch the mirror pulls.
- A mirror sweep saves the state of all its refs in one write instead of one
  per ref, and writes nothing when nothing changed. A mirror with so many refs
  that their state doesn't fit keeps what fits, and its settings and last error
  can still be saved.
- A mirror pull that would take a repo's list of refs past its 256 KiB limit
  no longer fails every ref on every sweep, uploading a pack each time: the
  refs that fit are pulled and only the new ones that don't show an error.
- Branches and tags an earlier version pulled without storing them, shown as
  in sync since, are pulled again and stored by the next sweep. With deletions
  on, they aren't taken for refs deleted here, by any mirror of the repo. One
  the forge has since rewritten shows as diverged instead, and its old commits
  are kept apart, as said below.
- "Sync now" and the sweep use each mirror's settings and state as stored when
  its turn comes, not as read before waiting for another sync.
- `gitquarry healthcheck` ignores the proxy settings Docker can put in a container's environment, which made a healthy server look down.
- A branch, tag or commit that doesn't exist answers 404 in every view and download, and a submodule opened as a file or folder says what it is, instead of a 500.
- The file list shows the last commit of files and folders whose name has quotes, tabs or non-ASCII letters; it was blank.
- A folder opened as a file (`view=blob`, `/_raw/plain`) answers 404 instead of showing git's raw listing with a 200.
- A folder named like an issue or merge request template no longer pre-fills the form with git's listing, and one named `CODEOWNERS` no longer asks for made-up reviewers. A merge stops with an error when `CODEOWNERS` can't be read, instead of going through without its reviewers.
- A `CODEOWNERS` that is a symlink or over 3 MiB stops the merge with the reason, instead of its reviewers being skipped or the whole file being read; push a regular file to the target branch to fix it.
- A `.gitmodules` over 1 MiB is not read: its submodules are listed without their address.
- An `ssh://` peer that never finishes connecting, or whose host goes away, is given up on after about a minute instead of ten.
- A peer that sends next to nothing no longer holds a fetch for ten minutes: it is dropped if no pack starts within 3 minutes or if the pack grows by less than 600 KiB in a minute. A peer whose fetch fails after 30 seconds or more is not fetched from again for as long as that fetch ran; its repos answer 503 meanwhile.
- A peer that floods a fetch with refs or messages can no longer use up the server's memory: git is stopped at 1 GiB per process, 64 MiB of listed refs or 256 MiB of messages, and the peer's repos that need a fetch answer 503 for the next 30 seconds.
- Forking a peer's repo can no longer use up the server's memory: git packs it with at most 1 GiB, as it fetches it, and the server no longer holds the list of its objects. A fork that needs more fails.
- A peer's repo can no longer use up the file system's inodes with refs: a mirror holds at most 100,000 (names with more than four parts count for more) and keeps them in one file instead of one each. The mirror of a repo that goes over, or that floods a fetch, is removed.
- One ref that git refuses to write (a branch that isn't a commit, say) no longer keeps a repo, or a peer's mirror, from being synced: it is left out, with a warning in the log. A branch replaced by a folder of branches (`a` by `a/b`) no longer fails either.
- `gitquarry repack` keeps the objects of a ref that git refuses to write. It deleted them, and the repo could then not be opened.
- `gitquarry fsck --git` reports a ref that git refuses to write, which no clone gets.
- An external mirror reports a ref that git refuses to write here as an error, instead of deleting it on the forge or overwriting it here.
- The differences view and the forced sync of an external mirror take such a ref as the repo has it. They showed an older version, and "local wins" could force that one onto the forge.
- A branch an external mirror had pulled and an older version never stored is found also when another instance pushes as the sync starts. It could be deleted on the forge.
- A pull of an external mirror into a branch pushed here in the last 30 seconds no longer fails once with "changed in this repo".
- A branch pushed here in the last 30 seconds and deleted on the forge is deleted here by the same sync, instead of being reported once as a conflict.
- A peer's branch whose name isn't UTF-8 no longer stops its mirror from being refreshed, nor shows up under a made-up name: it is left out, with a warning in the log.
- A fetch of a peer's repo goes on when the visitor who opened it leaves, so a large one is ready for the next visit instead of starting again. At most 4 run at once and one per repo, each with its own time limit, and a shutdown doesn't wait for one nobody is waiting for. Meanwhile a search skips that repo after 5 seconds, and a visitor without an account is sent to log in. The peer is left alone for a while only if the fetch itself fails.
- A mirror opened while a git that outlived its request still writes its refs, or checks those of a commit made through the API or of a push cut by the end of the server, waits for it, instead of removing its lock files after 10 seconds.
- A sync cut short while it writes refs no longer leaves a mirror with part of them, and a peer's mirror is not shown until a fetch completes.
- A failed fetch of a peer's repo no longer removes its mirror while a git left by an earlier visitor is still writing in it.
- Trimming the local mirror cache no longer removes a mirror while a git left by a request that ended is still writing in it.
- A forge that floods an external mirror's sync with refs or messages can no longer use up the server's memory: the sync fails and says why. That includes one that answers with a normal list first and floods the fetch or the push after it, which went on for five minutes; on Linux, each git process that holds the refs is now stopped at 1 GiB. What git needs for the objects themselves isn't limited.
- The front page no longer lists the users and the audit log on every visit:
  the user count and the releases and merges under "recent activity" may lag
  by up to 10 seconds. What each visitor may see is still checked each time.
- Deleting a user twice at once, or changing two passwords at once, no longer miscounts the users with a password, which could lock every admin out and reopen the first-start setup. An instance where that already happened lets its admins in again.
- A rename or move submitted twice, or two visits at once to a listing that fixes a repo's old name, no longer leaves the repo without a name that leads to it. A stale second submit no longer frees the old name once another repo has taken it.
- Purging a deleted repo no longer takes the name away from a repo created with it while the purge was finishing, which left the new repo without a name that led to it.
- A merge that runs into the purge of its repo no longer leaves its objects in the bucket.
- Restoring a branch or tag a mirror deleted is refused when another one leaves no room for its name (`v2` next to `v2/rc1`). Before, both were stored and the repo's local mirror could no longer be brought up to date.
- A forced sync that overwrites the forge's branch or tag keeps the overwritten commits restorable even if `gitquarry repack` runs at the same time; the repack could delete them.
- A push, or a commit made through the API, whose write reached the bucket but whose answer was lost is accepted, instead of being told that another push won.
- A tag made from the web UI or with a release in the API always has its commits in the bucket: one made while its branch was deleted and `gitquarry repack` ran could name a commit that was gone, and the repo no longer synced.
- A forced sync that overwrites this repo's branch or tag keeps the overwritten commits restorable when the bucket's answer was lost: it was reported as not done, and the next `gitquarry repack` could delete them.
- Creating a release and its tag through the API no longer stops at "the tag already exists", with the tag made and no release, when the bucket's answer to the tag was lost. The same goes for a tag made in the web UI.
- A push that reached the bucket is accepted even if storing it ended in an error; one that didn't is still a server error.
- A forced sync that overwrites the forge's branch or tag keeps the overwritten commits restorable when the forge's answer was lost: it was reported as not done, and the next `gitquarry repack` could delete them.
- The shutdown log names the background tasks a drain is waiting for, and those it cuts, in `running`.
- Stopping the server no longer waits the whole grace for a mirror sync, a backup or other periodic work that is stuck: it is cut 30 seconds after the drain starts, and the next start does it again.
- A request that an S3 or R2 bucket accepts and never answers now fails instead of blocking what asked for it until a restart. A read, write or delete gets 2 minutes per attempt and is retried; an upload gets longer the bigger it is, and a download fails after 2 minutes without data.
- One external mirror whose sync never ends no longer stops every later sync until a restart: a repo's part of a sweep is cut after 4 hours.
- Saving a merge request's metadata on a server with no `[tracker]` configured no longer clears its milestone.

- Switching snapshots off with `backup_keep` set no longer prunes the last complete snapshot when the newer ones are incomplete.
- A snapshot whose deletion stops half-way is listed as incomplete, and so is one restored with fewer objects than it had.
- `gitquarry restore --repo` prefers a complete snapshot to a newer incomplete one and says which it passed over, lists the live refs it would undo, and no longer overwrites a push that lands while it runs.
- `gitquarry restore`, of a snapshot or a single repository, no longer writes a `.pack` whose `.idx` can't be restored, and says so. That pack broke every clone of the live repository.
- `gitquarry fsck` reports repositories that lost their `refs.json`, and packs with only one of their two files.
- `migrate`, `record-deploy`, `repack`, `repos`, `backup`, `fsck --git` and the mirror commands stop with an error on a bucket that no server has initialized. They created its encryption key.
- Migrating teams to group members no longer lowers a group owner's access or loses a scoped grant, and a migration stays pending while a record can't be read or an index entry can't be written.
- A Git LFS object that the bucket holds cut short is asked for again on the next push and replaced; an object stored whole is never overwritten.
- An LFS unlock or a release deletion that the bucket refuses is an error instead of a success. Deleting a release that another instance has just created no longer removes its files and leaves it listed.
- Removing a file from a release keeps its bytes while a record in the release trash can still restore it.
- A fork made while a release of its source changes no longer lists a file it didn't get.
- A tag can't be deleted while a release of it is being created on another instance, and a release isn't created for a tag that is being deleted.
- A push or a new tag that overlaps the purge of its repository leaves nothing in the bucket. The tag brought back a repository without settings.
- Deleting a publish mirror whose run log the bucket refuses to delete says so instead of leaving the log behind in silence, and the sync no longer goes on visiting the repo for it.
- Merging a merge request whose fork deleted the source branch is refused saying it isn't a branch. It failed as a server error.
- A deleted publish mirror whose run log the bucket kept is listed on the publish mirrors page with a button to delete the log again. Nothing on the web could retry it.
- Linking a peer credential that keeps being changed at the same time says so in the viewer's language on the tokens page. It answered in English.
- The `/_peers` page and the refusals of its actions follow the viewer's language. They were in English only.
- Creating a user or a group whose name a repository has says that it can be a repository, on the web and in the API. The error only spoke of users and groups.
- A repository that lost its settings in the bucket keeps counting against its owner's storage quota. Its packs, LFS objects and release files stopped counting.
- Generated release notes and source archives no longer fail when a repacked repository is synced at that moment.
- Saving an external mirror and "sync now" answer in the viewer's language. They answered in English.
- A pull of an external mirror that runs into the purge of its repository leaves nothing in the bucket. It could bring back a repository without settings.
- Restoring a branch or tag that a mirror deleted no longer brings back a repository purged at that moment.
- A forced sync, a pull or the keeping of commits never stored, of an external mirror, leaves nothing in the bucket when its repository is purged at that moment. It could leave a pack or the mirror's record of it.
- A push, a merge or a new tag that runs into the purge of its repository is refused and leaves nothing in the bucket. It could succeed and leave its pack there, or a tag could bring the repository back without settings.
- A repository purged right after a push leaves no search index in the bucket.
- `gitquarry repack` and the runs of a publish mirror leave nothing in the bucket when the repository is purged meanwhile. They could leave packs and the run's record there, and a history mirror now stops before it pushes.
- Commits an earlier version pulled from a forge without storing them are no longer lost with the next push when the forge has since rewritten or deleted their branch or tag, the repository has that tag elsewhere, or only another of its mirrors tracks it. They are listed with the mirror's applied deletions, restorable for the same time, and never pushed on their own.
- The sync of an external mirror that runs before a clone and is cut after 5 seconds remembers the branches and tags it had already pushed. It forgot them, so one deleted on either side before the next sync came back.
- Leaving a page, or a request that is cut, stops the git processes that were reading the repository for it. They used to run to their end.
- An issue or merge request comment, or a review, typed on the web keeps the indentation of its first line, so one that starts with an indented code block is shown as such. A comment on a peer's merge request does too when both instances run this version. Blank lines around the text are still dropped.
- An issue or merge request comment, or a review, sent through `/_api/v1` keeps the indentation of its first line too. Blank lines around the text are still dropped.
- The web UI refuses an empty issue or merge request comment, new or edited, and on a peer's merge request, as `/_api/v1` already did. It was stored. A review may still be a verdict with no text.
- An empty comment sent to a merge request through `/_api/pulls/comment`, by a peer or a token client, is refused with a 422. It was stored.
- `gitquarry federation peer remove` fails, with nothing added to the audit trail, when another admin unlinks the peer first. It printed that it had unlinked it and recorded a `peer.remove`.
- `gitquarry federation peer access` and `peer rate-limit` fail in the same way when another admin unlinks the peer first. They reported the change and recorded it.
- Commenting on a peer's merge request goes back to that merge request, and shows there why if the comment wasn't taken. The browser was left on a page with `{"ok":true}` or the error as JSON. `POST /_remote_pulls/comment` now answers a redirect, never JSON.
- Saving a repository's general settings updates its title bar at once: the visibility badge, the archived notice and the description there stayed as they were until the page was loaded again.
- The description, reviews and comments of a merge request on another instance (`/_remote/<peer>/<repo>?view=merge`) are shown as Markdown, as those of a local one, instead of as text with its line breaks lost. The peer isn't trusted for it: raw HTML goes, only absolute `http`, `https` and `mailto` links stay links, images are shown as links to them, there are no footnotes, and a text over 64 KiB or past 8 MiB of HTML for the page is shown as its source.
- A server that is stopping waits for the issue event that `gitquarry-tracker` is sending it, as it does for the other modules' writes, so its webhook isn't lost.
- Events in more than 4096 repositories within half a minute no longer make the server forget which webhooks every one of them has: only the oldest goes.
- A webhook delivery sent again from another server or a command is sent. The server that delivers could still have it as failed, or be taking it off the queue at that moment, and then it stayed pending for good with nothing to send it.
- A webhook delivery that another server has just finished can be sent again at once. For up to `resilience.cache.ttl_ms` (30 seconds by default) it could be refused as still pending.
- When the bucket keeps the bytes of a release asset that is deleted, the page and the API say so and name `gitquarry fsck --apply`, which deletes them, and the log has the reason and the object's key. It was reported as fully done, with nothing in the log.
- Revoking an access token or a federation token, unlinking a peer credential, or deleting a user, a mirror or a webhook no longer fails for good after the same one was deleted twice at once, or after the bucket failed one request of an earlier deletion. What was asked was done, but every later deletion of that kind answered that a sealed copy was still in the bucket, while `gitquarry fsck --archived-credentials` counted 0. The next deletion now clears what is left of those, and so does the command with `--apply`, which reports it apart.
- Revoking a federation token while another one is being revoked no longer leaves the index entry of the other in the bucket for good when that revocation couldn't delete it. The entry opened nothing.
- Revoking an access token whose index entry the bucket refuses to delete no longer leaves that entry there for good, with nothing said. The answer is the one for a sealed copy that stays, and the next revocation, or `gitquarry fsck --archived-credentials --apply`, deletes both. The entry opened nothing.
- `gitquarry fsck` lists the index entries of access tokens and federation tokens that no longer exist, which revocations by earlier versions could leave in the bucket with nothing to find them by, and `--apply` deletes them, except on a backup's replica. They opened nothing. One of a token that exists or is being created is never deleted, nor one that can't be checked, which is listed. Don't run it with `--apply` while a backup is being restored into the bucket.
- A sealed copy of a deleted user's record (with the password hash), or of an unlinked peer credential (with the peer's secret), is purged also when the username or the peer is in use again. A purge left out the names in use, so the copy stayed until that name was deleted once more. It now goes when the name is taken, or the peer linked, again; a copy left before under a name in use goes when that name is deleted, or its peer linked again or unlinked.
- When the bucket keeps an archived copy after an access token or a federation token is revoked, or a peer credential unlinked, the message says that it may be of another one revoked or unlinked before. It always named the one just deleted.
- When the bucket keeps something of a deleted external or publish mirror, or a sealed copy of its token, the command and the log say that it may be of one deleted before. They always blamed the mirror just deleted.
- Creating an account whose name, email or key somebody else takes at that very moment says that it is taken also when the bucket keeps the avatar or the archived credentials of an account deleted before. It said that the new account could not be removed, though it was.
- `gitquarry repack --apply` fails, saying how many, when the bucket keeps some of the old packs, once it has deleted the others. It counted them as deleted. The automatic repack then waits before it tries that repository again, instead of repacking it at every push.
- `gitquarry repack --apply` and the automatic repack delete the index (`.idx`) of a pack that is gone, which a bucket can leave when it deletes an old pack only in part. It stayed for good, and `gitquarry fsck` went on listing it. The command does it also when there is nothing to consolidate.
- A repository opens, and can be repacked, when the bucket has a pack without its index (`.pack` without `.idx`): while another server is uploading it, or because the bucket deleted only the index of an old one. A server that did not have the repository on disk yet could not serve it, and `gitquarry repack` failed. The index is made again on the spot, and the next repack replaces the pack.
- A branch just pushed is served as pushed at once, even if another instance had pushed to the repository a moment before. If something read the repository's refs from the bucket while the push ran, this instance could go back to serving the branch as it was, for up to `resilience.cache.ttl_ms` (30 seconds by default). The push itself was never lost.
- Opening the merge requests of many repositories of other instances no longer makes this one forget every answer it had just got from them: only the oldest one goes. Each of them was asked for again, by everybody, whenever 32 had piled up.
- The new merge request form, for a repository here or on another instance, says which branch is missing or isn't a valid name, in the language of the page, instead of `empty or too-long rev`. The browser asks for both branches before sending it.
- A new Git LFS object uploaded to a server several times at once is counted once in its repository's size and its owner's storage quota. Each of the uploads could be counted, until `gitquarry repos reconcile-usage --apply` corrected it.
- Git LFS uploads, and downloads from a repository that isn't readable by everyone, work over HTTP with the username and password or token that git has, from a credential helper or in the URL. The server told git-lfs that the transfer needed no credentials, so it sent none, got a 401 and tried again without end; it only worked with `http.extraheader`.
- A Git LFS upload to an archived repository is refused at once, saying that it is archived. The server offered to take each object and then refused it with a 403, which git-lfs tried again.
- A Git LFS object that is sent again while the server is still storing it no longer gets a 507 when the owner's storage quota is nearly full. The room that the first upload had reserved counted against the second.
- Sending a Git LFS object that the repository already has no longer gets a 507 when its owner is over the storage quota, since it adds nothing.
- Behind a proxy that terminates TLS and sends no `X-Forwarded-Proto`, the addresses for Git LFS transfers start with `https://` if the instance's public URL does and the request came to its host. They started with `http://`, for which git-lfs may not use the credentials it has.
- The links in the API's answers (`url`, `urls`, those of search hits and of `GET /_api/v1`) start with `https://` in that same case, a proxy that sends no `X-Forwarded-Proto` and a request to the host of an `https://` public URL. They always started with `http://` without the header. The `ETag` of an answer covers its links, so one kept from before no longer matches.
- A request that names its host only in the request line, as HTTP/2 does (`:authority`), gets absolute links from the API and can transfer Git LFS objects. The links were `null` and Git LFS got a 422, `missing Host header`.
- The http clone URL on a repository's page starts with `https://` behind a proxy that terminates TLS, by the same rules as the API's links: `X-Forwarded-Proto`, else the instance's public URL if the request came to its host. It always started with `http://`.
- The clone URLs on the web pages name the host, and the theme and density toggles go back to the page they were used on, when the request names its host only in the request line, as HTTP/2 does (`:authority`). The URLs had `<host>` in its place and the toggles went to the front page.
- The ssh clone URL on the web pages keeps an IPv6 host whole (`ssh://[::1]:2222/…`). It was cut at the first colon.
- Behind a chain of proxies that sends `X-Forwarded-Proto: https, http`, the addresses for Git LFS transfers, the links in the API's answers and the npm registry's tarball URLs start with `https://`, the scheme the client used. The first two started with `https, http://`, which is no address, and the tarball URLs with `http://`.
- A release keeps its two source archives when the repository is archived right after publishing it. They are made in the background, and the server refused to add them, which only its log said.
- Restoring a release from the trash of an archived repository answers 403 in the web too, as every other change to its releases. The page said that it was refused, with a 200.

### Security

- A webhook that another server or a command has just deleted, disabled, pointed at another address or given a new secret is delivered to as it is stored now, or not at all, and a delivery already queued for an event it no longer takes ends as failed, saying so, without being sent. For up to `resilience.cache.ttl_ms` (30 seconds by default), payloads still went to its old address, or for the event just removed.
- Deleting a user is in the audit trail (`user.delete_user`) also when the bucket keeps a sealed copy of credentials that an earlier version archived, and the page and the API say that the user is gone and that `gitquarry fsck --archived-credentials --apply` purges the copy. They answered with a generic internal error, and nothing recorded who had deleted the account.
- Revoking an access token (`pat.revoke`) or a federation token (`federation_token.revoke`), deleting a webhook or rotating its secret (`webhook.delete`, `webhook.rotate_secret`) and deleting an external or publish mirror (`mirror.delete`, `publish_mirror.delete`) are in the audit trail also when the bucket keeps a sealed copy of a credential deleted before, on the web, in the API and from the commands. The change was made and nothing recorded who had made it. For a token the API, and for a webhook the page, now say so and name `gitquarry fsck --archived-credentials --apply`, which purges the copy, instead of answering with a generic internal error.
- Deleting a user goes through also when the bucket keeps a sealed copy of a federation token, theirs or one revoked before, and the page and the API say so as for other credentials. Every attempt failed and the account stayed: with federation off, with its tokens already revoked; with it on, each attempt revoked one more of them. The tokens revoked by a deletion that does fail are in the audit trail (`federation_token.revoke`).
- A new account no longer takes over the federation tokens that a deleted one left under its name: creating it on `/_users`, with the API, with `gitquarry admin create` or in the setup wizard revokes them first, which the audit trail records (`federation_token.revoke`), and nothing is created if they can't be revoked, as when `[federation]` is on and its process doesn't answer. Whoever held such a token could read, and with a write token change, the repositories of the new account.
- `gitquarry-federation` logs each federation token it revokes because its owner's account is deleted or created anew, with its uid and owner, and finishes the job when the server stops waiting for it. If its answer was lost (15 seconds pass, or the connection drops), nothing named the tokens already revoked.
- Deleting a user, or creating one, goes through also when the bucket refuses to delete the index entry of a federation token it has just revoked, and the next deletion of an account or a federation token, or `gitquarry fsck --archived-credentials --apply`, deletes that entry. The account stayed, although the token was dead, and a retry left the entry in the bucket for good.
- A fork, or a repository made from a template, takes the visibility its source has when the copy starts, and a source just deleted is not copied. A repository another server had just made private could be copied into a public one.
- What the federation and artifacts modules ask before they act for somebody (a merge request's comment or merge, a fork from a peer, a package's publish or delete) is answered by the accounts, groups and repositories stored at that moment. For up to 2 seconds after another server or a command took a permission away, the answer was still yes.
- Everything the API changes goes by the token, the account and the permissions stored once the request's body has arrived, as a merge already did. A request that sent its body slowly was judged by those from when it began, so somebody whose access was taken away meanwhile could still finish it, a release asset of hours included.
- A git push, over HTTP or ssh, and what Git LFS uploads, locks and unlocks go by the token or key, the account, the permissions and the repository stored once everything sent has arrived. They were judged by those from when they began, so somebody whose access was taken away during a slow upload could still finish it.
- Access is checked once more right before a write is published, after git has processed the pack and it is in the bucket, which can take hours: a git push over HTTP or ssh, a Git LFS object, and commits, merges, tags, branches, releases, forks and repositories made from a template, by the API, the web UI or a linked instance, and a package version. If the token, key, password or session no longer counts, the account is gone, the permission was taken away, or the repository was archived or deleted meanwhile, nothing changes and whoever sent it is told why. A push is also refused if one of its branches or tags was protected meanwhile. Such a write was finished before.
- A release asset or an avatar uploaded on the web, a form of issues, milestones or the board, and one of linked peers or federation tokens go by the session, the account and the permissions stored once the whole form has arrived. Somebody logged out everywhere or deleted during a slow upload could still finish it.
- A package's publish, and `npm unpublish` of one version, go by the token or session, the account and the permission over the namespace stored once the whole body has arrived. They were judged by those from when they began, so somebody whose access was taken away during a slow upload could still finish it.
- A Git LFS object is stored only if all of it fits in what is left of the owner's storage quota once it has arrived, less what other uploads and copies are storing at that moment; otherwise the answer is a 507 that says the quota is the reason, which git-lfs shows. One whose declared size is already too much is refused before it is received, in the answer to the batch request and by the `Content-Length` of the upload. Only an owner already at the limit was refused, so one large object, or several at once, could go far past it.
- A commit made through the API goes by the branch protections stored when it lands, not by those from when the request arrived.
- A push over ssh goes by the key, account, permission and repository stored at that moment. For up to 2 seconds after another server or a command changed them, a push by somebody just removed, or to a repository just deleted, was still taken.
- Every request that changes something over HTTP (the web UI, the API, a git push, Git LFS uploads) goes by the session, account, token, permissions and settings stored when it arrives. For up to 2 seconds after another server or a command took them away, or up to `resilience.cache.ttl_ms` for what isn't an account, a grant or a repository's settings, it still went by the old ones. Reads keep the cache.
- The periodic run of the publish mirrors reads each one past the read cache right before publishing. For up to 30 seconds after a command or another server disabled one, excluded a path from it or deleted its repository, it could still publish.
- A sync of an external mirror goes by what is stored at that moment before it deletes a ref, on either side, or pulls: the protections, the default branch, the queue of deletions, the refs of the repository and the mirror's own settings. For up to 30 seconds after a command or another server changed them, it could delete a branch just protected or just pushed, apply a deletion just cancelled, or sync a mirror just disabled or a repository just deleted.
- A forced sync of an external mirror checks once more, right before it overwrites a branch or tag, that the ref isn't protected, that the default branch has its confirmation and that the repository isn't archived. It only did so before fetching from the forge and storing the history, which can take minutes. What any sync pulls is held to the repository's protections and archiving at that moment too.
- Restoring a branch or tag that an external mirror's forced sync overwrote, or that its sync deleted, checks the protections and whether the repository is archived as stored at that moment. For up to 2 seconds after a command or another server changed them, it could move a branch just protected or write to a repository just archived. It also no longer takes a ref that another process has just overwritten or deleted for one already restored, which left its history to the next `gitquarry repack`.
- Merging a merge request, and its dry run, goes by the permissions stored at that moment, of who merges and of who reviewed. For up to 2 seconds after a command or another server took them away, a developer could still merge, and the approval of a former reviewer still counted.
- The API no longer gives the numbers of a repository's merge requests to a token that can't read them (one with only `tracker:*` scopes, or confined to paths). An issue closed by a merge request has `closed_by: null` and a `close_reason` without `number` for it, its timeline has `closed_by_merge_request` without `number`, and a merge request's card on the board has no `number`. `gq` and `gq mcp` show what the API answers.
- A token that can't read a repository's merge requests (one with only `tracker:*` scopes, or confined to paths) can no longer put one on the board through the API, `gq board add-card --mr` included: it gets a 403, the same whether or not the number exists. Until now the answer told which numbers did. To add those cards, use a token that also has `repo:read` on the repository, with no path list for it. Cards already there can still be moved and removed.
- A sister's ban list is refused past 20000 entries, and nothing of it is applied or lifted. An answer of tiny entries within the 8 MiB limit took several times that in memory. An instance with more bans of its own than that stops syncing by reconciliation with its sisters.
- Only the first 64 candidates of a peer's gossip answer are read. An answer of tiny entries within the 8 MiB limit was built whole before the list was cut, at several times that in memory.
- Only the first 20 topics of a repo entry are kept while a linked peer's repo list is read. One entry with millions of short topics within the 8 MiB limit took several times that in memory. This instance's own `/_api/repos` lists at most 20 per repo too.
- A linked peer's repo list is refused past 20000 entries. An answer of tiny entries within the 8 MiB limit took several times that in memory. A peer with more public repos than that is shown without repos, and can't be forked from.
- A stored record that decrypts but can't be parsed is reported by its name only. `gitquarry fsck`, the errors of the other commands, the warnings in the server and module logs, backup reports, a refused ssh command and some pages of the web UI also quoted the value that didn't fit, which could be a private GPG key, a token or a recovery code. Logs and backup reports written before keep it: check those of an instance where such a record was reported (`is invalid: invalid type`). The same holds for the sync, publish and restore errors a mirror records and shows.
- A comment on a peer's merge request is in the audit trail as `merge_request.comment`, with `_remote/<peer>/<repo>#<number>`. A comment or a new merge request that may have been stored on the peer without this instance hearing of it (no answer, or a 5xx) is recorded as `merge_request.unconfirmed`, with why, and the message for such a comment says to look for it before trying again. Neither left an entry.
- Unlinking a peer that fails after changing something, from `/_peers` or `gitquarry federation peer remove`, is in the audit trail: a `peer.remove` entry marked `incomplete`, with why, whether the sister relationship ended, how many stored credentials were deleted, the bans of the sister that were lifted and the links left at `browse_only`. The bans it lifted left no trace there.
- Ending a sister relationship that fails after changing something, from `/_peers` or `gitquarry federation sister end`, is in the audit trail: a `peer.end_sister` entry marked `incomplete`, with why, whether the relationship ended, the bans of the sister that were lifted and the links left at `browse_only`. It left no trace there.
- A sister that ends the relationship on its side is in this instance's audit trail: a `peer.end_sister` entry by `sister:<name>`, marked `incomplete` as above if ending it here failed after changing something. It left no trace.
- Unbanning a peer that fails after lifting some of the instance's bans, or after taking its other links down to `browse_only`, from `/_peers` or `gitquarry federation peer unban`, is in the audit trail: a `peer.unban` entry marked `incomplete`, with the names it was lifted from, the links it reset, those still banned and why. It left no trace there.
- One account can open the merge requests of peers' repos under `/_remote/<peer>/<repo>` 120 times a minute, the list, each merge request and each comment sent (`/_remote_pulls/comment`) counted together, and gets a 429 with `Retry-After` past it, whatever it asked for. Each name or number it tried cost the peer a request, with no limit. Browsing a peer's code doesn't count.
- An expired, revoked or wrong access token sent by git no longer counts as a failed login, so a job left with an old token doesn't get the passwords sent from its address refused. Refused tokens have a limit of their own, 30 a minute per address: past it git gets a 429 for any token from there until the minute ends.
- What is done on `/_peers` and with federation tokens and peer credentials on `/_account/tokens` is in the audit trail under the acting user (`peer.add`, `peer.ban`, `federation_token.create`, `peer_credential.link`...), as from `gitquarry federation`. It needs core and `gitquarry-federation` of this version.
- Such an action that takes federation more than 15 seconds, as linking a slow peer does, is waited for up to 2 minutes and recorded. It answered 502 and left nothing in the audit trail, though the change could be made. One that gets no answer is recorded as `peer.unconfirmed`, `federation_token.unconfirmed` or `peer_credential.unconfirmed`, with the action asked for.
- An SSH key added or removed on `/_users` is in the audit trail with its fingerprint, as from `/_account/keys` and `gitquarry user ssh-key`.
- `/_account/keys` refuses a private key pasted as a GPG key, as `gitquarry user gpg-key add` does. It was stored, encrypted like everything in the bucket: whoever pasted one should remove it there and consider it exposed.
- `gitquarry fsck` lists the accounts that still hold a private GPG key, by fingerprint and never the key, and `--apply` removes those keys and nothing else of the account, with an entry in the audit trail. It exits 1 if an account couldn't be read or changed. Snapshots and replicas made before keep the key: its owner should consider it exposed and revoke it.
- `gitquarry fsck` lists the avatar images that no user has in use, and `--apply` deletes them, except on a backup's replica: those of users that don't exist, which versions up to 0.7 left in the bucket, and those that a user replaced or removed and the bucket kept. The image in use is never touched, nor any of a user whose record can't be read.
- `gitquarry fsck` lists the bytes of release assets that neither a release nor its trash lists: the bucket kept them when the asset was deleted, or the server was killed during the upload. Deleting them takes two runs with `--apply` at least 24 hours apart, so an upload under way is left alone, and nothing is deleted from a backup's replica or from a repo with a release that can't be read.
- Deleting a user, on the web, through the API or with `gq user delete`, deletes their avatar image too. It stayed in the bucket, though no page showed it. Images of users deleted before this version are still there, as `avatars/<username>`: `gitquarry fsck --apply` deletes them.
- When the bucket keeps the image of an avatar that is removed, or of a user that is deleted, the page and the API say so and the log has the reason. It was reported as fully done, with nothing in the log.
- Deleting a user revokes their federation tokens also while federation is off. They stayed in the bucket, and once federation was turned back on they worked for the next account created with that name.
- Creating or revoking an API token on the web is in the audit trail (`pat.create`, `pat.revoke`).
- Saving `/_settings`, and changing one's own SSH and GPG keys, password, second factor or email addresses, is in the audit trail under the acting user (`settings.<section>` with the names of the changed fields, `user.<action>`). Only the commands left an entry.
- What is pasted as an SSH key and isn't one is no longer repeated in the error, on the web pages and in the API's answer. It could be the private key.
- An external mirror no longer applies the git configuration of the server's account (`~/.gitconfig`, `/etc/gitconfig`) when it lists, pushes to or fetches from the forge. A `url.<base>.insteadOf` there could send it to an address outside the allowed hosts. A proxy or a private CA set only in that file must be given to the server as `HTTPS_PROXY`, `NO_PROXY` or `SSL_CERT_FILE` in its environment. Nor does it when it reads its local copy or asks git whether a branch or tag can be pulled, nor a publish mirror when it compares commits.
- `gitquarry recreate-repo-config` stops, naming the user, when an account's record can't be read. It left that account out of the list of those who still reach the repo, and wrote the new config.
- A configuration file with an unknown word where a key takes one of a few, or with a `listen` or `internal_bind` that isn't an `ip:port`, is refused without repeating the value, which may be a secret pasted into the wrong line. The key and the line are still named.
- A peer that is banned stops being named to other instances, and loses the rate limit set for it, at once: also when the ban comes from a sister. It took up to 30 seconds. A peer banned since the last gossip round is no longer sent this instance's announcement, which could happen for up to `gossip_interval_secs`. What a banned peer may read or do was already cut off at once.
- When the bucket keeps the archived copies of a deleted external or publish mirror, which hold its forge token, the mirrors page lists the mirror's id with a button to delete them again. The deletion failed with nothing on the web to retry it.
- The `group-members` migration (for groups last saved by 0.4 or earlier) no longer gives a team's members access to a repository that had been moved out of the team's group. If the bucket was already migrated, `gitquarry fsck` lists the permissions to check on repositories moved out of a group before then.
- `gitquarry-tracker` keeps a repo's issue list in memory for up to 10 seconds
  instead of reading every issue on each request to the issue list, the `#`
  completion and `GET /_api/v1/repos/{uid}/issues`. A change made through it
  shows at once, one made to the bucket by another process within those 10
  seconds, and access to the repo is still checked on every request.
- The milestone pages, public ones included, count from that same kept list
  instead of reading every issue on each view.
- One milestone's page and the `#` completion get only the issues they show
  from `gitquarry-tracker`, not the text of every issue in the repo; the
  completion and the milestone's page get no text at all.
- A page of `GET /_api/v1/repos/{uid}/issues` gets only its own issues from
  `gitquarry-tracker`, instead of every issue in the repo with its text.
- The new-issue form reads a commit's templates from git once instead of on
  every view, and ignores a root `ISSUE_TEMPLATE.md` over 64 KiB, as it did
  those in `.gitquarry/ISSUE_TEMPLATE/`.
- The `#` and `@` completion (`/_issues/suggest`, `/_users/suggest`) answers
  429 past 120 lookups a minute per account. `@` offers only people with a
  grant on the repo, and lists the members of its groups only to their own
  members and to admins.
- Below Developer on a repo, an issue's dependencies can only be edited when
  every other issue whose "blocks" or "blocked by" list would change was
  opened by the same user and isn't locked; otherwise the whole edit is
  refused with a 403. Before, anyone who could file an issue could rewrite
  those lists on anyone else's. The request core sends the tracker gained
  `is_moderator` (absent means no), so upgrade core and `gitquarry-tracker`
  together.
- Issue assignees, merge request assignees and reviewers, and a repo's
  required reviewers must now hold a grant on the repo: an explicit
  permission, one through its groups, or ownership of its namespace.
  `default_permission` and being a global admin don't count. An unknown
  account and one without a grant get the same answer ("can't be assigned on
  this repo" or "can't be requested as a reviewer on this repo"), so these
  fields no longer reveal which accounts exist. Saving a list that still names
  someone without a grant is refused until they are granted one or removed.
- A web page no longer shows the tracker's error text when
  `gitquarry-tracker` refuses the server's own call (a wrong internal token or
  mismatched versions). It shows a generic error and the detail goes to the
  log.
- A repository whose `config.json` is missing from the bucket is refused as if it didn't exist: git, LFS, the web, the API and federation. It was read as a public repository with no owner, protections or deletion mark, so losing that one object opened a private repository to anyone, and the next settings change or push stored those defaults. A repository that never got one, because the write failed while it was being created, stops being served too: `gitquarry fsck` now lists the repositories without a `config.json`, run it when updating. `gitquarry restore --repo UID` puts the object back from a backup, along with that backup's refs.
- A merge request from a fork whose `config.json` is missing no longer shows the fork's commits or diff, and can't be merged.
- A permission, session, token, key or account revoked by another process (a `gitquarry` command, another instance, a module) stops working on the server within about two seconds. It could keep working for up to 30, or for `resilience.cache.ttl_ms` if longer, which no longer applies to those reads.
- A git command over an SSH connection that was already open checks the key, the account and its permissions again. With connection sharing (`ControlPersist`), what was revoked kept working until the connection closed.
- A deleted repository is no longer readable while it waits to be purged. Its pages, raw files and merge requests answered anyone who could read it before, on the web and through the federation API (`/_api/pulls`, `/_api/repos`). It now answers as a repository that doesn't exist, except to an admin on the web, and no list shows it. Nor can it be changed: whoever had write permission could still create or delete its tags, branches and releases, upload assets and save its settings from the web. Only restoring it is left to its owner.
- A fork or a repo made from a template gets only the source's published releases. It also got its drafts and the releases and assets in its trash, which on the source only its developers and those who manage it see. They no longer count against the copy owner's quota either.
- A fork or a repo made from a template no longer starts with a copy of the source's issues, comments (deleted ones included), board and milestones. Copies made before this keep theirs.
- A fork's page and a merge request from a fork no longer name the other repository to someone who can't see it listed. In `/_api/v1`, a merge request's `source_repo` is `null` when the fork is deleted or the token can't see it; `source_repo_uid` is unchanged.
- An admin can no longer change a deleted repository from the web either: tags, branches, releases, merge requests, issues, milestones, the board, settings, stars and watches are refused with a message until it is restored, and it can't be forked or used as a template. Restoring and purging it still work.
- An approval satisfies a required reviewer, from the repo's settings or `CODEOWNERS`, only while whoever gave it holds a grant on the repo: an explicit permission, one through its groups, or ownership of its namespace. On a public repo, an account whose access was revoked, or a new one under a deleted account's name, still satisfied it. `default_permission` and being a global admin don't count, so a code owner with only those needs a grant; the refused merge names who.
- A change request blocks a merge only while whoever made it has access to the repo: such a grant, `default_permission` or being a global admin. On a public repo, any account could keep a merge request from ever landing, as could a reviewer whose access was revoked or whose account was deleted. The page marks reviews that don't count, and "approved by" and "changes requested by", in the API too (`approved_by`, `changes_requested_by`), leave their authors out.
- A new account under a deleted one's name no longer inherits its approvals and change requests on open merge requests, even with access to the repo. Reviews made before this version don't record the account and still go by the name.
- A merge refused through the federation API (`/_api/pulls/merge`) for lack of required approvals no longer tells the peer which accounts must approve or which of them have no access to the repository.
- A merge request from a deleted fork no longer shows the fork's changes and can't be merged, from the moment the fork is deleted instead of when it is purged. Restoring the fork brings both back.
- `GET /_api/v1/whoami` no longer gives the name of a deleted repository the token names, or the permissions on it: they are `null` until it is restored.
- `tracker_url`, `artifacts_url`, `federation_url` and the modules' `core_internal_url` log a warning at startup when they are `http://` to another host, since every request carries the internal secret; `gitquarry config check` shows it for the three in `gitquarry.toml`. Use `https://` or a private network. `gitquarry-federation`'s warnings for `allow_non_loopback` now say the same, and an `https://` `core_internal_url` no longer triggers one.
- Asking again for a fork, a repo from a template or a new repo that is still
  being created is refused as a name already taken. Before, the second request
  took the name over and the first copy was thrown away once finished, so each
  retry of a slow fork started another whole copy.
- A fork or a repo from a template that doesn't fit in what is left of its
  owner's storage quota is refused before anything is copied, a dry run of the
  API's fork included. Before, it was only counted.
- Several forks, repos from a template or moves to one owner at the same time
  can no longer go past their storage quota together: each one counts those
  still under way.
- Release assets uploaded at the same time, through the web or the API or
  imported by a mirror, can no longer go past the owner's storage quota
  together either.
- At most 2 copies of repos (forks, repos from a template, forks from a peer)
  run at once per user, and 4 on the whole server. One more waits up to 30
  seconds for its turn and is then refused; before, there was no limit.
- A fork from a peer that doesn't fit in what is left of its owner's storage
  quota is refused, and the reason says so. Its size was counted but never
  checked, so forking went past any quota.
- Only a repo the peer lists as public can be forked from it. Before, anyone
  who knew the name of a peer's unlisted repo could fork it, which made a
  public, listed copy here.
- Federation errors no longer show internals: a failed fork hides git's
  command line and output and the peer's address, a comment the peer refuses
  shows its status but not its text, an unreachable federation isn't named by
  its loopback address, and `/_account/tokens` and `/_peers` don't show
  bucket paths. A failed sister handshake doesn't either, and answers 502
  instead of 400 when it isn't the caller's fault. The detail goes to the log.
- Credentials in a peer's URL (`https://user:password@…`), refused for a new
  peer but kept by one linked before that, no longer reach the log, the error of
  a refused URL, `/_peers`, `/_api/banned-peers`, a sister's ban list or gossip.
- A peer linked with credentials in its URL before that was refused is no longer
  called or sent anything by federation, as core already did for its git URL. It
  is marked on `/_peers` and named in the log at startup: delete it and link it
  again without them.
- A new peer name is limited to ASCII letters, digits, spaces and `.`, `_`,
  `-`, `:`, starting with a letter or a digit, so it can't imitate another
  peer or break a link; peers already linked under other names keep working.
  A sister's ban for an unknown peer is held to the same rule.
  From a peer's repo listing, a repo with an impossible name is dropped and
  long descriptions and topics are cut.
- `/_api/*` and `/_federation/*` answers carry `Vary: Authorization`, and
  those to a token `Cache-Control: no-store`, so a cache in front never hands
  one caller's listing to another.
- The peer secret on `/_account/tokens` is typed into a password field.
- A federation access token now always expires: a blank lifetime means 90
  days, the longest is the operator's `[api] max_token_lifetime_days` (365 by
  default, 3650 when it is 0), and a value that isn't a whole number of days in
  that range is refused instead of creating a token that never expires.
- The federation PR API (`/_api/pulls*`) no longer shows callers core's error
  text or internal addresses, and answers a repo that doesn't exist exactly
  like one the token doesn't cover (403). The token form likewise treats a
  repo the user can't use as nonexistent.
- The merge-request tab of a peer's repo sends a viewer's peer credential to
  the address federation bound it to, read together with the secret, instead
  of one looked up separately a moment before. Federation's
  `/_internal-out/credential/{peer}` answer gained `web_base_url` and
  `link_id`, so core and federation must be upgraded together.
- A peer's merge-request tab (`?view=merges`, `?view=merge`) sends a visitor
  to the login page instead of calling the peer for them; a logged-in view
  reuses the peer's answer, failures included, for 15 s (3 s for one merge
  request, so a fresh comment shows). The error pages of a peer's repo no
  longer show the git command line or the peer's address; the detail goes to
  the log.
- A banned federation peer can't be deleted: the ban goes with the record, so
  unban first. A peer's repo listing (`/_api/repos`) answers 502 while core is
  unreachable, instead of an empty list that reads as "nothing public".
  The federation token page is sent with `Cache-Control: no-store`.
- Asset download redirects are followed by hand: at most 3 hops, `https` on
  the default port to a DNS name whose resolved addresses are all public, the
  connection pinned to those addresses, no token on any hop, proxies ignored.
  Cloud metadata addresses stay refused unless listed exactly.
- The tracker refuses to bind a non-loopback address unless
  `allow_non_loopback = true` is set. Those listeners are plain HTTP and carry
  the internal secret, so off loopback they need a private network or TLS; the
  startup warning now says so.
- Unlinking a federation peer deletes every user's credential for it and its
  sister secret. A credential is only sent to the peer link it was pasted
  for: a peer deleted and linked again under the same name, or whose address
  changed, needs its credentials pasted again.
- A peer URL with credentials in it, or whose host or ssh user isn't a plain
  name (one starting with `-` would reach ssh as an option), is refused, both
  when it is linked and when core fetches from it. A peer's git URL must
  resolve to public addresses when it is linked (unless
  `allow_insecure_peers` is set), and a peer linked by gossip must have its
  git URL on the host of its web URL.
- Core fetches from an `ssh://` peer at the address it checked, keeping the
  host name for the host key (`HostKeyAlias`), in batch mode. For those
  fetches it sets its own `core.sshCommand`, overriding one in the server
  user's git config.
- Browsing a peer's repo (`/_remote/<peer>/<repo>`) no longer lets an
  anonymous visitor make the server fetch: a visitor sees what is already
  mirrored and is sent to the login page otherwise. Only repos the peer lists
  as public open at all. A mirror is fetched at most once a minute, at most 4
  fetches from peers run at once (a request waits up to 30 s for one, then
  gets a 503), each git run against a peer is killed after 10 minutes or once
  the pack it receives passes 1 GiB, a peer gets at most 256 mirrors, and a
  failed first fetch leaves no mirror behind.
- Gossip drops a candidate whose git URL is not on the host of its web URL
  before dialing it, and never keeps or passes it on; such an instance is
  reached only by a manual link. An instance whose own git URL is on another
  host logs a warning at startup, since other instances drop it from gossip.
- A gossip entry keeps the URLs first reported under its name: announcing a
  known name with other URLs is ignored until nobody has reported the entry
  for a day, and a name that is linked or banned here always gossips as that
  peer (or not at all). Gossiped names must be valid peer names (at most 128
  bytes, no `/`, `\` or control characters) and URLs at most 512 bytes.
- The gossip table can no longer be flooded: anonymous entries are evicted
  before ones a linked peer vouches for, one linked peer vouches for at most
  64 entries, an instance hands out at most 64 entries per gossip answer, and
  only the first 64 entries of a seed's answer are checked.
- A sister's ban always lands by peer name: one whose git URL fails today's
  URL rules is no longer skipped at reconciliation, leaving the peer
  unbanned. A peer known here keeps its own URL; a new ban entry is stored
  without the URL, with a warning in the log.
- A sister's bans are bounded: at most 500 of its bans stand here at once and
  a reconciliation takes at most 50 new ones (the rest wait for a later
  round). A sister can't ban a peer that is, or is being made, a sister here.
  Its ban reason is cut to 500 characters and `banned_by` to 64, with control
  characters replaced, and a `banned_at` that isn't a timestamp is replaced.
- Unbanning a peer whose ban came from a sister now sticks: that sister's list
  no longer bans it again at the next reconciliation. Unlinking and linking it
  again makes it follow sisters again. A local ban reason is limited to 500
  characters on one line, what sisters keep.
- Banning a peer that a sister had already banned makes the ban this
  instance's own: that sister can no longer lift it, the other sisters are
  told, and lifting it later sticks even if the sister still lists its ban.
- Lifting your own ban of a peer that a sister banned afterwards takes one
  unban: the sister's ban came back at the next reconciliation and had to be
  lifted again.
- A ban, unban, access level, rate limit or sister change on `/_peers` that
  another change to the same peer overtook now says so and asks to try again;
  it was reported as saved without being stored.
- `/_peers` can end a sister relationship, or withdraw a request for one,
  without deleting the peer: the secret goes and the bans it brought are
  lifted. A banned sister no longer has to be unbanned first, which resumed
  the ban sync until it was deleted.
- Ending a sister relationship, or deleting a sister, on `/_peers` or with
  `gitquarry federation` ends it on the other instance too, which kept the bans
  it had learned and got a 401 at every reconciliation. An instance that can't
  be reached, or runs an earlier version, isn't told and has to end it itself;
  the log says so. It is a new public route, `POST /_federation/sister/end`,
  authenticated with the secret both share.
- `/_peers` says so on a linked peer whose sister ban was lifted here, since
  sisters' bans for it are ignored from then on.
- Federation logs every ban and unban sent to a sister, or why it wasn't
  delivered, and every one from a sister that is refused or ignored here.
- Deleting a sister while its ban list is being applied no longer leaves bans
  behind that nothing would lift.
- Bans left here by a sister deleted under an earlier version are lifted at
  the first reconciliation after the upgrade, as deleting it does now.
- Checking a sister's secret takes at most five reads of the bucket, and one
  for a secret nobody holds, instead of reading every linked peer on a call
  anyone can make. It goes through a new lookup, `.conf/index/sister-secret/`,
  written when a handshake is confirmed and, for sisters confirmed before, at
  startup. A new ban from a sister is counted against its 500 with one listing
  (`.conf/index/sister-bans/`) instead of the same.
- A user's credential for a peer is only sent to a peer linked at `full`
  access that isn't banned: the merge requests tab of a `browse_only` or
  `browse_and_fork` peer, or of a banned one, is read without it.
- `/_search` only searches the mirror of a peer's repo while that peer is
  linked, not banned, and lists the repo as public. Mirrors of a banned or
  unlinked peer, or of a repo it made private or deleted, stay out of the
  results (they age out of the disk through the mirror sweep), and with
  federation down no peer mirror is searched.
- Federation listens before it contacts its gossip seeds, which it now does
  in the background. An announce, to a seed or on the gossip tick, takes at
  most 30 s and checks the instances the other side answers with 16 at a
  time rather than one after another; the tick announces to its sampled
  peers at once.
- The gossip tick's corroboration (fetching each linked peer's gossip list
  and checking the instances on it) makes at most 32 dials at once, at most
  4 for one peer's list, and takes at most 30 s however many peers are
  linked; what is left unchecked waits for the next tick. An instance that
  several linked peers list is checked once per tick, not once per peer.
- Federation builds the peer repo list core shows on the index and in
  `/_search` once for any number of views at the same time, and serves it
  again for 10 s without reading the peers from the bucket. A change on
  `/_peers` or a sister's pushed ban shows at the next view; a ban learned
  at reconciliation within 10 s.
- A slow or hung peer no longer holds up the index and `/_search` each time
  its repo list expires: the last list (at most 5 minutes old) is shown while
  the new one is fetched. A peer never asked before is waited for up to 3 s,
  then listed without repos until it answers. At most 8 peers are asked at
  once, for at most 30 s; the rest wait for a later view.
- Federation forgets the repo list of a peer that was unlinked or banned
  instead of keeping it in memory until it restarts.
- One anonymous gossip announce can no longer get an instance auto-linked.
  `GET /_federation/gossip/peers` now lists only the peers an instance has
  linked and not banned (anyone can read it), marked `vouched`, and only a
  list so marked counts towards `auto_link_min_sources`; it used to include
  whatever anyone had announced. Sources are counted by the host and port of
  their web URL, not by name, an instance linked or banned under one name is
  not auto-linked under another, and an `auto_link_min_sources` of 0 counts
  as 1. A linked peer that still runs an earlier version vouches for nothing,
  so auto-linking pauses until enough linked peers are upgraded, and an
  instance not upgraded stays exposed. Review the auto-linked peers on
  `/_peers`: one linked this way before the upgrade stays linked.
- An announced instance is only accepted under a name it confirms itself: the
  instance at the announced URL is asked (`GET /_federation/gossip/peers?confirm=<name>&at=<url>`,
  which answers yes or no to its `instance_name`), so nobody can file one
  instance under another's name. An instance that can't confirm, because it
  runs an earlier version or has no `own_*_base_url`, is neither gossiped nor
  auto-linked, and a linked peer only counts as a source for an instance it
  linked under the name that instance announces.
- Only peers an admin linked count towards `auto_link_min_sources`; an
  auto-linked peer used to count too, so a few bad links could bring in more.
  An instance with fewer manually linked peers than that no longer auto-links
  anything: link more by hand, or lower it. To make an auto-linked peer a
  source, unlink it and link it again on `/_peers`; raising its access level
  doesn't.
- A federation ban covers the instance's address (host and port of its web URL),
  not only its name: under another name it can't be linked by hand, auto-linked,
  announced or made a sister until it is unbanned. So does a sister's ban of a
  name not linked here, whose web URL sisters now send: `/_peers` shows it. A
  sister on an earlier version doesn't, and its ban of such a name covers the
  name only until it is upgraded.
- An instance already linked can't be linked again under another name: delete
  the old link first. Two links to one address made before this stay; delete
  one of them on `/_peers`.
- While the bucket can't be read, `/_federation/gossip/announce` answers 503,
  since the bans can't be checked.
- Unlinking a federation peer now deletes its sister secret on the `files`
  storage engine too, where it stayed in the bucket. For a peer unlinked before
  this, run `gitquarry fsck --apply`.
- Federation only auto-links when `own_web_base_url` and `own_git_base_url`
  are set: without them it can't tell itself from a candidate.
- Gossip forgets: an entry nobody has reported for 24 h, and a linked peer's
  vouch not repeated in that time, are dropped. An address that doesn't answer
  is left alone for 5 minutes, doubling up to an hour, instead of being dialed
  on every tick and announce; meanwhile it is not passed on, and after 5
  failures in a row it is dropped unless a linked peer vouches for it. An
  instance that comes back is noticed within the hour. One announce or gossip
  list now causes one dial per instance (host and port), however many names or
  paths it lists it under; it used to be up to 65.
- Stopping federation no longer waits for gossip seeds it is still
  contacting at startup: the drain drops that round at once.
- Stopping federation no longer waits up to a minute for a gossip tick under
  way: its announces and checks are dropped at once. A peer being auto-linked
  at that moment is still written whole.
- Stopping an idle `gitquarry-federation`, `-tracker` or `-artifacts` always
  waits for its background work within the grace; now and then it exited
  without waiting.
- Federation's public rate limit (`/_api/*`, `/_federation/*`) counts each
  client as core's own limits do: behind a reverse proxy with
  `trust_forwarded_for = true`, the address the proxy names rather than the
  proxy's own, which every caller used to share; an IPv6 client counts as
  its /64.
- Federation's public rate limit no longer reads the bucket for each
  request: the peers' rate limit overrides are read at most every 30 s, and
  a client that sent as many unknown bearer tokens as the public limit allows
  has no token looked up until the window frees up.
- A peer's own public rate limit now reaches a peer linked by DNS name or
  by IPv6 address, not only one linked by IPv4 address: its URL hosts are
  resolved when the overrides are read (at most 8 addresses each, public
  ones only unless `allow_insecure_peers` is set), and an IPv6 address
  counts as its /64, as callers do.
- A banned federation peer no longer keeps its own public rate limit: its
  callers get the instance's limit.
- Banning a sister now cuts the ban sync with it, both ways: it is called no
  more, not even with its own ban, its secret opens nothing here and its bans
  and unbans are not applied. Unbanning it resumes the sync.
- A ban learned from a sister is no longer passed on to other sisters: each
  gets only the bans this instance issued. Bans that had travelled through an
  intermediate instance are lifted once that instance is upgraded.
- Lifting a sister's ban of a name nobody linked here no longer leaves a peer
  without a URL that every gossip tick tried to call. When it is the admin who
  lifts it, `/_peers` keeps a "not linked" row so the unban sticks; deleting
  the row, or linking the peer, follows the sisters again. Leftovers of
  earlier versions show as such a row and are no longer called.
- Deleting a sister lifts the bans it brought, as if it had lifted them
  itself. One that another sister also holds comes back at the next
  reconciliation with that sister.
- While the bucket can't be read, federation answers 503 instead of empty
  lists with 200: `/_api/instance`, `/_api/banned-peers`, `/_peers` and the
  list a sister pulls, whose empty answer made that sister lift every ban. A
  public repo whose config can't be read makes `/_api/repos` fail (502)
  instead of leaving the repo out.
- A peer that failed to answer once is back on the index and in `/_search`
  within seconds of recovering, not after a minute: a failure is retried
  after 5 s, doubling up to 60 s while the peer stays down.
- A merge request call on `/_api/pulls*` counts against the federation rate limit
  for the calls it makes core do (up to 6) instead of as one request, so a client
  reaches `rate_limit_token_max` or `rate_limit_public_max` sooner there.
  Creating tokens on `/_account/tokens` is limited per user in the same way, and a
  token names at most 256 repos.
- A federation access token sent by a client that has used up its unknown-token
  allowance is never looked up: `/_api/repos*` and `/_api/pulls*` answer it with
  a 429. Such a token still worked for a client whose own limit on `/_peers` is
  above the public one, and otherwise got a 401 or a list without its repos,
  which told the owner of a good token behind the same address that it was
  revoked or its repos gone. A sister's calls and a bucket that can't be read no
  longer use up that allowance.
- Anonymous gossip announces can make an instance check at most 128 candidates
  at once, however many addresses they come from; the ones past that are skipped
  until they are announced again. The rate limit only counted per address. Each
  address gets fewer of those checks than are left free, 64 when it is alone, so
  one that announces instances that hang can't keep everybody else's announces
  from being checked.
- `/_api/repos` with a token asks core for all of its repos in one call instead of
  one per repo, and counts as one request against `rate_limit_token_max`.
  `/_api/repos/{name}` no longer asks about the token's other repos, and counts as 3.
- An error in a config file (`gitquarry.toml`, a module's own, `gq`'s
  `hosts.toml`) names the line or the key but no longer quotes the line or the
  value, which could put a passphrase or token in the output of
  `gitquarry config check` or in the startup log.
- An account that names 10 accounts that don't exist within a minute (granting
  a repo permission, adding a group member, `GET /_api/v1/users?username=`,
  `/_packages/<namespace>/…`) is then refused with the same answer for every
  name until that minute ends, so they no longer serve to enumerate accounts.
  Naming existing accounts never counts, and admins are not limited in the
  forms.
- Leaving the page of a peer's repo while its peer doesn't answer, or running
  into the fetch time limit, stops every git process of that fetch. The
  helper that talks to the peer used to stay behind, connected, for as long
  as the peer liked.
- One slow peer no longer blocks the pages and forks of every other peer's
  repos: of the 4 fetches from peers that run at once, each peer has one and a
  single second one is shared by all, and listing its refs, not just fetching them, gives up on a connection that
  has been stalled for a minute.
- A peer that answers 401 is no longer sent the git credentials of the account
  the server runs as. git runs against a peer ignore that account's
  `~/.gitconfig`, `/etc/gitconfig`, credential helpers and `~/.netrc`. If you
  relied on one of them to reach a peer, move a private CA (`http.sslCAInfo`)
  to the system trust store and an ssh key (`core.sshCommand`) to
  `~/.ssh/config`; `http.proxy` no longer applies to peers.
- git and Git LFS over HTTP answer a private repo you can't read exactly like
  one that doesn't exist: 401 without valid credentials, 404 with them.
  Before, a missing repo was a 404 and a private one a 401 or 403, which told
  anyone which names exist. Cloning a mistyped name now asks for a login.
- A merge request that changes a file whose name has quotes, tabs or
  non-ASCII letters now asks for the review of its `CODEOWNERS`; such names
  matched no pattern before. File search links to them work instead of
  failing with a 500: in a repo already indexed, from its next push on.
- A merge request from a branch into itself is refused.
- A page or raw link to a file or folder that isn't in the repo answers 404
  instead of 500, and no longer logs a server error.
- A merge request that moves or renames a file asks for the review of the
  `CODEOWNERS` of its old path as well as the new one; moving a file away used
  to skip its owners.
- Without logging in, `/_profile/<user>/favorites` and `/_avatar/<user>` no
  longer tell whether an account exists: a private favorites list (a 403
  before) and an account without an avatar now get exactly the 404 of an
  unknown user.
- `/_group/<path>`, `/_profile/<group>` and `/_packages/<group>/…` no longer
  tell whether a group exists: anyone but its members (an ancestor's included)
  and admins gets exactly the answer for a name nobody has, as on the REST API.
  On `/_packages`, admins who aren't members do too. The group page therefore
  no longer lists a group's public repos to outsiders; the repos themselves
  stay open.
- Calls between core and its modules ignore `HTTP_PROXY`/`HTTPS_PROXY`/`ALL_PROXY`. Before, with one set and no `NO_PROXY` for loopback, they went through the proxy with `internal_token` in clear: if that applied to you, rotate it (`gitquarry rotate internal-token`). A module URL on another host must now be reachable without a proxy. `gq` does the same for a server on loopback, whose token was exposed the same way.
- Calls between core and its modules fail on a redirect. Before, they followed it and sent `internal_token` to whatever address it named. A module URL that answers with a redirect (`http://` to `https://`, for example) must be changed to the final address.
- The new merge request form ignores a `MERGE_REQUEST_TEMPLATE.md` over 64 KiB.
- Unlinking a peer or lifting its ban no longer erases a ban put on it at that very moment: the action fails and asks to try again. In the same way, an LFS unlock no longer frees a path that somebody else has locked since.
- `/_search` answers 429 past 30 searches a minute per anonymous address or 120 per account, and lists at most 100 repos of linked peers.
- Issue, milestone and board changes made through the web answer 429 past 120 a minute per account.
- A `CODEOWNERS` with more than 10,000 rules stops the merge with the reason, whatever the merge request touches, instead of every rule being tried against every changed file. No rule is skipped silently: shorten the file with a push to the target branch.
- A `CODEOWNERS` pattern, or a publish mirror's path pattern, with many `**` no longer hangs the server or, when very long, crashes it: matching no longer retries every combination, and a merge does it without holding up other requests. Which paths a pattern names doesn't change.
- A repository's former name no longer opens it when the rename or transfer couldn't release that name: the previous owner kept full access through it. The move now reports that failure instead of hiding it, the server logs each use of such a name and `gitquarry fsck` lists them, for `--apply` to release; run it when updating. A name is kept while the repository's current one doesn't lead to it.
- `deploy.sh` refuses a `deploy.conf` that everyone can read, since it may
  hold the canary password: `chmod 0600` it before the next deploy.
- A deploy's audit entry names who ran it instead of `operator`, also with the
  compose adapter.
- The token form at `/_account/pat` answers the same for a repo you can't open as for one that doesn't exist; before, it created the token and so told any account which private repos there are. That page and `GET /_api/v1/whoami` no longer give the name of a repo the token's owner can't read, for example after losing access to it: the page shows `?` and `whoami` a `null` `repo`.
- `/_avatar/<user>` answers the 404 of an unknown user, and logs the error, when the stored image is missing or unreadable; the 500 it gave told that the account exists. `/_profile/<name>` reads as much from the bucket for a name nobody has as for an account with nothing public, which used to take longer.
- Adding an SSH key or an email address that is already in use no longer says that it belongs to another user.
- Two accounts adding the same SSH key, or the same additional email address, at the same moment no longer both keep it, which made SSH sign one of them in as the other: one of the two is refused. An account created with a key that another one takes at that moment isn't created.
- A merge request with a very long thread can still be opened from another instance: `/_api/pulls/detail` sends the newest 500 comments and 500 reviews at most, 1 MiB of each, and says how many it leaves out in `comments_omitted` and `reviews_omitted`, which the page of a remote merge request shows. It read and sent all of them, so whoever could comment could make the merge request impossible to open from other instances and use up the server's memory. That page also stops reading a peer's answer at 8 MiB, instead of keeping whatever the peer sent.
- The merge request tab of a remote repository stops reading a peer's list at 8 MiB and shows its first 500 merge requests, instead of keeping whatever the peer sent, which let a hostile one use up the server's memory. `/_api/pulls` now sends the newest 500 merge requests at most, up to 2 MiB, and says how many it leaves out in the `X-Gitquarry-Omitted` header, which that tab shows.
- Showing a merge request with a very long thread, or the merge requests of a repository with many, no longer starts every read from the bucket at once: 32 at a time. In `/_api/v1`, a page of comments or reviews, and the comments of a merge request's view, no longer hold the whole thread in memory; what they answer doesn't change.
- The words after the language of a fenced code block no longer end up as CSS classes of the page, which let the author of a README, issue or comment give the block the look of another part of the site.
- A merge request opened or a comment sent through `POST /_api/pulls` and `/_api/pulls/comment`, as other instances do, is in the audit trail of the instance that receives it: `merge_request.create` and `merge_request.comment`, under the account the token belongs to and with `via=federation` as detail. It left no entry before.
- A merge made through `POST /_api/pulls/merge`, with a federation token, is in the audit trail too, as `merge_request.merge` with `via=federation` as detail, and in the recent activity of the home page. It left no entry before.
- The page of an issue or merge request whose texts make more than 8 MiB of HTML shows the rest of them as their source: a few comments of a few KiB, with very wide tables, made a page of tens of MB, which anyone who could comment could use to exhaust the server and the browsers that opened it.

### Upgrade notes

- From 0.4.x, stop the old server before starting this version, as for any
  version since 0.5.0, and don't start it on the bucket again. Someone it takes
  out of a team while the groups are being migrated can keep their access. See
  [docs/operations.md](docs/operations.md#from-04x).
- Right before upgrading, stop 0.7.0 and its modules and back up with its
  `gitquarry backup --with-derived --dest bucket:NAME` to a destination used for
  nothing else (with modules, not a `path:` directory or a `redb` bucket), then
  point the backup settings at another one before this version starts. A replica
  made without `--with-derived` needs `gitquarry backfill-repo-index --apply`
  before 0.7.0 starts on it, or it finds no repository. Left as they were, its
  backups fail instead of making that replica unreadable for 0.7.0, scheduled
  ones included. Restoring a
  0.7.0 snapshot into the upgraded bucket isn't a way back either: 0.7.0 goes on
  refusing the bucket. Steps in
  [docs/self-update-concept.md](docs/self-update-concept.md#rollback-blocked-by-the-reader-floor).
- On MinIO, check before upgrading for packages and groups whose names end in
  `.json`: this version refuses new versions and subgroups under them (see
  Breaking).
- Upgrade the server and its modules together, all stopped first: there is no
  rolling update to this version.
- The first sync of each external mirror with `deletions` on after upgrading
  deletes nothing, on the forge or here, releases included. It runs when the
  server starts. A branch or tag missing here may have been deleted, or pulled
  by an earlier version and never saved, so the first sync takes it as new: a
  mirror that pulls brings it back, and a push-only one leaves it on the forge
  for good. If you had deleted it on purpose, delete it again (on the forge for
  a push-only mirror). Later syncs delete as configured.
- Sync every external mirror that pulls before upgrading, and fix what it
  reports. An earlier version could show a branch or tag as in sync without
  having stored it, and syncing again on that version doesn't store it.
- After upgrading, start the server on the same mirrors directory
  (`--mirrors-dir`); with several instances, start first the one that was
  syncing the mirrors. Until its first sync ends, don't push through another
  instance or run commands that write to a repository. It keeps what wasn't
  stored: a mirror that pulls gets it again if the forge still has it, and the
  commits can be restored from the mirrors tab for the mirror's retention (30
  days by default). If the repository changes elsewhere before that, the branch
  or tag is dropped and reads as deleted here: with `deletions` on it is still
  pulled again from the forge, as said above; with `deletions` off it shows as
  diverged, and pushing it from a clone brings it back. Commits that neither
  the forge nor a clone has are then lost.

## [0.7.0] — 2026-12-19

Technical notes: [`tag-changelog/v0.7.0.md`](tag-changelog/v0.7.0.md).

### Breaking

- Upgrade from 0.6.1 with a stop, not a rolling update (the technical notes
  declare `compat: stop-the-world`): stop every 0.6.1 server, hook and
  command before starting 0.7.0. 0.6.1 can't read an unlisted repo and would
  accept a 0.7.0 API token for git.
- A new repo visibility, `unlisted`, is stored in the repo's config. An
  earlier version can't read such a repo at all (its config fails to
  load), so set every unlisted repo to another visibility before
  downgrading.
- API tokens are now a kind of their own, with scopes (`repo:read`,
  `repo:write`, `repo:admin`, `packages:read`, `packages:write`,
  `account:read`, `account:write`, `admin:read`, `admin:write`; `tracker:read`
  and `tracker:write` are reserved and grant nothing yet, since no tracker
  API route exists). A token made before this version is a
  git token: it still clones and pushes but `/_api/v1` refuses it, and an API
  token is refused by git. Create API tokens on `/_account/pat` (kind
  "API"). A token with only `packages:*`, `account:*` or `admin:*` scopes needs no repo.
- `/_api/v1` addresses repos by `uid`: `/_api/v1/repos/{namespace/name}`
  and `/_api/v1/forks/{namespace/name}` from the 0.7.0 pre-releases are
  gone, with no alias, replaced by `/_api/v1/repos/{uid}` and
  `/_api/v1/repos/{uid}/forks`. Look a name's uid up with
  `GET /_api/v1/repos?full_name=namespace/name`; `gq` does it for you.
- The code and merge request endpoints of the 0.7.0 pre-releases moved under
  the repo's uid, with no alias: `/_api/v1/code/<op>/{namespace/name}` is now
  `/_api/v1/repos/{uid}/<op>` (`log` is now `commits`), and
  `/_api/v1/merges/<op>/{namespace/name}?number=N` is now
  `/_api/v1/repos/{uid}/merges[/N[/<action>]]`. A merge request answer
  carries the shared fields every resource has, with its number as `uid`.
  An invalid repo or merge request number answers `not_found`, as a missing
  one does.
- The release endpoints of the 0.7.0 pre-releases moved under the repo's uid,
  with no alias: `/_api/v1/releases/<op>/{namespace/name}?tag=` is now
  `/_api/v1/repos/{uid}/releases[/{tag}]` and
  `/_api/v1/releases/assets/<op>/{namespace/name}?tag=&name=` is now
  `/_api/v1/repos/{uid}/releases/{tag}/assets[/{name}]`. The tag and the
  asset name are one path segment each, so a `/` in a tag is sent as `%2F`.
  A release answer carries the shared fields every resource has, with its
  tag as `uid`, and `created_at` moved there; the view's `can_write` is gone
  (`can` lists `write`). A malformed tag or asset name answers `not_found`,
  as a missing one does.
- `POST /_api/v1/tokens/self/repos` takes repo uids in `repos`, and a merge
  request's `source_repo` is the fork's uid, no longer its
  `namespace/name`. `gq token add-repo` takes the uid that `gq repo create`
  and `gq repo fork` print.
- `gitquarry-artifacts` and `gitquarry` talk through a new loopback
  contract (`/_internal/artifacts/namespace-permission` and the
  `x-gitquarry-caller`, `-owner`, `-namespace` and `-npm-registry-url`
  headers). Upgrade both together; a publish through a core that predates
  the namespace header is refused.
- Also behind the stop: 0.6.1 drops the tracker, board and mirror settings
  this version adds whenever it saves those objects, misreads new mirror
  records, and its tracker and registry processes don't speak to a 0.7.0
  server. Run core, tracker and registry of the same release.
- Merges close the issues they name (`closes #N`) only when merged into the
  repo's default branch. To keep closing from any branch, set "merges that
  close issues" to any branch in the repo settings.
- `#N` links only issues and `!N` only merge requests; `#N` no longer falls
  back to a merge request, and `closes !N` closes nothing.
- Stricter tracker input: milestone due dates must be `YYYY-MM-DD` (old
  free-text dates still load), issues can't be put on a closed milestone,
  the same issue or merge request can't be on a board twice, and the issue
  list answers 400 to an unknown sort, page or filter value.
- Federation only talks to `https://` peers. An `http://` entry in
  `seed_peers` stops federation starting, and stored `http://` peers get
  nothing until re-added with `https://`; `allow_insecure_peers = true`
  restores the old behaviour for a lab. Without it, a peer whose host
  resolves to a loopback, private or other internal address isn't
  contacted either, so peers on an internal network need the setting too.
- A tag can't be deleted (in the web UI, by push, or by a mirror) while it
  has a release; delete the release first.
- External mirrors no longer sync a tag that points somewhere else by
  ancestry: it stays diverged until the mirror's "move tags" setting is on.
- A config file that group or others can write and that holds a literal
  secret is refused at startup (0.6.1 only warned): `chmod go-w`, or use
  `env:`/`file:` sources. A secret that literally starts with `env:`,
  `file:` or `literal:` must be written `literal:<value>`.
- git and gpg run with a minimal environment (`PATH`, `HOME`, locale,
  `TZ`, `TMPDIR`); proxies only reach mirror fetches and pushes. Settings
  such as `GIT_SSH_COMMAND`, `SSH_AUTH_SOCK` or `GNUPGHOME` in the service
  environment no longer apply.
- Stopping the server drains it: about 5 s unready, up to 120 s for running
  clones and pushes, then the rest is cut. Give the container a stop
  timeout above 130 s (the compose files set 150 s).
- The compose file keeps the write spool and mirrors in the
  `gitquarry-spool` and `gitquarry-mirrors` volumes. Let the old container
  stop cleanly before recreating it, or writes still queued in it are lost.
- The Docker image runs as uid/gid 10001 instead of root. Make
  `gitquarry.toml` (and the module configs and any `file:` secret) readable
  by 10001 on the host, e.g. `chown 10001:10001` with mode 0600. Volumes an
  earlier image wrote as root need a one-shot `chown -R 10001:10001` from the
  new image before it starts (docs/docker.md, "Running with Docker"); otherwise the start
  stops and names the directory.
- Each server needs its own mirrors directory and disk cache directory; a
  second server on the same one refuses to start. A relative cache
  directory now lives under the user cache directory.
- Personal access tokens can no longer be created without an expiry unless
  `[api] max_token_lifetime_days = 0`: the default maximum is 365 days and
  the default lifetime 90 days (see Changed).
- `internal_bind` of `[federation]`, `[tracker]` and `[artifacts]` must be a
  loopback address, or the configuration is refused.
- The compose files publish the web port on `127.0.0.1` only: a setup with
  no reverse proxy on the host loses remote access.
- An empty `[federation]` `internal_token` is refused at startup.
- External mirrors: a plain `http://` host needs an `http://host` entry in
  `mirror_extra_hosts`, and a push-only mirror no longer downloads from the
  remote.
- LFS uploads are capped at 2 GiB (`[lfs] max_object_bytes`) and at most 16
  downloads run at once (`max_concurrent_downloads`; 503 with `Retry-After`
  beyond that).
- An account with two-factor authentication can no longer use its password
  for git over HTTP (use an access token), and every web session is closed
  when 0.7.0 is deployed.

### Added

- GitHub workflows build and publish a multi-arch (amd64, arm64) image to
  Docker Hub (public, `yerasuu/gitquarry`) and release binaries from a
  `vX.Y.Z` tag, and check fmt, clippy, tests and `cargo audit` on pull
  requests. The published image is smoke-tested on both architectures
  before `latest` moves to it; a failed smoke test leaves the version tag
  published but `latest` and the GitHub release untouched. Each release
  carries build provenance attestations, an SPDX SBOM per image platform,
  `SHA256SUMS`, and the two files a Pi needs: `docker-compose.hub.yml`
  (self-contained, image from Docker Hub, version required) and
  `hub.env.example`. [docs/deploy-raspberry-pi.md](docs/deploy-raspberry-pi.md)
  covers a Raspberry Pi deployment and the release pipeline. The image still
  ships no configuration: `gitquarry.toml` is yours to write and mount.
- `/_api/v1` describes itself: `GET /_api/v1` lists every resource with
  its URL template and methods, and `GET /_api/v1/openapi.json` is an
  OpenAPI 3.1 document of the whole API (parameters and their limits,
  request and answer bodies, error codes, the scope and repo permission
  each call needs), both built from the routes the server answers, so they
  never drift from it. Both need an API token. `gq api spec` prints the
  document and `gq api GET /` the index.
- `GET /_api/v1/search` finds repos (name, description, topics), merge
  requests (title, description, number) and commit subjects across every
  repo a token can read, and a repo's code when `repo` names it. A repo the
  token can't read never shows, not even in a count; one request looks at
  25 repos at most and hands back a cursor for the rest. `gq search` wraps
  it (`--type`, `--repo`, `--namespace`, `--status`, `--all`).
- `POST /_api/v1/batch` runs up to 20 reads in one request, each answered
  in its own entry exactly as its `GET` would be for the same token, in the
  order sent; a failing read doesn't fail the others. Each read counts
  against the token's rate limit, and the batch once more, and the whole
  answer stays under `[api] max_response_bytes` (an entry past it is
  `response_too_large`). `gq api batch ID=PATH...` sends one.
- `/_api/v1` errors come from a closed list of 24 codes, each with one fixed
  HTTP status, and every error carries a `hint` string with the next step
  (it was `null` for some). The table is in docs/api.md ("API errors").
- Every config key can be overridden without editing the file: `--set
  section.key=value`, or an environment variable `GITQUARRY__SECTION__KEY`
  (`GITQUARRY_TRACKER__`, `GITQUARRY_ARTIFACTS__` and `GITQUARRY_FEDERATION__`
  for the modules). The tracker, artifacts and federation binaries now accept
  `--config`, `--set`, `--help` and `--version`, and each `gitquarry` flag
  (`--web-bind`, `--shutdown-grace`, ...) has a `GITQUARRY_*` variable.
- The npm packument now carries `time` and `modified`, so `npm install
  --before` and `--min-release-age` can tell when a version was published.
- `npm install` of a package whose full metadata is over
  `max_packument_bytes` is answered with the abbreviated form instead of a
  413; `npm view` and other clients still get the 413.
- Package registry, an optional `gitquarry-artifacts` binary configured by
  `gitquarry-artifacts.toml` (see `gitquarry-artifacts.toml.example`) and an
  `[artifacts]` section in `gitquarry.toml`. Clients reach it through the
  main port at `/_packages/<namespace>/raw/...` (upload and download any
  file as a versioned package) and `/_packages/<namespace>/npm/` (a real
  npm registry: `npm publish`, `npm install`, `npm view`). Without
  `[artifacts]` those routes answer 503.
- Limits for the registry, all set in `gitquarry-artifacts.toml`:
  `max_blob_bytes` (256 MiB), `quota_bytes` per owner (10 GiB),
  `max_versions_per_package` (1000), `max_packument_bytes` (64 MiB),
  `max_concurrent_downloads` (16), `max_concurrent_publishes` (4) and
  `download_idle_timeout_secs` (60). Refusals come back as JSON
  `{"code", "message", "hint"}` (`quota_exceeded`, `too_many_versions`,
  `request_too_large`, `package_name_taken`, `version_exists`,
  `scope_mismatch`, `integrity_mismatch`, `busy` with `Retry-After`).
- npm scopes belong to their namespace: `@alice/x` is published only
  through `/_packages/alice/npm/`. Package names are first come, first
  served across namespaces.
- API tokens with scopes, optionally confined to paths of a repo:
  `repo:*`, `packages:*` for the registry, `account:*` and `admin:*`. What a token may do
  is the lower of its scope and its owner's own permission.
- `/_api/v1` limits: requests per minute per token, failed authentications
  per minute per address (an IPv6 client counts as its /64), page size and
  response size, set under `[api]` in `gitquarry.toml` with `RateLimit-*`
  response headers. Every write takes `?dry_run=true` (checks everything,
  writes nothing) and `Idempotency-Key` (a retry replays the stored answer),
  and reads accept `?rev=` to pin a commit. Only responses for a valid token carry
  `RateLimit-*`; a `429` always carries `Retry-After`, and a write answered
  from its stored `Idempotency-Key` record carries `Idempotent-Replayed: true`.
- `/_api/v1` repo endpoints, for the `gq` CLI and agents, addressing a repo
  by its `uid`, which a rename or move never changes:
  - `GET /_api/v1/repos`: the repos the token names, paged, with
    `?namespace=` to keep one namespace and `?full_name=namespace/name` to
    find one repo's `uid` (an empty page when the token can't read it).
  - `GET /_api/v1/repos/{uid}`: one repo, with the token's permission on it,
    what it may do (`can`), its web and clone URLs, and an `ETag`.
  - `POST /_api/v1/repos`: create an empty repo (instance admins, token with
    `repo:admin`).
  - `POST /_api/v1/repos/{uid}/forks`: fork into your own namespace or a
    group you own (token with `repo:write`, not confined to paths of the
    source).
  - `PATCH /_api/v1/repos/{uid}`: change the description, visibility or
    archived flag (`repo:admin`, not confined to paths of the repo); with `If-Match`, only if the repo still
    has that `ETag` (`precondition_failed`, 412, otherwise).
  - Every repo answer starts with `uid`, `url`, `created_at`, `updated_at`,
    `permission` and `can`. Repos now record when they were created (also by
    fork, template or peer seed) and when their config was last written
    (settings, pushes, forks, stars). Repos created before 0.7.0 answer
    `null` until then; nothing backfills them.
- `GET /_api/v1/whoami`: the calling token's scopes and, for each repo it
  names, its permission, ceiling and paths.
- `POST /_api/v1/tokens/self/repos`: a token with `repo:admin` adds to its
  own scope the repos it created or forked through the API, named by the
  uid the create or fork answered (until then the token can't look the
  repo up by name), up to 32 per
  request and 256 per token, at `owner` or the `ceiling` asked for, never
  above what the token's owner holds on the repo. A repo already named keeps
  its ceiling; adding it again changes nothing.
- `GET /_api/v1/tokens/self/audit`: any API token reads what it did itself
  through the API (repos created and forked, repos added to its scope,
  merge requests, merges, releases), newest first and paged, with `?since=`
  and `?action=`. Each event gives its time, action, the repo's current name,
  the write's `Idempotency-Key` and its outcome; never another token's
  events, an address or a user agent, and nothing about a repo the token may
  no longer read. Revoking the token deletes its trail.
- `POST /_api/v1/tokens/self/renew` (`{"days": N}`, default 90) pushes the
  calling token's expiry to N days from now, within the instance's maximum,
  and `DELETE /_api/v1/tokens/self` revokes it; both are audited and take
  `dry_run` and `Idempotency-Key`. Renewing never changes the token's scopes,
  repos or paths, and under a maximum never takes a token past its creation
  plus that maximum, however often it renews.
- `[api] max_token_lifetime_days`: the most days a personal access token may
  be created or renewed for (absent: 365; an explicit `0`: no maximum, and
  only then may a token be created without an expiry).
- Code endpoints, to read a repo without cloning it (token with `repo:read`,
  kept inside the token's paths; every answer names the commit it read as
  `revision`, so `?rev=<revision>` repeats it):
  - `GET /_api/v1/repos/{uid}/tree?path=`: a directory, paged.
  - `GET /_api/v1/repos/{uid}/blob?path=&start=&end=`: a file or a range of
    its lines; a large one comes back cut with `truncated`, a binary one
    without content.
  - `GET /_api/v1/repos/{uid}/commits?path=&since=`: commits, paged.
  - `GET /_api/v1/repos/{uid}/diff?base=&path=`: changed files and their
    patch between two revisions, cut with `truncated` when large.
  - `GET /_api/v1/repos/{uid}/search?q=&path=`: lines that contain a text,
    paged.
  - On a repo larger than `[api] path_required_above_mib` (256 MiB by
    default), commits and search need a `path`.
- `POST /_api/v1/repos/{uid}/commits`: commit file changes (`put`,
  `delete`, `move`; at most 100 changes, 1 MiB per file, 8 MiB per request)
  on top of `base_sha` to a branch, without a clone. Only to a branch that
  is neither the default one nor protected, whatever the token's
  permission: those answer `forbidden` and take changes through a merge
  request. Needs `repo:write` and developer on the repo, and every path
  inside the token's paths. `base_sha` is the branch's head the caller
  read, and a branch that moved since is refused with `stale_head`;
  `create_branch` makes a new branch at `base_sha`. The commit's author is
  the token's owner and its committer the instance, which signs it as it
  signs merge commits. It lands the way a git push does (the same checks,
  quota, size accounting and `push` webhook event) and is recorded in the
  audit log as `code.commit`.
- Users, groups and tokens through `/_api/v1`, under four new token
  scopes: `account:read` / `account:write` for your own account, tokens and
  the groups you own, and `admin:read` / `admin:write` for every user, group
  and token, which work only while the token's owner is an instance admin.
  Neither needs a repo nor reaches into one.
  - `GET /_api/v1/users?username=` looks a user up; the full list,
    `POST /_api/v1/users` (a user with no password) and
    `DELETE /_api/v1/users/{uid}` are for admins. `PATCH` sets your own
    appearance preferences, and for an admin a user's admin flag and
    storage quota. An admin can't demote or delete themselves here. Another
    user's email, admin flag and quota are shown only to admins; password
    hashes, 2FA secrets and keys never.
  - `/_api/v1/groups`: the groups you belong to (every group for an admin),
    subgroups created by a group's owners, description and members edited by
    them; top-level groups, storage quotas and deletion stay with admins. A
    change that would leave a group with no owner is refused with the new
    `last_owner` error (409).
  - `GET /_api/v1/tokens` and `GET /_api/v1/users/{uid}/tokens` list
    tokens without their secrets; `DELETE /_api/v1/tokens/{uid}` revokes
    one of yours (anyone's for an admin) and `POST .../renew` renews one of
    yours that reaches no further than the calling token.
  - A user, group or token the token can't see answers the same
    `not_found` as one that doesn't exist; every change is in the audit log
    and the token's own trail, and the destructive ones take
    `?dry_run=true` and `If-Match`.
- Merge request endpoints (reads need `repo:read`; opening, commenting and
  reviewing need `repo:write`; editing, closing or reopening someone else's
  merge request, and merging, need developer on the repo as in the web UI;
  a token confined to paths of the repo, or of the fork a new merge request
  comes from, gets none of them):
  - `GET /_api/v1/repos/{uid}/merges?status=&q=`: merge requests, newest
    first, paged; `status` is `open` (default), `closed` or `all`.
  - `POST /_api/v1/repos/{uid}/merges`: open a merge request from a branch
    of the repo or of a fork of it (`source_repo`, the fork's uid).
  - `GET /_api/v1/repos/{uid}/merges/{number}`: one merge request with its
    reviews, comments, source head and whether it would merge cleanly, and
    an `ETag`.
  - `PATCH /_api/v1/repos/{uid}/merges/{number}`: title, description,
    labels, assignees, reviewers.
  - `POST /_api/v1/repos/{uid}/merges/{number}/comments`: comment on the
    thread or on a diff line.
  - `POST /_api/v1/repos/{uid}/merges/{number}/reviews`: approve, request
    changes or comment, naming the source head reviewed; a review of an
    older head is refused.
  - `POST /_api/v1/repos/{uid}/merges/{number}/{close,reopen,ready,draft}`.
  - `POST /_api/v1/repos/{uid}/merges/{number}/merge`: merge with `merge`,
    `squash`, `rebase` or `fast_forward`, optionally deleting the source
    branch.
  - Edits, state changes and merges take `If-Match` with the `ETag` read,
    and then apply only if the merge request (its source head included) is
    still that version.
- Release endpoints, to work with releases and their files (reads need
  `repo:read`, and a draft shows only to a token that could publish it;
  every write needs `repo:write` and developer on the repo, as the web UI's
  release forms do; a token confined to paths gets none of them). A release
  is addressed by its tag, one path segment (`v1/rc1` is `v1%2Frc1`):
  - `GET /_api/v1/repos/{uid}/releases`: releases, newest first, paged.
  - `GET /_api/v1/repos/{uid}/releases/{tag}`: one release with its notes,
    flags and assets (size, type, SHA-256, download URL), and an `ETag`.
  - `POST /_api/v1/repos/{uid}/releases`: a release of an existing tag, or
    of a new tag created at `target` (a branch, tag or commit);
    `generate_notes` fills the notes from the commits since the previous
    tag. The source archives follow in the background, as in the web UI.
  - `PATCH /_api/v1/repos/{uid}/releases/{tag}`: title, notes, draft,
    prerelease.
  - `DELETE /_api/v1/repos/{uid}/releases/{tag}`: the release and its files;
    the tag stays.
  - Edits and deletes take `If-Match` with the `ETag` read, and then apply
    only if the release is still that version.
  - `POST /_api/v1/repos/{uid}/releases/{tag}/assets?name=`: the request
    body is the file, up to 2 GiB, streamed to disk. A dry run sends no
    body; pass the file's size as `&size=` to have it checked against the
    2 GiB cap too (`gq release asset upload --dry-run` does).
  - `GET /_api/v1/repos/{uid}/releases/{tag}/assets/{name}`: the file,
    streamed.
  - `DELETE /_api/v1/repos/{uid}/releases/{tag}/assets/{name}`.
- `gq`, a command-line client of `/_api/v1` (new crate `gitquarry-cli`; the
  `gq` binary ships in the release tarballs and is not in the server image,
  and `cargo build --release -p gitquarry-cli` builds it): `gq auth`,
  `gq repo`, `gq code` (read and search without a clone, and `gq code commit`
  to commit local files to a branch), `gq mr`, `gq release` (assets streamed
  both ways), `gq token add-repo`
  (names the repos the token created in its own scope), `gq token audit`
  (what the token did), `gq token renew` and `gq token revoke` (this token
  or another by uid; revoking asks first), `gq token list` / `view`,
  `gq user` and `gq group` (users, groups and their members) and `gq api` for
  any endpoint, and `gq completion <shell>` for shell completions. Every command takes `--json` (one JSON document on stdout),
  lists take `--limit`, `--cursor` and `--all`, writes take `--dry-run` and
  `--idempotency-key`, merging and deleting ask first or need `--yes`, and
  the exit code says what failed (3 auth, 4 not found, 5 conflict, 6 rate
  limited, 7 network, 8 server). The token comes from `GQ_TOKEN` or from
  `gq auth login --with-token` (stdin), stored 0600 in
  `~/.config/gq/hosts.toml`; see docs/cli.md.
- Repo visibility `unlisted`: anyone with the URL reads and clones the
  repo without signing in, but it is left out of the index, search,
  profiles, group pages and federation, and every page carries `noindex`.
  It is not a secret: a repo path can be guessed.
- Backups: the "also put git, LFS and releases in the snapshot" setting
  (`backup_snapshot_blobs`, off by default; `gitquarry backup
  --snapshot-blobs` for one run) makes each snapshot self-contained, at the
  cost of a full extra copy per kept snapshot. Package metadata and blobs
  are part of backups.
- Repo webhooks: push, issue, merge request (opened, updated, merged,
  closed, reopened), new commits on a merge request, merge request comment
  and merge request review events,
  each naming who acted where known, signed with HMAC SHA-256 over the
  send time and the body (docs/webhooks.md shows how to refuse replays), 6 attempts in all (the first send, then retries after 10 s, 1 min, 10 min, 1 h and 6 h), disabled after 20
  failed deliveries, with a deliveries page and redelivery in the repo
  settings (Maintainers can manage them). Only public `https://`
  destinations unless `[webhooks]` in `gitquarry.toml` allows more.
  Merge request events carry the source branch head (`head_sha`) and, once
  merged, the merge commit (`merge_commit_sha`). New commits on the source
  branch of an open merge request (a push from the repo or a fork, an API
  commit, or a merge into that branch) send `updated` as its own event,
  `merge_request_updated`, which a webhook subscribes to separately. A merge
  in GitQuarry also sends a `push` event for its target branch. Releases,
  issue comments, draft/ready toggles and the deletion of a source branch
  send nothing, and a merge request merged on the remote of an external
  mirror sends `merged` with no `sender`.
- Issue workflow states per repo (Open/Closed by default), shown and
  changed from the issue page, and board columns bound to a state with an
  advisory WIP limit; columns can be renamed and reordered.
- Issue parent, blocks/blocked-by and estimate; "mentioned in" lists on
  issues and merge requests.
- Issue priority and kind per repo, with filters and a priority sort.
- The issue list filters by label, assignee, milestone, author, priority
  and kind, sorts, pages (25 per page) and bulk-changes labels, assignee
  and milestone.
- Milestones flag overdue ones, sort by due date and render descriptions
  as Markdown.
- Issue webhooks and events report reopened issues.
- External mirrors: tag filter, tag moves, deletion propagation (off,
  confirm or automatic, with a per-run cap and a stop when the remote looks
  empty), restore of deleted or overwritten refs, a side-by-side view of
  diverged refs with a "force one side", automatic conflict levels and a
  sync priority. CLI: `gitquarry mirror deletions|restore|diff|force`.
- Secrets (passphrase, internal tokens, S3 keys) can come from
  `env:NAME` or `file:/path` instead of the config text.
- `gitquarry config check` validates the configuration without starting.
- `internal_token_previous` and `gitquarry rotate internal-token` rotate
  the server-module token without downtime.
- `gitquarry fsck --archived-credentials` finds (and with `--apply`
  removes) copies of deleted credentials kept by earlier versions.
- `GET /_readyz` readiness probe and `gitquarry healthcheck`, used by the
  image's `HEALTHCHECK`.
- `shutdown_grace_secs` and `shutdown_unready_secs` in `gitquarry.toml`,
  and `shutdown_grace_secs` in the module configs.
- The image ships the tracker, registry and federation binaries; the
  compose file starts tracker and registry together with core.
- Optional blue/green deploy tooling: a blue/green compose file and
  `scripts/deploy/` (release signature and provenance check, smoke test,
  deploy with health gate and rollback). Release verification fails until
  the owner's key is in `deploy/release-signers`.
- Blue/green deploys also cover the tracker and the package registry: list
  them in `RUNTIME_MODULES` in the deploy config, and each colour runs its
  own on its own release. Only one release of a module runs at a time, so
  during a deploy the old colour's issue, board, milestone and package pages
  are unavailable from the moment its modules stop until traffic moves to
  the new colour (git and the rest of the web UI keep serving); a failed
  deploy restarts them.
- `gitquarry migrate --contract` for migrations that must wait until the
  previous release is gone, and `gitquarry release-compat`, which reads a
  release's `compat:` line.

### Changed

- Personal access tokens created from now on expire after 90 days unless
  another lifetime is picked (30 days, a custom number of days, the instance
  maximum, or no expiry where the instance sets no maximum); before, a token
  left without an expiry never expired. Tokens that already exist keep the
  expiry they have, none included. The token form on `/_account/pat` offers
  the choice.
- An instance whose `gitquarry.toml` leaves out `[api]
  max_token_lifetime_days` now caps every new or renewed token at 365 days
  (and at its creation plus 365 days on renewal), and no longer lets a token
  be created without an expiry. Set `max_token_lifetime_days = 0` to keep
  tokens without a maximum. Existing tokens keep the expiry they have, none
  included.
- Visual refresh of the web UI: the top bar separates its items with
  spacing, "repos" is now "explore" (all repos) and "my repos" (yours), the
  instance settings link reads "admin" and shows only to administrators,
  tabs lose their `|` separators, the login is a centred card with a title
  and labelled fields, and error pages carry the status code, a title, a
  hint and a way out (a sign-in button on 401/403). The light theme uses a
  soft grey page and calmer text and links; both themes keep AA contrast.
  Buttons, inputs, selects and tabs share one height and radius per density
  (compact and airy stay distinct), and error pages keep the chosen theme
  and density.
  The users page shows each user as a card (actions in the header, access and
  account in two columns), the create forms (user, group, repo) use a two-column
  grid, and a profile has a side panel next to its repositories. Generated
  avatars drew blank; they render now. A merge request shows its labels,
  assignees and reviewers in a side panel with the edit form folded below the
  actions, the token form uses the same grid, and each repo-settings section
  sits in a card.
  The compact and airy densities stay distinct: compact keeps the repo list
  and sidebar language bar, airy the cards and header bar.
- Loopback calls between the server and its tracker, federation and
  artifacts processes now have a 2 s connect and a 15 s request timeout.
- The tracker caps what it stores and renders: issue and comment bodies
  (64 KiB), labels (32), assignees (16), milestone fields, board columns
  (16) and cards (200); at most 50 `#N`/`!N` mentions per text are linked, and
  bulk close/reopen takes at most 100 items.
- A mirror's credential is now shown nowhere after it is saved: the page
  says "token saved" instead of printing it once.
- Changing the scheme, host or port of an external or publish mirror's URL
  requires typing its token again; leaving it as stored, or retyping the
  same one, is refused.
- `gitquarry restore` without `--apply` now opens every object it would
  write and fails, naming them, if any does not open.
- New repos are always created as SHA-1 (`--object-format=sha1`), whatever
  `init.defaultObjectFormat` the server's git has; a repo already stored as
  SHA-256 stays SHA-256.
- The issue list, boards and relations read issues in bounded batches and
  from a per-repo index instead of every issue at once.
- `.dockerignore` keeps `gitquarry*.toml` configs (passphrase, S3 keys)
  out of image builds.
- Release builds (the image and the binaries) use thin LTO with one codegen
  unit and drop debug info but keep symbols, so a panic backtrace still names
  its functions. Integer overflow checks stay on in release builds: an
  overflow fails the request that hit it instead of wrapping silently.

### Fixed

- Backup snapshots and `restore` failed for stream-sealed objects (LFS,
  packs, release files, package blobs); they are now re-sealed in the
  envelope they were written in.
- `restore --repo` authenticates each replica object before writing it, and
  a snapshot restore keeps a repo's live `refs.json` if one of its packs
  fails. Restoring into a bucket with no data key is refused before
  anything is written.
- A backup no longer carries `/_api/v1` idempotency records.
- Boards and milestones answer 404, not 403, to outsiders; bulk
  close/reopen of issues, milestones and merge requests no longer fails
  with 422 on a real selection.
- A push that deletes the branch HEAD points to is refused instead of
  leaving the repo without its default branch.
- Deleting a release also deleted the releases of nested tags (deleting `v1`
  removed `v1/rc1`). This lost data in every earlier version. Only the
  deleted tag's own objects are removed now. To check for past damage,
  search the audit page (`/_audit`) for `release.delete` entries whose repo
  has sibling tags `<tag>/...`; only a backup snapshot recovers a release.
- A mirror's sync errors, logs and publish-mirror output no longer carry its
  token, and a mistyped mirror URL is no longer quoted back in the error.
- An external mirror of a SHA-256 repo against a SHA-1 target (or the
  reverse) stops with a clear error beside its badge instead of failing in
  git; see "Object format" in docs/object-format.md for rebuilding a repo as SHA-1.
- A refused API token creation or revocation on `/_account/pat` is shown as
  an error, not as a success.
- Under many simultaneous publishes the registry retries a contended record
  for up to 60 s (it used to give up after 64 attempts, about 2.5 s) before
  answering `busy`.
- An unknown path on the registry answers a JSON `not_found` with a hint
  (a scoped npm name must be written `@scope%2Fname`) instead of an empty 404.
- Milestone counts no longer drift under concurrent issue changes.
- Federation fine-grained tokens now work as git credentials.
- A mirror listing no longer breaks on the records a mirror keeps.
- A dropped request no longer leaves a git process behind, and a push no
  longer runs a half-written pre-receive hook.
- The owner link of a subgroup repo goes to the group page.

### Security

- Personal access token lifetimes are capped and a renewal can't outlive the
  cap (see Changed and Added).
- An API token can add to its own scope only a repo it created or forked
  itself: any other repo, even one its owner could grant, answers as a repo
  that doesn't exist. A token confined to some paths of a repo can't fork
  it, change its settings or open a merge request from it, since each spans
  the whole repo.
- The audit log's `repo.set_conf` entry records the visibility (old and new
  when it changes) and whether the description changed, from the web UI and
  the API alike, so a repo made public shows up in it.
- Core's git fetch from a federation peer and the remote pull-request tab
  now refuse peers at internal addresses, follow no redirects and connect to
  the checked addresses. A peer on a private network needs
  `allow_insecure_peers = true` under `[federation]` in `gitquarry.toml`
  (default false; a lab only).
- Login is throttled per user even under parallel requests (about six
  attempts a minute, the rest refused without hashing), per client (30
  failures a minute) and with at most four password hashes at a time. Behind
  a proxy without `trust_forwarded_for` every client shares one address, so
  30 failures from anyone pause password logins for everyone for that minute.
- An account with two-factor authentication can't use its password over
  git-HTTP (see Breaking).
- Web sessions are bound to the account's uid: a cookie of a deleted user
  doesn't open a new account with the same name (every session ends on deploy;
  see Breaking).
- A refused write on a private repo you can't see answers 404, as a missing
  repo does, and the preference toggles need the CSRF token when signed in.
- A `//` or `%2F` in the repo part of a mutation URL can no longer redirect
  off the site.
- Compare, merge request diffs and blame stop at a size cap and say so;
  gzip-encoded git requests are decoded in small steps under a total cap;
  LFS uploads and concurrent downloads are capped (see Breaking).
- The assets of a draft release download only for Developers and above.
- External mirrors: a URL with `\` or an odd host is refused, merge-request
  sync honours the host allowlist, and a sync fetches once under a byte
  budget and a ref cap (`http://` hosts and push-only mirrors: see
  Breaking). Imported `merged_by` names are prefixed like other imported
  authors.
- The `internal_bind` of the module sections must be loopback (see Breaking).
- The Docker compose files publish the web port on 127.0.0.1 only (see
  Breaking), mount `gitquarry.toml` read-only, and the image no longer runs as
  root.
- Released binaries, in the image and the tarballs, are position-independent
  with full RELRO and a non-executable stack, checked on every release
  (`scripts/check-hardening.sh`). `docker-compose.hub.yml` has an opt-in
  hardening block (no new privileges, no capabilities, a pids limit).
- The release workflow pins every action by commit SHA and keeps the Docker
  Hub token in a `docker` environment that only the publishing jobs, on a tag
  push, can read; a manual dry run reads no secret. Each image is scanned for
  known vulnerabilities (informational, in the Security tab).
- Updated crates with security advisories (rustls-webpki, serde_json, url,
  pulldown-cmark, zstd, tokio, zip); `cargo audit` is clean, with the
  advisories that can't be reached listed in `.cargo/audit.toml`.
- The federation proxy (and the new package proxy) could be walked out of its prefix
  with a backslash or an encoded dot segment in the URL, reaching internal
  routes with the internal token. Every path segment is now checked.
- A peer can't be named `.` or `..`, which let its mirrors land outside
  the remote-mirror directory.
- Restoring a backup authenticates the objects it copies (see Fixed).
- An external mirror's token is never sent to another host, shown or logged
  (see Changed and Fixed).
- The pre-receive hook no longer sends bucket paths or internal errors to
  the pushing client; they go to `<GIT_DIR>/gitquarry-hook.log` in the
  mirror directory, which has no rotation yet.
- `/_api/instance` no longer publishes the bucket label (the local bucket's
  absolute path or the S3 bucket name): its `name` is the host of
  `own_web_base_url`, or `gitquarry`. The federation gossip self-announce
  still sends the label to linked peers.
- Outbound TLS, OIDC included, runs on rustls with aws-lc-rs and offers
  X25519MLKEM768 first, keeping classical groups for servers without it.
- Registry quotas, versions, sizes and transfers are bounded (see Added).
- API and git tokens are separate kinds (see Breaking).
- Gossip auto-linking only counts a candidate as vouched for by a linked
  peer when that peer's own list, fetched by this instance, includes it;
  an anonymous announce can no longer claim to speak for linked peers.
- Webhook destinations are checked against private, loopback and cloud
  metadata addresses at save and before each send, with the address pinned
  and no redirects.
- Federation sends no peer credential over plain `http://`, follows no
  redirect from a peer, never dials an internal address a gossiped or
  stored peer points at, and stops reading a peer's answer past 8 MiB.
- Deleting a user, token, peer credential, mirror or webhook also removes
  the archived copy the bucket kept of it.
- git and gpg children no longer see the server's environment (where
  `env:` secrets live), and mirror fetches can't switch git to another
  transport.
- Config files that others can write and that hold secrets are refused (see Breaking).
- Deleting a user revokes their federation tokens first, so a new account
  given the same name doesn't inherit them; with federation configured,
  the delete waits until federation can be reached.
- A `/_api/v1` write refused with a `4xx` no longer leaves an `Idempotency-Key`
  record behind, so failing requests under fresh keys can't fill the bucket;
  the same key can be retried once the request is fixed.
- `gq` prints control characters from server text (commit subjects, titles,
  search lines) as visible escapes such as `\x1b` in human output, so a
  planted terminal sequence no longer acts on your terminal. `--json` output
  is unchanged.

## [0.6.1] — 2026-11-06

### Added

- Publish mirrors. A repo's settings gain a "publish mirrors" section to
  publish a private repo, filtered, to a public remote: by include/exclude
  patterns (plus a `.gitquarry/publish.toml` in the repo that can only
  exclude more), with a dry-run preview, a secret scan, an identity map,
  an optional SPDX check and a "publish now" button. Enabled mirrors also
  run on the periodic sweep.
- Two publish modes: snapshot (one commit per publish with the filtered
  tree, no private history) and history (the whole history rewritten
  deterministically, tags included). A change that alters what a history
  publish outputs needs a confirmed epoch bump on save.
- `gitquarry publish-gc` deletes the data of publish epochs abandoned longer
  than a grace period (30 days by default); `gitquarry
  publish-inverse-backfill` rebuilds the public-to-private commit index for
  epochs published before it existed. Both only list unless given `--apply`.
- `gitquarry publish-inbound-dry-run` says whether a public pull request of a
  history publish mirror could be turned into private commits, and which
  rule refuses it if not, without writing anything. Mirrors take an optional
  read-only `inbound_token` for it.
- `gitquarry restore --repo UID` brings back a single repo, for instance one
  purged by mistake, from the backup replica and a snapshot. Run
  `gitquarry backfill-repo-index --apply` afterwards.
- A merge-request review made on an earlier head of the source branch is
  marked as outdated.

### Changed

- Publish mirror data is included in backups and left out of forks and
  copies of a repo.

### Fixed

- Reading a merge-request thread fails with an error when an entry can't be
  opened, instead of showing a shorter thread.
- Forking into a namespace answers with a server error, not a "bad
  namespace" message, when the storage lookup itself fails.

### Security

- Merge-request approvals are tied to the commit the reviewer saw: pushing
  to the source branch withdraws them, and a review of a head that has
  already moved is refused. Approvals recorded before this version no
  longer count, so reviewers need to approve again; a request for changes
  still blocks as before.
- Publish mirror credentials never reach forks or copies of a repo.

## [0.6.0] — 2026-10-15

### Breaking

- The Azure Blob Storage and Google Cloud Storage drivers are gone:
  `driver = "azure"` or `"gcs"` in `gitquarry.toml` no longer loads. Move
  such a bucket to S3, R2 or the local driver with v0.5.1 before upgrading.
- s3db's write spool no longer lives in `./local` under whatever directory a
  process happened to start in: by default each bucket gets its own
  directory under the user's data dir (`~/.local/share/gitquarry/<bucket>`
  on Linux), and a relative `resilience.local_dir` resolves against the
  directory holding `gitquarry.toml`. To keep writes still pending in the
  old place, point `local_dir` at it.
- A filesystem (`path:`) backup destination still in the old `files` format
  must be converted with `s3db-local-migrate <dir>` before the next backup.
- Release assets are stored under a new name per upload. Assets uploaded
  before keep working, but an older version can't serve the ones uploaded by
  this one, so don't roll back once you've added assets.
- Federation: a sister handshake is now verified by calling the other
  instance back at the address registered for it. Both instances need this
  version and `own_web_base_url`/`own_git_base_url` set in
  `gitquarry-federation.toml`. Sisters already confirmed keep working.

### Added

- Passkeys. Register them from `/_account/security` — a physical security
  key, or this device, a password manager or wallet, or a phone — and sign
  in with one alone from `/_login`, or use one instead of the TOTP code.
  They turn on once the instance's public URL is set in
  `/_settings/network`.
- Federation is back as an optional module: a separate
  `gitquarry-federation` process for peer discovery, browsing and forking
  repos from other instances, cross-instance merge requests and
  fine-grained tokens, enabled with a `[federation]` section in
  `gitquarry.toml`.
- External mirrors can sync only the branches matching a list of glob
  patterns. Tags always sync.
- `gitquarry repack --max-pack-size` caps each output pack, 1 GiB by default.
- `gitquarry serve --mirrors-large-repo-threshold` (also an instance
  setting, default 1G): local mirrors at least that large are never evicted
  for age, only for the total size cap.
- Writes that hooks and CLI commands leave spooled are replayed by the
  server at startup and every minute; stale storage transactions are swept
  every 10 minutes instead of only at startup.
- "Sign out everywhere" on `/_account/security` ends every web session of
  your account, the current one included.

### Changed

- The first-run setup wizard lives at `/_setup`; `/` redirects there.
- Pushes, merges and mirror pulls to any branch count as repo activity, not
  only those to the default branch.
- Clones and fetches over HTTP stream instead of being held in memory, and
  a push is written to disk (up to 16 GiB) before the repo is locked, so a
  slow upload no longer holds up everyone else on that repo.
- The server refuses to start when the instance settings in the bucket
  can't be read or decrypted, instead of quietly starting on defaults.
- The federation process logs like the main server (`RUST_LOG`, `info` by
  default).
- Release builds carry no debug info. The Docker build context leaves out
  `target/`, `.git/`, `.env` and `gitquarry.toml`: mount the config at run
  time.

### Fixed

- A per-repo permission granted from the admin user page now shows on the
  repo's permission grid, where it can be revoked. Grants made that way
  before this release are indexed by a migration that runs at startup.
- Merge request comments and reviews no longer show up as a phantom MR #0.
- Release actions validate the tag before using it.
- Logging in from a repo's settings returns you to those settings.
- `/_peers` needs the bootstrap token on an instance with no login method
  yet, like every other admin page.
- A data migration with nothing to do says so.
- The setup wizard loads its stylesheet and scripts, and works when re-run
  against an existing local bucket.
- HTTP clones and fetches from git clients that compress large requests
  (many refs) work.
- Malformed git or LFS requests over HTTP get a 400 or 413 instead of a 500.
- A file whose path ends like a git endpoint (say, one named `info/refs`)
  can be browsed instead of answering 404.
- The first step of an HTTP push no longer counts against the clone rate
  limit or triggers an external-mirror sync.
- Push webhooks and events fire for every push; they were often skipped.
- Pushing a tag first into an empty repo no longer makes it the repo's HEAD.
- Startup no longer wipes the refs of locally cached federation peer repos.
- LFS: two clients locking the same file at once can't both get the lock,
  listing locks by path works for files in subdirectories, and lock storage
  errors are reported instead of ignored. LFS objects uploaded right after a
  push are counted against the quota.
- Deleting or restoring a repo while it's being changed retries instead of
  leaving it half hidden.
- Release assets over 2 MiB upload.
- External mirrors: a branch deleted on both sides and later recreated syncs
  again. Only open merge requests between the repo's own branches are
  exported, and one the forge keeps rejecting is given up after 5 attempts.
  Imports no longer skip merge requests updated at the same instant as the
  last one, and a failed import is retried.
- Merging a merge request with conflicts shows an error instead of a page
  nested in the page.
- Bulk close/reopen of merge requests works.
- The appearance settings and personal access token forms submit again.
- Forking a repo from a federation peer works and checks the name like a
  local fork.
- Label colours show again.
- More of the UI follows the chosen language: the page's language tag, the
  peer fork form, the diff view toggle and several save confirmations.
- Federation: sister instances reach each other through the main server's
  port; your own ban echoed back by a sister stays yours, so unbanning still
  propagates; revoking a token says when it failed; the merge-request API
  reports server failures as such instead of as a bad token or a missing
  repo; the rate limiter no longer grows without bound.

### Security

- The setup wizard no longer prints stored secrets (storage secret key,
  passphrase) back into the page. A blank field keeps the stored value only
  for the same destination.
- Federation: a confirmed sister instance can't have its shared secret
  replaced, and gossip announcements are capped and checked before any
  address they name is contacted.
- The setup wizard at `/_setup` opens only through the link printed in the
  server log, which carries a one-time token that changes on every start.
  Before, whoever reached the port first could configure the instance and
  create the admin.
- Removing an SSH key or a passkey signs that account out of every web
  session.
- With a public URL starting `https://`, cookies always carry `Secure`, even
  when the reverse proxy doesn't send `X-Forwarded-Proto`.
- Admin forms on an instance with no login method yet are CSRF-protected by
  the bootstrap grant; they used to fail.
- With `trust_forwarded_for` on, the anonymous git rate limit keys on the
  last `X-Forwarded-For` entry, the one your proxy added, so a client can't
  pick its own bucket. Your proxy must append (or set) that header.
- Changing the permission of a repo's maintainer or owner needs the owner
  tier; a maintainer could demote an owner.
- Login and preference redirects refuse targets with control characters or
  whitespace, which could send you to another site.
- A crafted file name can't inject markup into the code view.
- A GPG key upload holding more than one key is refused; the extra key's
  signatures would have verified as the first one's.
- Authors of merge requests and comments imported from an external forge are
  shown as `host/login`, so a local user with the same name gets no rights
  over them.
- Federation: a sister can only lift bans it set here, and its ban lists are
  validated; a gossip candidate that changes address starts over; a
  cross-instance merge request needs read access to its source repo;
  proxied federation requests are capped at 2 MiB; the internal token is
  compared in constant time; `git://` peer URLs are refused.
- rustls 0.23.46 (RUSTSEC-2026-0346 to 0349). RUSTSEC-2023-0071 (RSA timing)
  is reviewed and accepted: RSA is only used to verify signatures here.

## [0.5.1] — 2026-09-08

### Added

- Syntax highlighting runs in the browser now, through a vendored
  `highlight.js`, in the blob view, every diff view and markdown fenced code
  blocks. It covers far more languages than the old server-side highlighter,
  and the blob view's `#L42` line permalinks come from the same pass.
- The side-by-side diff matches GitHub's split layout: each side has its own
  line numbers, the columns stay 50/50 whatever the content, and long lines
  wrap instead of forcing a horizontal scrollbar.
- `app.js`, `styler.js` and the highlighter scripts are served under
  content-hashed URLs, so a changed asset gets a new URL instead of a stale
  year-long cache.
- `default_bucket` in `gitquarry.toml` names the bucket the instance serves,
  so extra `[buckets.*]` sections can exist purely as backup destinations or
  mirror targets without every command needing `--bucket`.

### Changed

- Every form target carries the repo in its own URL (`/_merges/merge/{repo}`,
  `/_releases/edit/{repo}`, `/_tags/delete/{repo}`, …), and a stray `GET`
  sends the reader to that repo's page instead of a blank 405.
- A rejected action explains itself on the page it returns you to (the merge
  request, the releases list) instead of a bare error page. A merge request
  refused for a branch that isn't on the server offers the branches that
  are.
- The commit signature badge says only what this instance can stand behind:
  verified by a registered account's key, verified as built by this
  instance, or unverified. The grades taken from git's own check against the
  system keyring ("valid but untrusted", "invalid", "revoked") are gone —
  that keyring is never populated, so they claimed more than was checked.
- A commit whose diff runs past the page's ceiling renders the part that fits
  and links to the raw patch for the rest.

### Removed

- The server-side `syntect` highlighter.

### Fixed

- Creating a repo goes to the new repo's page instead of pasting that page's
  HTML into the form.

## [0.5.0] — 2026-08-23

### Breaking

- Building from source needs Rust 1.98 or newer.

### Added

- Groups have direct members with a role, replacing teams, and can nest as
  subgroups. A permission on a parent group reaches every subgroup and repo
  under it. Each group has its own page listing its repos, subgroups and
  members.
- Repos dashboard split into personal, group and granted-access sections.
- A repo can carry a free-text display name alongside its URL slug, shown
  wherever the repo is listed or titled. Existing repos get one backfilled
  the first time they are listed.
- Backups: replicate the whole bucket to another bucket at the same keys, or
  write a versioned snapshot of the configuration, with retention pruning on
  the destination. Scheduled from the `/_settings` backup section or run once
  with the new `gitquarry backup` / `gitquarry restore` commands.
- Bucket data migrations, applied automatically at startup or by hand with
  `gitquarry migrate`. The first one moves existing groups from teams to
  direct members.

### Changed

- Every error, warning and lifecycle message goes through structured
  logging on stderr, filtered by `RUST_LOG` (default `info`), for the server,
  the pre-receive hook and every maintenance command alike.

### Fixed

- A closed or merged merge request's title, description and labels can no
  longer be edited.
- A merge request form rejects a stale repo reference instead of acting on
  the wrong repo.
- Two repo cards on the same page no longer share the DOM id of their
  star/watch counters.
- Repo path segments reject unescaped URL characters instead of producing a
  broken link.
- The repos dashboard link moved out of the account dropdown to its own spot
  in the navigation.

## [0.4.5] — 2026-08-22

### Added

- Every real git push over ssh or HTTP is recorded in the audit log as
  `repo.push`, not only actions taken from the web UI.
- Repo index: a stats strip, a browse-by-topic sidebar, an ssh clone hint on
  each card, and a card/compact-table density toggle. A new-repo button next
  to the search form, a pickaxe logo and a groups link in the top bar.
- An instance-level source-code link, shown in the footer.
- Settings, account, admin and destructive actions (deletes, merge request
  close/merge) ask for confirmation and submit without a full page reload —
  `/_settings` included, which used to make F5 ask to resubmit.
- The home page's recent-activity rail describes push, release and merge
  request events, and repo cards show the last push time.

### Changed

- Repo settings sections and each `/_settings` section live behind a
  sidebar, every section with its own page.
- All UI text moved into the `gitquarry-i18n` crate.

### Fixed

- A merge landing on the default branch counts as a push for the last-push
  time, like a real push.
- A group's creator becomes its first owner, and a new group shows up
  immediately.
- The add-SSH-key form no longer corrupts the page on its error path.
- Several style fixes on the index page and buttons.
- The startup error for a failed cipher fetch says the fetch was already
  retried.

## [0.4.4] — 2026-08-22

### Added

- Per-account default language in `/_account/appearance`, alongside text
  size, theme and density.
- Repo settings split into one page per section with a sub-navigation,
  instead of 13 forms stacked on one page.

### Fixed

- A failed async form submit rolls back what it had optimistically
  repainted and shows a toast with the server's own error message.
- An error inside the success handler no longer rolls back a change the
  server had already applied.
- Two forms repainting the same part of the page can no longer race each
  other.
- A failed copy to the clipboard shows a toast.
- Error pages render in the visitor's language instead of the default one.

## [0.4.3] — 2026-08-21

### Security

- Responses send `Strict-Transport-Security` and a `Permissions-Policy`
  denying geolocation, camera, microphone, payment and USB.
- Git pack request bodies over HTTP are capped at 16 GiB.

### Performance

- Web responses are compressed (gzip, brotli, zstd).
- Static scripts are served with an `ETag` and a one-year cache.
- Storage requests go through s3db's resilient backend: concurrency caps,
  retry with backoff, a circuit breaker and a raw-bytes cache, tunable under
  `[buckets.<name>.resilience]` in `gitquarry.toml`.
- Fewer git subprocesses per repo summary page and per mirror sync; a mirror
  whose manifest hasn't changed skips the sync entirely.
- Highlighting and markdown rendering run off the async runtime.
- Recently used mirrors are re-synced in the background at startup.
- Visible-repo listing is cached for 10 seconds.
- `TCP_NODELAY` on the ssh listener.

## [0.4.2] — 2026-08-21

### Added

- The create-release form suggests the repo's tags that have no release
  yet.

### Fixed

- A merged merge request whose source branch still existed showed an empty
  diff, stat and commit list.

## [0.4.1] — 2026-08-21

### Changed

- s3db pinned to `v0.4.3`, whose `s3db-inspect` gains `rebind` to re-seal an
  object copied to a new key, and names chunk-sealed objects instead of
  reporting them as decrypt failures.

## [0.4.0] — 2026-08-21

### Breaking

- Pull requests are now merge requests everywhere: routes `/_pulls*` →
  `/_merges*`, audit actions `pull_request.*` → `merge_request.*`, storage
  `repos/<uid>/pulls/` → `repos/<uid>/merges/`.
- The bucket encryption envelope changed. A bucket whose
  `.conf/encryption.json` predates the wrapped data key needs
  `s3db-inspect … migrate-bootstrap --apply` once; old and new binaries cannot
  open each other's buckets.
- The repo name index changed encoding. Run
  `gitquarry backfill-repo-index --bucket <name> --apply` once, or existing
  repos won't resolve by name.

### Added

- `trust_forwarded_for` in `gitquarry.toml` (default off): behind a reverse
  proxy, the anonymous rate limit keys on the forwarded client address.

### Changed

- Repeated wrong passwords slow an account's logins down (doubling up to
  10 s) instead of locking it, so knowing a username isn't enough to lock its
  owner out.
- Enabling or disabling two-factor ends existing sessions, as changing the
  password already did.
- New password hashes use Argon2id at 64 MiB, t=3, p=1.

### Security

- Admin pages and repo settings were open on an instance with no login
  method yet. They now need a token printed at startup, exchanged once at
  `/_bootstrap`, which stops working once a login method exists.
- Release asset uploads check the session before reading the body.
- OIDC login requires `email_verified` and honours two-factor.
- Mirror tokens are no longer visible in `git`'s command line.
- `/_login_totp` requires a CSRF token.
- GPG signature checks reject expired, revoked and bad signatures that
  `gpg`'s exit status reported as fine.
- TOTP codes can't be replayed within their time window.
- HTTP git auth no longer reveals through timing whether a username exists.
- `/_metrics` no longer exposes the build version.
- Forge clients don't follow redirects.
- Download file names are sanitized in `Content-Disposition`.

## [0.3.0] — 2026-08-21

### Added

- External mirrors to GitHub, GitLab or Codeberg — push, pull or both — with
  per-ref status on the repo's settings tab. Only real fast-forwards sync; a
  divergence is reported and never forced, and a branch deleted on one side
  is not re-created from the other.
- What a mirror pulls in passes the same checks as a push: protected
  branches and tags, required signatures, the LFS ceiling and the owner's
  quota.
- Optional two-way merge request sync per mirror — title, description,
  state, merges and comments — without comments echoing between sides.
- An instance-wide host allowlist for mirror targets. The built-in forges
  are always allowed; self-hosted GitLab or Gitea hosts are added in the
  instance settings.
- Mirror configuration and manual syncs are recorded in the audit log.

### Changed

- Forks and template copies no longer inherit merge requests, LFS locks or
  mirrors.
- Configuring a mirror needs the owner tier instead of maintainer.
- Deleting a repo stops its outward mirroring.

### Security

- A fork carried away the original's mirror credential.

## [0.2.0] — 2026-08-20

### Added

- Merge commits built by the server are signed with a key the instance keeps
  for itself, shown as verified in a colour distinct from an account's own
  signature.
- Fast-forward merge, which creates no commit, so the author's own commits
  and signatures land. Greyed out once the branches diverge.
- A merge request that can't merge cleanly lists the conflicting files and
  the commands to resolve them on its own page.
- A footer with copyright, licence and running version, linking to
  `/_changelog` (the release notes for the running version) and `/_license`.
- An account can change its own primary email where OIDC isn't configured.

### Changed

- Account settings split into profile (avatar, emails), security (password,
  two-factor, recovery codes) and keys (SSH, GPG). Keys moved to the new
  `/_account/keys`.
- Account, instance and repo settings pages share one card layout with
  labelled fields.

## [0.1.1] — 2026-08-19

### Fixed

- The container image failed to build: `deploy/Dockerfile` still copied a
  directory that left with the optional CI module.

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
