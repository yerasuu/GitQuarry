# Operations

Running the server, health endpoints, and upgrades and compatibility. For Docker see [docker.md](docker.md).

[Back to the README](../README.md)

```
gitquarry [--bucket NAME] [--web-bind 0.0.0.0:8080] [--ssh-bind 0.0.0.0:2222]
          [--mirrors-dir PATH] [--mirrors-max-age 3d] [--mirrors-max-size 5G]
          [--mirrors-large-repo-threshold 1G] [--shutdown-grace 120]
          [--shutdown-unready 5]
```

`--bucket` is optional when the config declares exactly one, or names a
`default_bucket`. The bare mirrors under `--mirrors-dir` are a cache: they are
evicted by age and total size, and rebuilt from the bucket on the next
request. Mirrors at least `--mirrors-large-repo-threshold` in size are never
evicted for age, only for the total size cap.

One server per mirrors dir: the server holds an `flock` on
`<mirrors-dir>/.instance.lock` while it runs, and a second one started on the
same directory exits with "another gitquarry instance is using the mirrors
directory". Two instances on one host (blue and green) each need their own
`--mirrors-dir`. The lock is released when the process exits, however it
exits; it is advisory, so it holds between gitquarry processes on one host
(containers sharing a volume included), not on NFS or across hosts.

Two servers on one bucket, as blue and green are for a while during a deploy,
don't repeat each other's periodic work. Before a scheduled backup, and before
syncing or publishing a repo's mirrors (in the background or before a clone),
a server takes a lease in the bucket: `.conf/leases/backup/WRITER-LEASE.json`
or `.conf/leases/mirror-sync/<uid>/WRITER-LEASE.json`. The other server finds
it and leaves that backup or that repo alone until its next check. Deleting
long-expired tokens takes `.conf/leases/expired-tokens/WRITER-LEASE.json` the
same way. The holder renews the lease every 40 seconds and deletes it when done; if it is killed,
the lease expires two minutes after its last renewal and the work is anybody's
again. A backup that was cut still waits its interval, as before. "Sync now"
and "publish now", a forced sync and its restore, on the web or by command,
wait up to 20 seconds for the other server and then ask to
try again. Expiry compares each server's clock with the time the holder wrote,
so servers sharing a bucket need clocks that agree to well within two minutes
(NTP). Leases are never backed up, and a manual backup (`gitquarry backup`, "run
now") takes none.

From the start of the unready phase below, a server starts no scheduled backup
and no mirror sync of its own: the one taking over does.

On SIGTERM or SIGINT the server drains instead of dropping everything:

1. Unready phase: `/_readyz` answers 503 `not ready: draining` at once, while
   both ports keep accepting and serving as before for `--shutdown-unready`
   seconds (`shutdown_unready_secs`; default 5, 0 to 300). A load balancer
   probing `/_readyz` takes the instance out of rotation in that window; a
   probe after step 2 would meet a refused connection instead of a 503.
   `0` skips the phase.
2. Both ports stop accepting; a new connection is refused.
3. Clones, fetches and pushes already running, and the work a push leaves
   behind (its audit entry, language and search index), get up to
   `--shutdown-grace` seconds to finish (`shutdown_grace_secs` in
   `gitquarry.toml`; default 120, 1 to 3600). The periodic work (mirror sync,
   backups, webhooks, cleanups) starts no new pass, and a pass still running
   30 s later is cut; the next start does it again. Progress is logged every
   10 s, with the tasks still running in `running`.
4. Whatever is still running then is cut: ssh clients read `server
   restarting, retry the operation`, HTTP connections are closed. The log
   says how many of each were cut, and names the tasks.

A second signal during the unready phase or the drain exits at once, with
status 1. A container's stop timeout must cover unready + grace + 5 s.

The `gitquarry-tracker`, `gitquarry-artifacts` and `gitquarry-federation`
binaries drain the same way on SIGTERM or SIGINT, with no unready phase and
no flag, only the top-level `shutdown_grace_secs` key of their own TOML (default
120, 1 to 3600, checked at startup). Their listener stops accepting at once, so
a new connection, a health probe included, is refused; requests and transfers
already open (an npm publish, a package download still streaming, a federation
call) get the grace to finish, federation's gossip and sister-reconcile ticks
start no new pass, and the process then exits 0 (whatever outlives the grace is cut and logged). A second
signal exits at once with status 1. Core's own loopback APIs for the modules
are not drained and stay up until core exits, so stop the modules after the
core, or give them the same stop timeout.

### Request log

The server logs one line per HTTP request, git and the APIs included, at
`debug`, so none by default. `RUST_LOG=info,webui::request=debug` turns them on:

```
DEBUG webui::request: request method=GET path="/alice/site/info/refs" status=200 elapsed_ms=12
```

`elapsed_ms` runs until the response starts, not until a long download ends. A
line without `status` is a client that left before the answer. The query, the
headers and the client's address are never in it, and a long run of letters
and digits in the path, which could be a token, shows as `[redacted]` (commit
hashes too). The calls between the server and its modules, and the setup
wizard, aren't logged.

### Health endpoints

Both are unauthenticated `GET`s with a plain-text body and no version in it.

| Path | Answers | Use it for |
| --- | --- | --- |
| `/_healthz` | always `200 ok` while the process serves HTTP | liveness: restart a hung process |
| `/_readyz` | `200 ok`, or `503 not ready: <reason>` | readiness: route traffic here, pass a deploy gate |

`/_readyz` checks, in this order, and reports the first failure:

| Reason | Fails when |
| --- | --- |
| `draining` | a shutdown signal arrived (the unready phase and the drain) |
| `ssh` | the ssh:// listener is not accepting |
| `bucket` | the bucket doesn't answer a read of `.conf/global.json` (or `.conf/data-version.json`) within 2 s |
| `cipher` | the bucket answers but this process's key doesn't open `.conf/global.json` |
| `data_version` | the bucket's reader floor is above this binary |
| `module:tracker`, `module:artifacts`, `module:federation` | a configured module's signed `/_internal/health` doesn't answer 200 within 2 s: down, wrong `internal_token` (401) or another wire version (409) |

A verdict is cached for 1 s, so a probe flood costs the bucket one read a
second; `draining` skips the cache. The detail of a failure (key, error,
module address) goes to the server log as a `not ready` warning with `reason`
and `detail` fields, once per change. The setup wizard serves no `/_readyz`,
so an instance pointed at a bucket nobody has set up never passes.

Core and each module also ask each other once as they start, for up to a minute
until the other answers, and log an error with `runs another wire protocol
version` when they come from releases that can't talk. Neither exits: every call
between them is refused until both run one release.

`gitquarry healthcheck [--url URL] [--timeout SECS]` is the same probe as a
command: it GETs `--url` (default `http://127.0.0.1:8080/_readyz`; the web
bind lives in the bucket, so another port needs `--url`), waits up to
`--timeout` seconds (default 5, 1 to 300), exits 0 on a 200 and 1 on anything
else, and prints one line to stderr that never repeats the URL. It needs no
curl, config, bucket or passphrase.

Behind Traefik, health-check each service on `/_readyz` with an interval
shorter than the unready phase; the blue/green compose file has the labels.

| Command | What it does |
| --- | --- |
| `gitquarry init [--bucket NAME]` | Create the bucket's data key, sealed with the config's `passphrase`, as the setup wizard does. Leaves a bucket that has one as it is |
| `gitquarry admin create NAME [--email EMAIL] [--pubkey KEY \| --pubkey-file FILE] [--password-file FILE] [--bucket NAME]` | Create an instance admin, who with a public ssh key can push at once. The password is asked for twice on a terminal, or read from FILE or stdin, never an argument. Refuses a name that is taken, by a repo or namespace too, and an email or key another account has. Audited as `user.add_user` by `operator` |
| `gitquarry token create --user NAME --label TEXT [--repo OWNER/NAME:PERMISSION]... [--group NAMESPACE:PERMISSION]... [--permission RESOURCE:LEVEL]... [--use USE] [--path OWNER/NAME:PATH]... [--create-in NAMESPACE]... [--add-created] [--packages-in NAMESPACE]... [--packages-anywhere] [--groups-in GROUP]... [--groups-anywhere] [--expires-days N \| --no-expiry] (--out FILE \| --copy \| --show)` | Create an access token for an account, with the rules of `/_account/pat`: an API token if it has a `--permission`, a git token if not; `--use` fills in the permissions of a usual one. The token is given out [only this once](#where-a-command-puts-a-secret). `gitquarry token --help` lists the [permissions](api.md#what-a-token-may-do) and uses, with an example of each. A `packages:*` permission needs `--packages-in` or `--packages-anywhere`, and a `groups:*` one `--groups-in` or `--groups-anywhere`. Refused for an account that already has [100 tokens](api.md#how-many) |
| `gitquarry token edit UID --user NAME [--label TEXT] [--repo OWNER/NAME:PERMISSION]... [--group NAMESPACE:PERMISSION]... [--add-group NAMESPACE:PERMISSION]... [--permission RESOURCE:LEVEL]... [--remove-permission RESOURCE:LEVEL]... [--path OWNER/NAME:PATH]... [--whole-repo OWNER/NAME]... [--create-in NAMESPACE]... [--add-created] [--packages-in NAMESPACE]... [--packages-anywhere] [--groups-in GROUP]... [--groups-anywhere] [--expires-days N \| --no-expiry] [--yes]` | Change an account's access token and keep its secret. What isn't given stays; `--repo`, `--group` and `--permission` replace the whole list, `--path` a repo's own paths, and `--remove-permission` takes a resource off, both its levels. An edit that gives the token more is only printed, unless `--yes` is there. Audited as `pat.edit` |
| `gitquarry token renew UID --user NAME [--expires-days N]` | Renew an account's access token within its [limits](api.md#lifetime): never past its maximum, nor the date an earlier edit cut it to, never once expired, and not the `admin_*` token of somebody who isn't an instance admin any more. Audited as `pat.renew` |
| `gitquarry token list --user NAME` / `token revoke UID --user NAME` | An account's access tokens (never their secrets): permissions, repos, where each creates repos (`any`, `own` or the namespaces), which packages and groups it reaches (`own` or the namespaces) and the groups and namespaces whose repos it covers; or revoke one. Expired ones stay in the list for 90 days, and then the server deletes them (checked at startup and every 6 hours) and audits each as `pat.expire` |
| `gitquarry federation peer list\|add\|remove\|access\|rate-limit\|ban\|unban ...`, `sister request\|end NAME`, `token create\|list\|revoke ...` | What `/_peers` and `/_account/tokens` do; `token create` needs [`--out`, `--copy` or `--show`](#where-a-command-puts-a-secret); `gitquarry federation --help` has the arguments, and [federation-concept.md](federation-concept.md) the meaning |
| `gitquarry settings show\|footer\|network\|mirrors-cache\|external-mirrors\|oidc\|backup ...` | Show or change what `/_settings` does. Only what is given changes, `''` clears a value, and the OIDC client secret comes from a terminal, stdin or a file. Audited as `settings.<section>` with the names of the fields given |
| `gitquarry user list\|show\|password\|ssh-key\|gpg-key\|passkey\|2fa\|sessions\|email\|admin\|moderator\|quota\|permission ...` | Manage an account that exists, as `/_users` and the account's own pages do: `gitquarry user --help` has the arguments. `2fa start`, `2fa confirm` and `2fa recovery-codes` need [`--out`, `--copy` or `--show`](#where-a-command-puts-a-secret). A passkey is made by a browser, so it can only be listed and removed. `admin set NAME off` also [revokes](api.md#lifetime) their tokens with any `admin_*` permission or that create repos in any namespace (`repo:admin` included); `admin set NAME on` takes the creation of repos off their older `repo:admin` tokens and keeps the rest. Run either again if it says that some are left. `sessions revoke --all` ends the web sessions of every account: do it [when a replica takes over](#a-replica-that-takes-over) |
| `gitquarry user vouch NAME [--since DATE] [--apply]` / `user vouch --all [--apply --plan-digest DIGEST]` / `user unvouch NAME [--apply]` | Give your word for since when an account from before 0.9.0 has had its name, so that what it wrote since counts as its own again, or take it back. See [Accounts from before 0.9.0](#accounts-from-before-090) |
| `gitquarry repo create\|show\|set\|permission\|move ...` | Create a repo, also from a template, and change any setting of its settings tab: `gitquarry repo --help` lists them. `repo move` to the name a repo already has gives it to whoever has that namespace now: for a repo left by a deleted account or group, or with no owner on record |
| `gitquarry webhook list\|add\|edit\|rotate-secret\|remove\|deliveries\|redeliver OWNER/NAME ...` | A repo's webhooks. `add` and `rotate-secret` take `--secret-file`, or generate a secret and need [`--out`, `--copy` or `--show`](#where-a-command-puts-a-secret); a URL that holds a credential can come from `--url-file` |
| `gitquarry mirror list\|show\|add\|edit\|sync\|delete\|forced\|restore-forced --repo OWNER/NAME ...` | A repo's external mirrors, and what a forced sync overwrote. The forge's token comes from a terminal, stdin or `--token-file` and is never shown |
| `gitquarry publish-mirror list\|show\|add\|edit\|preview\|publish\|delete --repo OWNER/NAME ...` | A repo's publish mirrors; `preview` says what a publish would push and which checks would stop it |
| `gitquarry fsck [--apply]` | Report (or remove) objects gitquarry never wrote inside a repo prefix. Also lists the names a move left claimed (they open nothing, but stay taken), which `--apply` releases (leaving the redirect a move leaves) unless the repo's current name doesn't lead to it, the redirects whose repo was purged or whose name was taken, which `--apply` removes except on a backup's replica (exit 1 there), the secrets shared with a sister instance that is unlinked or no sister any more, which `--apply` deletes with the same exception and never if they don't decrypt, the accounts whose stored GPG key is a private one, by fingerprint, which `--apply` [removes](#private-gpg-keys-in-accounts) with the same exception, and, without touching them, the repos with no `config.json` and the [permissions a team may have been given by mistake](#permissions-given-to-a-team-by-mistake). Also lists the users and groups whose name, emails or SSH keys are no longer reserved for them, which `--apply` reserves again except on a replica; one that two accounts have, or a repo took as its name, is only reported, and no email or key is reserved while a user's record can't be read. Also lists the avatar images that no user has in use, which `--apply` deletes, except on a replica and never while the user's record can't be read: those of users that don't exist, which versions up to 0.7 left behind when they deleted a user, and those that a user replaced or removed and the bucket kept. Also lists the bytes of release assets that neither a release nor its trash lists. Deleting them takes two runs with `--apply`: the first notes them (`.conf/unlisted-assets/`), and one at least 24 hours later deletes those still in no release, so an upload under way is left alone; not on a replica, nor in a repo with a release or trash record that can't be read. Also lists the index entries of access and federation tokens that no longer exist, which open nothing and `--apply` deletes, except on a replica and never one of a token that exists or is being created; don't run it with `--apply` while a backup is being restored into the bucket, which brings the entries back before their tokens |
| `gitquarry fsck --git [--repo NAME] [--tmp-dir PATH] [--timeout SECS]` | Check that every object a repo's refs reach is in the bucket's packs (`git fsck --connectivity-only` on a temporary copy rebuilt from the bucket), for one repo or all, and that git can write every ref (a branch that is not a commit is in no clone). Report only; exit 1 if a repo fails or can't be rebuilt. Each repo is downloaded whole under `--tmp-dir` (default the system temp dir, often a tmpfs; there is no free-space pre-check, so size it for the largest repo) and git is killed after `--timeout` seconds (default 900). It can run beside the server: a repo that looks broken but changed during its check (a push, a repack) is checked again, up to three times |
| `gitquarry fsck --archived-credentials [--apply]` | Count, per collection, the sealed copies the storage archived of deleted users, personal and federation access tokens, peer credentials, external or publish mirrors and webhooks (counts only, never contents), and the records of when one was archived that an interrupted purge left without their copy, which hold no secret. `--apply` forgets them and counts again; exit 0 none left, 1 a copy is left or the bucket failed. Without `--apply` nothing changes |
| `gitquarry fsck --revoked-token-copies [--apply]` | List, per token, the sealed copies the storage archived of the index entries of personal and federation access tokens revoked by earlier versions, see [Old copies in the bucket](secret-rotation.md#old-copies-in-the-bucket). `--apply` deletes them, notes it in the audit log (`pat.purge_copies`) and looks again; exit 0 none left, 1 one is left or the bucket failed. Never those of a token that exists, nor what it can't tell whose it is, which it lists. `--apply` is refused on a backup's replica (`.conf/replica.json`). Safe beside a running server. Without `--apply` nothing changes |
| `gitquarry fsck --unfinished-repos [--apply]` | List what forks and other repo creations left under `repos/<uid>/` when the server was killed half-way (objects with neither `refs.json` nor `config.json`). Deleting takes two runs with `--apply`: the first notes what is there (`.conf/unfinished-creations/`), and one at least 24 hours later deletes it if nothing changed since; any change starts the wait again, so a copy under way in another instance is left alone. A repo that lost its `refs.json` is listed and never deleted, and so is what holds issues, a board, milestones or release trash. `--apply` is refused on a backup's replica (`.conf/replica.json`). Without `--apply` nothing is written. Exit 1 if one couldn't be noted or deleted |
| `gitquarry fsck --inherited-data` | List the forks and template copies that hold draft releases, release trash or issues, board and milestones of the repo they were copied from, and how sure each finding is, see [Data a copy inherited](#data-a-copy-inherited). Report only; exit 0 with or without findings, 1 if something couldn't be read |
| `gitquarry repack <repo> [--max-pack-size BYTES] [--apply]` | Consolidate a repo's accumulated packs into as few as fit under the cap (1 GiB by default); `--apply` also deletes any `.idx` whose `.pack` is gone, which `gitquarry fsck` lists; keeps the objects of refs an external mirror deleted that can still be restored. Safe beside a running server of this version or later: a push or merge in progress notices and uploads again. Stop a server up to 0.7.0 first, it can lose that push. `[maintenance] repack_at_packs` makes the server do it by itself ([configuration.md](configuration.md)) |
| `gitquarry repos list\|archive\|unarchive\|delete\|restore\|move NAMESPACE [--drop-grants]\|visibility VALUE\|grant USER PERMISSION\|revoke USER\|purge\|reconcile-usage [SELECTORS] [--apply --plan-digest HEX] [--json]` | Bulk repo management, see [Bulk repo management](#bulk-repo-management) |
| `gitquarry mirror deletions --repo OWNER/NAME [--mirror ID]` | List each external mirror's queued deletions and the records of those it applied (`restorable`, `restored`, `expired`, or `former-remote`: made on a forge the mirror no longer points at) |
| `gitquarry mirror approve\|cancel --repo OWNER/NAME --mirror ID --side local\|remote --expect VALUE (--ref REF \| --release TAG [--asset NAME])` | Approve or discard one queued deletion, as the mirrors tab does; `--expect` is the sha or value `mirror deletions` shows. See [mirror-releases.md](mirror-releases.md) |
| `gitquarry mirror releases-trash list\|restore\|purge --repo OWNER/NAME ...` | List, restore and purge the releases and assets a mirror or user deleted; a mirror's sync also purges its own after 30 days unless set otherwise. Details in [mirror-releases.md](mirror-releases.md) |
| `gitquarry mirror restore --repo OWNER/NAME --mirror ID --ref REF --side local\|remote [--expect SHA] [--as REF] [--apply]` | Recreate a branch or tag a mirror deleted, or whose commits it kept because the forge rewrote them, at its recorded sha, on the side of the record (the newest one, or the one at the `--expect` sha that `mirror deletions` lists); never over a ref that exists again. `--as` restores it under another full ref name, a branch as a branch and a tag as a tag, and leaves the ref that has its name now as it is. Without `--apply` it only says what it would do |
| `gitquarry mirror diff --repo OWNER/NAME --mirror ID --ref REF [--file PATH] [--local-offset N] [--remote-offset N]` | Show how a diverged branch or tag differs between this repo and the mirror's remote: both shas, merge base, each side's own commits and changed files (same limits as the web view); `--file` shows that path's patch on each side. Read-only |
| `gitquarry mirror force --repo OWNER/NAME --mirror ID --ref REF --direction local\|remote [--apply --confirm-ref REF [--confirm-head]]` | Overwrite one side of a diverged ref. `--direction` names the side that is **overwritten**: `remote` = this repo wins (the remote's ref is replaced), `local` = the remote wins (this repo's ref is replaced). Without `--apply` only the preview (both shas, the commits the overwritten side loses). `--apply` needs `--confirm-ref` equal to `--ref`, plus `--confirm-head` for the default branch, and overwrites exactly the shas the same run's preview showed (refuses if a side moved). Protected refs are never forced; 10 forces per mirror per 24 h; the overwritten sha stays restorable; audited as `mirror.ref.force` by `operator`. Exit 0 done, 1 refused or failed |
| `gitquarry migrate [--apply]` | Report (or run) pending bucket data migrations; the server runs these itself at startup and leaves contract ones (below) |
| `gitquarry migrate --contract [--apply --previous-release-retired]` | Report (or run) the contract migrations, once no process of the previous release is left |
| `gitquarry config check [--config PATH]` | Validate the config without starting or writing anything: resolve every secret source and check file modes, open each bucket with its passphrase (one not initialised yet is reported, not created), validate `[federation]`, `[tracker]` and `[artifacts]` and hold the modules' own configs, when found, to the rules their binaries start with (one its binary would refuse is a `fail` if `gitquarry.toml` enables the module; a `warn` if it doesn't, or if the file or a secret in it is out of reach from here; a module's bucket isn't opened), and print the `[webhooks]` destination policy. One `ok`/`warn`/`fail` line per check, secret sources by kind only (`literal`, `env:NAME`, `file:PATH`); exit 0 nothing failed, 1 a check failed, 2 bad arguments. The deploy script's config gate |
| `gitquarry rotate internal-token --out FILE` | Write a new 256-bit module `internal_token` (URL-safe base64) to FILE, created 0600 and never overwritten, and print the three phases that roll it out with `internal_token_previous` ([secret-rotation.md](secret-rotation.md)). Never prints the token or edits a config; exit 0 written, 1 not written, 2 bad arguments |
| `gitquarry release-compat <tag-changelog/vX.Y.Z.md>` | Print `rolling` or `stop-the-world` as a release declares it; exit 0 valid, 1 invalid, 2 unreadable |
| `gitquarry backup [--dest DEST] [--minimal \| --with-derived] [--snapshot-blobs] [--raise-replica-floor]` | Replicate the bucket and snapshot its config to the backup destination. Refused if it would shut an older release out of the replica there, unless `--raise-replica-floor` is given ([Upgrades and compatibility](#upgrades-and-compatibility)) |
| `gitquarry restore --list` / `restore <snapshot-id> [--apply [--overwrite-refs \| --keep-refs]]` | List snapshots, or write one back over the live data. If the snapshot holds git data, `--apply` is refused, with nothing written, while the branches, tags or default branch of any live repo aren't the snapshot's, and lists those repos; `--overwrite-refs` restores all the same and undoes what was pushed, moved or deleted since, and `--keep-refs` leaves the git data of those repos as it is and restores everything else. An issue that is confidential now stays so, a repo or a federation peer isn't more open than it is now, and a publish mirror doesn't publish more. Nothing revoked or deleted since comes back: accounts, credentials, roles |
| `gitquarry restore --repo UID [<snapshot-id>] [--apply [--overwrite-refs]]` | Bring one repo back from the replica and a snapshot. `--apply` is refused, with nothing written, if the live repo's branches, tags or default branch aren't the backup's; `--overwrite-refs` restores all the same and undoes what was pushed, moved or deleted since. An issue that is confidential now stays so, the repo isn't more open than it is now, and its publish mirrors don't publish more |
| `gitquarry recreate-repo-config <uid> [--name NAMESPACE/NAME] [--apply]` | Give a repo whose `config.json` is missing (`gitquarry fsck` lists them by uid) a new one: private and with no owner. Refs, packs and the rest are not touched, unlike `restore --repo`, which also takes the refs back to the backup. Refuses a repo that has a config or doesn't exist (no `refs.json`). The name comes from the name index; `--name` is for a repo the index has no name for. Protected branches and tags, required reviewers, archived state, fork link and deletion mark of the lost config are gone: set them again. Grants of the repo itself live on users and groups, so accounts with one still reach the repo; the output lists them. Nobody reaches it for having its namespace, until `gitquarry repo move NAME NAME` gives it to them. Without `--apply` nothing is written; audited as `repo.recreate_config` |
| `gitquarry backfill-repo-index [--apply]` | One-time backfill for repos predating the owner/visibility indexes. Exit 1 if an entry could not be written (run it again) or a user's record can't be parsed, whose permissions then go unchecked. A record that can't be decrypted stops it before it writes |

### Where a command puts a secret

`token create`, `federation token create`, `webhook add` and `rotate-secret` (without `--secret-file`), `user 2fa
start`, `user 2fa confirm` and `user 2fa recovery-codes` make a secret that is given out once. Each needs exactly one
of these, and without one changes nothing, also when stdout is redirected:

| Flag | What happens |
| --- | --- |
| `--out FILE` | The secret is written to a new file, mode 0600, and stdout gets only the path. A file that exists, or a symlink, is refused |
| `--copy` | The secret goes to the clipboard through `wl-copy`, `xclip` or `xsel`, and stdout says `copied`. Without a clipboard that works, nothing is done. Trying it empties the clipboard |
| `--show` | The secret is printed on stdout. A script that captures it needs this |

If the secret can't be delivered, a new token or webhook is removed again and a webhook keeps its old secret. 2FA
secrets and recovery codes are made again by running `2fa start` or `2fa recovery-codes`.

Backups are configured at `/_settings/backup`, or with `gitquarry settings
backup`, and stored in the bucket's `.conf/global.json`, not in
`gitquarry.toml`. A run is a replica (every object
at its own key, immutable packs, LFS objects and release files copied once)
plus a snapshot under `.conf/backups/<id>/` that keeps the history of the
config set. Ticking "also put git, LFS and releases in the snapshot"
(`backup_snapshot_blobs`, off by default; `--snapshot-blobs` for one run) makes
each snapshot self-contained, at a real cost: every object is re-sealed under
its snapshot's own key, so no snapshot shares or skips a copy another one
already holds. Each run downloads, decrypts, re-encrypts and uploads every
selected blob again, and the destination holds one full copy of them per kept
snapshot, on top of the replica's; with the `self` destination that is in the
live bucket. Set "snapshots to keep" before turning it on: unset keeps every
snapshot. `restore <snapshot-id>` writes back whatever the snapshot holds
(`restore --list` shows its classes) and keeps a repo's live `refs.json` if
one of its packs fails. When that includes git data, `--apply` first compares
every repo's refs with the live ones and refuses, with nothing written, if any
differ; the dry run lists them, and `--overwrite-refs` puts them all back to the
snapshot's. `--keep-refs` restores the rest of the snapshot and leaves the
branches, tags, default branch and packs of the repos that differ exactly as
they are, so each keeps the packs its live refs need, and nothing deleted from
one comes back; it lists them. Their other data (config, merge requests, LFS
objects, releases) is restored like everyone else's, so a merge request or a
release may name a branch, tag or commit the repo no longer has. A repo that is
gone or whose live `refs.json` is damaged doesn't stop it. A repo pushed to
while the restore runs keeps its live refs and is
listed as a failure. Packs come back under new names, so a repack running at the
same time never deletes them; when the live refs already are the backup's, the
packs that are live and intact stay instead. The repo takes more space until its
next repack. `restore --repo` takes git, LFS and releases from the
replica even when the snapshot has them. An LFS object that is live and intact
stays as it is. LFS objects and release assets that the repo needs and that
neither the live bucket nor the replica holds are listed as a warning and don't
fail the restore; finding them rebuilds the repo in the temporary directory
(`TMPDIR`), which needs room for its packs. The repo's former names redirect to
it again, except the ones that another repo or a group has taken since; it lists
them. When no snapshot holds the repo they come from the replica, which keeps
what is deleted here. Each backup takes off it the redirects whose name another
repo or a group has at that moment, but one that ended and whose name was free
again before the next backup is indistinguishable from one the purge deleted: it
comes back too, and the command warns of it. Creating a repo under the name ends
it. A redirect of the backup that can't be read makes the command end with an
error, with the rest of the repo restored.

A restored repo never shows itself to anybody it is closed to now: of its visibility in the
backup and the one it has, the stricter stays (between `limited` and `unlisted`, which each hide
what the other shows, that is `private`). If its config is gone, as after a purge, the
replica's copy counts as the current one. If that config can't be read, the repo comes back private.
The dry run and the restore list the repos that don't get the backup's visibility. A repo that was closed
and then purged before any backup ran, or with the destination `self`, which has no replica, gets the
visibility of the backup restored: check it before giving anybody access.

A federation peer that is banned now stays banned, and no peer comes back with a higher
access level than it has. It keeps the addresses, credentials and limit of requests of its
current link, and is a sister only if it is one now. One that was unlinked since comes back as
a new link with the lowest level, which only lets it browse. If its record can't be read and may have been a ban, it comes
back banned, and the public list of bans shows it: lift the ban if it had none. The dry run
and the restore list them.

A publish mirror goes on from what it last published, whatever the backup remembers: the
restore can't take back what is already public, and a mirror with an older memory would take
its own commits for somebody else's and stop. Only what is gone from the live bucket or can't
be read there comes back, from the replica if it has it. If that is older than the last
publish, the mirror reports the public branches as diverged and pushes nothing.

A publish mirror never publishes more after a restore than it does now. Its settings go back
together: if the current ones publish less, they stay, with their tokens. The command and
its dry run list the mirrors that don't come back as the backup has them, and which of
them it turns off:

- Those whose settings don't compare, such as another remote or other path patterns: they
  keep the current ones.
- Those that rewrite their history and that the backup has with a stricter filter: they get
  the backup's, in a new epoch. Turning one on replaces its public history.
- Those that are gone, as in a purged repo, or can't be read: one of them may have been
  deleted on purpose.

Check the settings of each before turning it on again.

Webhooks and external mirrors keep their current settings, with their address and secrets, and
are on only if they are on both now and in the backup. One that is gone, or can't be read, may
have been deleted: it comes back turned off. The first sync of a restored external mirror deletes
nothing on either side. The command lists the ones that don't come back as the backup has them.

An issue that is confidential now stays so, whatever the backup says: its text goes
back, and who can read it and is assigned to it stays as it is now. The dry run and the
restore list each issue that was public in the backup, and these:

- The backup has another issue under the number of one that is confidential now
  (0.7.0 and earlier could give a number out twice after a restore), or the live one is
  damaged and may be confidential. It comes back confidential, and only the repo's developers can read it.
  Take the mark off if it can be public.
- The backup's copy is damaged, and the live issue is or may be confidential: the live one stays.
- The backup has comments, history, questions or logged time of an issue but not the issue itself, and
  it is public now: they aren't restored, as they may be from when it was
  confidential. Nor are those of an issue that fails to restore.

Totals of a restored milestone leave out the issues that stay confidential. If the live bucket no
longer has an issue, as in a purged repo, the replica's copy counts as the current one, so a mark made
after the snapshot but before the last backup run is kept. One made after that run is lost, and so is any
mark newer than the snapshot with the destination `self`, which has no replica: mark those issues again
before giving anybody access.

The replica never stores an object that doesn't decrypt: the run ends as partial
naming it, and copies it once the live one is good again. While a pack is
damaged, the replica keeps the repo's previous `refs.json`, or none if it never
had one; a package version with a damaged file is likewise not copied until the
file is. Packs, LFS objects and release files that the replica already holds at
the right size are not read again, so damage there goes unnoticed; delete such an
object at the replica and the next backup copies it again.

A replica written by an older version may keep a package version without one of
its files. Once that version is deleted at the source, no backup can copy the
file any more: each run lists such versions, in its output and in
`/_settings/backup`, without counting them as failures or removing anything. The
retention below removes them like everything else deleted at the source; without
it, the record named can be deleted at the replica by hand.

Each run also lists the package versions still published here that lack one of
their files, or that can't be read, and says how many of the missing files the
replica holds. Those files can't be downloaded and no backup brings them back by
itself. If the replica holds one, copy the object `artifacts/blobs/<sha256>` from
it to the same key of the live bucket with the provider's tools; otherwise
publish the same bytes again, under any version. The retention below keeps the
replica's copy for as long as a published version names it. This doesn't count as
a failure, so it doesn't hold retention back.

Snapshots hold the user records but not the avatar images. When a user has
changed or removed their avatar since the snapshot, restoring it copies the old
image back from the replica at the same destination. If the replica doesn't have
it, or the destination is `self`, the user keeps the avatar they have now, or none
if they have none. The command and its dry run list these users.

A restore never gives back what was revoked since the backup. The command and its dry run
list what doesn't come back as the backup has it:

- An account or group that was deleted stays deleted, and one whose name was taken by
  another isn't restored. To get one back that was deleted by mistake, make it again.
- An account keeps its current password, two-factor setup with its recovery codes, ssh and
  GPG keys and emails. Administrator, moderator, repo permissions and quota come back only
  as far as both the backup and the current record give them, and the same goes for the
  members of a group and their roles. So a role given since the backup is gone too. The
  rest, such as its preferences, goes back to the snapshot's.
- Access tokens, federation tokens, passkeys and the tokens of linked instances stay as
  they are now, and the revoked ones are only counted. The ssh host keys and the signing
  key of the instance come back only if the current one is missing or damaged.
- If the bucket has no account at all, or the record of one can't be read, nothing
  tells what had been revoked: those accounts come back with no password, keys, emails or
  rights, and groups without members. To recover a whole instance with its accounts as they
  were, start gitquarry on the replica instead.

The settings of the instance go back to the snapshot's, except those that protect it. The
addresses it listens on, its public URL, OIDC sign-in and the backup destination stay as they are
now. Extra hosts for external mirrors come back only if they are still allowed. What the
backups cover is what either of the two covers, and the longer retention stays. If the current
settings are lost, the replica's count as the current ones; without them OIDC stays off and no
extra host is allowed. The command names each setting that isn't the snapshot's.

If that leaves the instance without an administrator, the command says so. Get in again from
the server with `gitquarry admin create NAME`, or with `gitquarry user admin set NAME on`
and, if the account has no password, `gitquarry user password set NAME`.

A repo keeps the owner it has now, with the name that goes with it, and stays archived if it is.
Protected branches and tags, branches that require signed commits and required reviewers are those
of the backup and the current ones together, and of the two file size limits the smaller stays. To
loosen one, do it after the restore. If the current config can't be read, the repo comes back
without an owner: give it one with `gitquarry repo move NAME NAME`. The command lists these repos.

If the config of a repo can't be restored, nothing else of that repo is, since its config says
who may see it. The restore lists it as a failure.

No web session that had been ended opens again: whoever is signed in stays so, and a
session closed by a new password, by signing out everywhere or by removing a key stays
closed. If the record of an account was lost, all its sessions end, and a two-factor code
already used stays used.

A repo that was deleted when the snapshot was taken stays live if it is live
when restoring; otherwise it comes back deleted, with its 30-day window starting
again, so the sweep doesn't purge it at the next start. The dry run lists them.
Every backup marks its replica with the object `.conf/replica.json`. While it is
there, a server started on the replica never purges a deleted repo on its own,
whatever its window: neither one purged here nor one this instance had yet to
purge. An admin can still purge one by hand (repo settings or `gitquarry repos
purge`). A replica written by an older version is marked by its next backup, so
run one after upgrading.

Nor does a server on a marked bucket sync external mirrors on its own, before a
clone or in the background: their remotes are the ones the source still syncs.
Publish mirrors don't run either, long-expired tokens stay, and nothing past
its retention is purged from the release trash or from the records of deleted and overwritten refs. "Sync
now" and "publish now" still work, and reach the real remote. Both mirror pages
of a repo's settings say so while the mark is there.

Nor does it run the scheduled backup, whose settings and destination are the
source's: that destination is the replica itself. `gitquarry backup` and "run
now" still work. `/_settings/backup` says so while the mark is there.

### A replica that takes over

A replica has everything as it was at its last backup, so whatever was revoked after it counts
again there. Before letting anybody in:

1. Stop the source, or nobody will know which of the two has the latest.
2. End every web session, as one that was closed since would open again for up to 7 days:
   `gitquarry user sessions revoke --all --bucket <replica>`. Everybody signs in again. If it
   says that some account failed, repair it and run it again.
3. Revoke again what was revoked since the last backup: access tokens, ssh keys, passkeys,
   passwords, two-factor setups, roles, accounts, federation peers, webhooks and mirrors. If the source can
   still be read, its audit log (`/_audit`) lists them.

If it takes over for good, first
stop the backups that write to it, then delete `.conf/replica.json` with the
provider's tools: the next sweep purges every deleted repo whose window is over,
external mirrors sync again and the scheduled backup runs again, so set another
backup destination first.

### What the retention keeps

Retention at the destination (days to keep objects deleted here, snapshots to
keep, audit months) runs only after a backup with no failures, so a run that
keeps ending as partial also keeps everything it should have pruned: fix what
its report names. It never deletes objects of a class that isn't ticked, nor
packs, LFS objects and package files unless both git and configuration are.

Nor does it delete what this server lost but still needs, since the backup then
holds the last good copy:

- a package file that a published version names;
- a release file that a release, or one in the release trash, lists;
- LFS objects, `refs.json` and the configuration of a repo that still exists;
- packs, when the ones left here lack objects that the repo's refs reach, or
  that a branch or tag an external mirror deleted or overwrote needs while
  `mirror restore` or `mirror restore-forced` can bring it back. To tell, a run
  rebuilds in the temporary directory (`TMPDIR`) each repo with packs past their
  days, once after a repack and at every run while the repo is damaged, so it
  needs room for the largest one;
- the packs of a publish mirror's epoch that wasn't deleted;
- the avatar of a user who still has one;
- the newest snapshot with any of these, when neither the replica nor a snapshot
  that stays has it.

If a record can't be read, or a listing fails, everything that depends on it is
kept too: one unreadable package version stops the deletion of every package
file. Each run lists what it kept and why, in its output and in
`/_settings/backup`. Copy the object back to the same key of the live bucket from
the replica, or restore it (`restore --repo`, or `restore <snapshot-id>` for a
snapshot). Except for packs, the days start again once nothing needs the object.

A default snapshot holds package records but not the files they name, so
`restore <snapshot-id>` copies from the replica at the same destination each
package file the live bucket lacks, after checking that it decrypts and matches
its sha256. A file that is already live is never overwritten. Files the
destination doesn't hold either (always the case with `self`, which has no
replica) are listed as a warning and don't fail the restore: downloading one
answers 404 until the same bytes are published again. `restore --repo` restores
no packages, which belong to a user or group and not to a repo. Stop
`gitquarry-artifacts` before `restore <snapshot-id>`: the restore writes the
package records, tags and quota under it. A package file that a delete under way
removes meanwhile is put back at the end.

An external mirror's release links (`mirrors/<id>/release-links/*`, and
`mirrors/<id>/remotes/*/release-links/*` once its URL has changed) are backed
up with the rest of the mirror's state. They are the memory that tells a release
deleted on one side from one that is new, so losing them is not data loss: on
the next sync every release looks new and is copied to the side that lacks it,
which is the safe side, and a deletion made before the loss is not propagated.

The web UI ships no TLS of its own. Put it behind a reverse proxy for anything
that is not localhost. The proxy must pass the `Host` that the client asked for
and set `X-Forwarded-Proto` to the scheme it used; in nginx:

```nginx
proxy_set_header Host              $http_host;
proxy_set_header X-Forwarded-Proto $scheme;
```

If a chain of proxies sends several schemes (`https, http`), the first counts.

The addresses that git-lfs transfers objects to, the links in the API's answers
and the http clone URL on a repository's page are built from both. Without `X-Forwarded-Proto` they take the scheme of
the instance's public URL (`/_settings/network` or
`gitquarry settings network --public-url`) if the request came to its host and
port, and are `http://` otherwise: git-lfs may then not send the credentials it
has for `https://`, and the transfer fails.

## Benchmarking a large repo

`scripts/bench-large-repo.sh` times the hot paths on a synthetic linear history
(default 10100 commits, 20 files): the bulk push, a cold and a warm sync, a full,
shallow and `--filter=blob:none` clone, a one-commit push, and the web log at
`skip=0` and `skip=10000`. It runs a throw-away server on 127.0.0.1 with a
temporary `files` bucket under `mktemp -d` and removes everything on exit.

```sh
CARGO_BUILD_JOBS=3 CARGO_TARGET_DIR=~/.cache/gq-bench nice -n 10 cargo build --release -p gitquarry
CARGO_TARGET_DIR=~/.cache/gq-bench GQ_BENCH_COMMITS=10100 GQ_BENCH_RUNS=3 scripts/bench-large-repo.sh
```

- Use a release binary (`GQ_BIN`, or `$CARGO_TARGET_DIR/release/gitquarry`). A
  debug build is 10 to 18 times slower, so the script refuses one unless
  `GQ_BENCH_ALLOW_DEBUG=1`. A release build of the workspace takes several
  minutes and a few GiB of target dir; throttle it as above.
- Git authenticates with a git token (sent as a Basic `Authorization` header
  through `GIT_CONFIG_*`, never on a command line), so Argon2id password hashing
  is not part of what is timed. Only the web log steps use the login session.
  The account, repos and token are made with `gitquarry` commands, so
  `GQ_BENCH_WEB=0` runs it with `[web] enabled = false`, without the web log
  steps.
- Each step runs `GQ_BENCH_RUNS` times (default 3), every run on its own fresh
  repo and, for the cold sync, after a server restart with an empty mirrors dir.
  The table gives the median and the min to max range in milliseconds. Compare
  medians; a range wider than the gap between two builds means the difference is
  noise, so raise the runs. Cold sync and bulk push dominate with history size;
  the warm sync and the one-commit push show per-request overhead.
- `GQ_BENCH_LATENCY_MS=N` adds N ms before every request to the bucket, to model
  a remote S3. The local driver has no delay knob, so this mode needs an
  S3-compatible server on loopback (`GQ_BENCH_S3_UPSTREAM=host:port`,
  `GQ_BENCH_S3_BUCKET`, `GQ_BENCH_S3_ACCESS_KEY`, `GQ_BENCH_S3_SECRET_KEY`) and
  runs `scripts/bench-delay-proxy.py` in front of it. Point it only at a local
  emulator, never at a real bucket or real credentials.

## Data a copy inherited

Until this was fixed, a fork or a repo made from a template took all of its
source's draft releases, release trash (with the files) and tracker data:
issues, comments (deleted ones included), board and milestones. Copies made
since don't, and the ones made before keep theirs. `gitquarry fsck
--inherited-data` lists them. It never writes or deletes, and prints keys (a
release's has its tag) and counts, not titles or text. It reads every issue,
milestone and release of the bucket, so it takes a while on a large one.

Nothing in the bucket marks an entry as copied, so each finding says how sure
it is:

| Level | Meaning |
|---|---|
| `certain` | The same entry (same key and creation date, and author where it has one) is in the repo this one was forked from or in an older one. For a draft, also that it was one when it was copied |
| `likely` | The entry is older than the repo, but no repo it could come from has it now (the source was purged, or the entry deleted there). Also a board with the same cards as the source's |
| `possible` | It may be the repo's own: a release a mirror's sync wrote, a published release that was made a draft after the copy, a draft that was published in the copy, a board beside other inherited data, or two repos with the same entry and no date to tell which is the copy |

A repo's date and source come from its `config.json` (`created_at`,
`forked_from`). Repos from before 0.7.0 have no `created_at` there; the audit
trail's `repo.fork` and `repo.create` entries are used for those, followed back
through the renames. What it can't find:

- in a repo with no date in either place, entries that no other repo holds;
- a board on its own in a copy whose source isn't recorded (one made from a
  template), since a board has no date;
- files left under `releases/<tag>/assets/` that no trash record lists;
- entries with no creation date.

A clock that was wrong when the repo or the entry was made can make an entry
look older than its repo. Look at each finding before deleting anything.

## Permissions given to a team by mistake

Version 0.5 replaced a group's teams with direct members. A team that covered
only some repos became a permission of each member on each of those repos, and
the permission doesn't say where it came from. `gitquarry fsck` lists the ones
to look at, and never changes them:

- on a repo with no `config.json`, since nothing said whether it had left the
  group. They open nothing until the repo has a config again (`restore --repo`
  or `recreate-repo-config`), and then they count;
- on a repo that had been moved out of the team's group before the migration,
  which until 0.7 gave the team back an access it had lost.

The second kind is worked out from the audit trail (`repo.move`), so a move it
doesn't have can't be found. A permission that someone gave by hand, on the
repo's settings or on `/_users`, is left out; one given when the account was
created isn't recorded and is listed too. Remove the wrong ones in the repo's
settings. Saving a right one there again records it, and it is no longer
listed.

## Private GPG keys in accounts

Versions up to 0.7 accepted a private key pasted as a GPG key and kept it,
encrypted like everything in the bucket. `gitquarry fsck` lists the accounts
that still hold one, with its fingerprint and never the key, and changes
nothing. `gitquarry fsck --apply` removes them, together with everything else it
repairs, so read the list first:

- only the private keys go. The account keeps its public ones and everything
  else, but commits and releases signed with a removed key no longer show as
  verified until its owner adds the public key on `/_account/keys`;
- each one is in the audit trail as `user.remove_gpg_key`, with its
  fingerprint;
- an account whose record can't be read, or whose key couldn't be removed, is
  named and doesn't stop the others. `--apply` then exits 1, since that account
  may still hold a private key;
- on a backup's replica nothing is removed and `--apply` exits 1. Run it on the
  source: its next backup brings the change to the replica.

Removing the key doesn't undo the exposure. Backup snapshots taken before still
hold it, a replica does until its next backup, and so do the older versions of
the object in a bucket with versioning; restoring such a snapshot brings the key
back to the account. Its owner should consider the key exposed, revoke it and
make a new one.

## Accounts from before 0.9.0

An account created before 0.9.0 has no creation date, and what was written
before 0.9.0 says only the name of its author. A name can be taken again once its
account is deleted, so nothing tells whether that was written by whoever has the
name now, and it isn't taken for theirs. Until somebody vouches for the account,
below developer on the repo:

- it can't edit or close its older issues and merge requests;
- it can't edit its older comments, at any level;
- it isn't let in to an older issue of its own, or assigned to it, when that is
  marked as confidential;

and it doesn't own the repos of its namespace with no owner on record.

If you know since when the account has had its name, say so:

```bash
gitquarry user vouch --all                            # what the audit trail tells, for every such account
gitquarry user vouch alice                            # the same for one
gitquarry user vouch alice --since 2025-03-01         # your own word
gitquarry user vouch alice --since 2025-03-01 --apply
gitquarry user unvouch alice --apply
```

Nothing is written without `--apply`; with `--all` it also takes the
`--plan-digest` of the list, and refuses if the list is no longer the same.

- **Give the day the account was created, or a later one.** What is from before
  the date stays as it was, and so does what is from that very second. Too late
  a date only gives back less. Too early a one gives the account what an earlier
  owner of the name wrote, and the repos they left with no owner.
- `DATE` is `YYYY-MM-DD`, taken as the end of that day in UTC, or
  `YYYY-MM-DDTHH:MM:SSZ`.
- Without `--since` the date is that of `user.add_user` in the audit trail. The
  setup wizard leaves no such entry, so the first admin needs `--since`. `--all`
  lists the accounts that do with `-`, and leaves them as they are.
- The plan has a `gains-repo` line for each repo the account would own.
  Look at them before applying. A repo from before 0.7.0 has no date, so it is
  never gained: [move it](#bulk-repo-management) to whoever should have it.

A date is refused if the bucket shows that the name may have been somebody else's
then, and the error says from when it can be: after the last time the audit trail
says an account or group of that name was created or deleted, after a repo of the
namespace that belongs to another account was made, and after any entry of the
trail that is damaged. That finds what was recorded and no more: an
entry that failed to be written, or a trail that starts later than the accounts,
shows nobody, and the command says when the trail starts.

An account that has its creation date is never changed. Your word is kept apart from it
(`gitquarry user show NAME` prints both) and, unlike that date, never proves that something
is *not* the account's: a merge request of its name from before still can't be
approved by it. Both commands are audited, as `user.vouch` and
`user.unvouch`, with the date, where it came from and the account's uid.

`unvouch` takes back every right that the word gave. What the account did with
them stays, and so does its place among the readers of an issue that was marked as
confidential meanwhile: unassign it, or take the mark off.

A running server follows within 10 seconds.

## Bulk repo management

`gitquarry repos` selects repos by what their own config says (never from an
index) and plans or runs one action over them. Selectors combine with AND;
none selects every repo:

| Selector | Matches |
|---|---|
| `--namespace NAME` | first path segment of the name |
| `--owner user:UID` / `group:UID` | the owner |
| `--visibility V` | `public`, `limited`, `private`, `unlisted` |
| `--archived` / `--not-archived`, `--deleted` / `--not-deleted` | state |
| `--inactive-since WHEN` | last push (else creation) older than WHEN: unix seconds, or `Nd` for N days ago; a repo with neither stamp matches too |
| `--min-bytes N` | pack plus LFS bytes of at least N (best-effort counters) |
| `--name GLOB` | full name; `*` any run (including `/`), `?` one char |
| `--uid UID` | only that repo; repeatable |

`list` prints the selection. `archive`, `unarchive`, `delete` (soft delete,
with its grace window), `restore`, `move NAMESPACE` (keeps each last path
segment, the namespace becomes the owner), `visibility VALUE`, `grant USER
PERMISSION` and `revoke USER` first print a plan and write nothing: one row per repo to change, the repos left
out with the reason, and a `plan-digest`. To perform it, run the same
command again with `--apply --plan-digest HEX`. The plan is recomputed and
refused, nothing written, when it no longer matches the digest (a repo
changed, or the selection did). Each repo is written by compare-and-swap on
the config etag it was planned at: a conflict on one repo is reported and
the rest go on; the exit status is 1 if any repo was not changed. A plan
over more than 1000 repos is refused; narrow the selector. Every repo
written leaves a `repo.batch.<action>` audit entry for `GITQUARRY_ACTOR`
(default `operator`).

`grant` gives one user `guest`, `reporter`, `developer`, `maintainer` or
`owner` on every repo selected, over whatever they were given on it before;
`revoke` takes that away. Both only touch the permission given on the repo
itself, never what the user holds through its namespace (the owner of a
personal namespace, the members of a group). Repos where nothing would change
are left out of the plan, and soft-deleted ones are skipped.

A move keeps the permissions users were given on each repo: they follow the
repo, while what its old namespace granted ends and what the new one grants
begins. `move NAMESPACE --drop-grants` removes them instead, once the repo
has moved. The plan lists whose (`drops_grants_of`) and its digest covers
them, so a grant given after the plan was reviewed refuses the apply. They
are gone for good: moving the repo back does not bring them. While any user's
record cannot be read nothing is planned or moved, because that user may hold
a grant; the error names the user. If a repo moved
but some grant could not be removed, it is reported as failed and audited
with `grants=left`; run the same command again, which then plans that repo
with no target and only drops what is left.

Deleting an account or a group keeps its repos, soft-deleted ones included, and
until they are moved or purged nobody can take the name again, as an account
or as a top-level group: whoever did would own them. `repos list --name
'NAME/*'` shows them, and `repos list --no-owner` every repo of the instance that
no account or group has for its namespace: those of a deleted one, and those
with no owner on record (`owner` is `-`). An account or group that took such a
name before 0.9.0 no longer owns the repos the earlier account left; an admin
still reaches them, and `repos grant` or a move gives them to whoever should
have them.

A moved or renamed repo keeps answering under its former names, from the web
form or from `move` alike: its pages and its git and LFS reads over HTTP
answer with a redirect to the new address (301, or 307 for a POST), and an SSH
fetch is served as if the new name had been asked for. A push under a former
name is refused with the new name, so it never lands in a repo other than the
one the remote names: point the remote at the new address. The exception is an
SSH push by an owner of the former name's namespace (the user, or an owner of
the group) on an instance with `allow_push_create = true`: it creates a new repo
under that name, with `push_create_visibility` or the visibility of the one that moved,
whichever is stricter, and the redirect ends. Whoever still has the old remote
in a clone does the same by pushing to it, so update those remotes first. Only
who can see the repo under its new name gets any of this; everyone else gets
the answer of a name nobody ever had, except that a repo their push creates
there is no more open than the moved one either. For an unlisted repo that means a permission on it, as
for a private one: its address is what opens it, and renaming it is how that
address is taken back. A former name stays free to take: the redirect ends
for good once a new repo, a repo moved there or a group takes it or the repo is
purged (`restore --repo` brings those of a purged one back), and it answers
nothing while the repo is soft-deleted.

The `/_raw/` links (files, patches, diffs, snapshots, atom feeds and release
assets) redirect by the same rules. `/_api/v1` addresses repos by uid, which a
move doesn't change; its one lookup by name, `GET /_api/v1/repos?full_name=`,
redirects a token whose scope and owner can read the repo, so `gq -R` keeps
finding it by a former name.

The redirects live in `.conf/index/repo-redirect/`, one small object per
former name, and are part of every backup.

`purge` wipes soft-deleted repos for good, with the same code as the web UI's
"force purge" (data, name claim and indexes). It only ever selects
soft-deleted repos: the deleted filter is forced and `--not-deleted` is
refused. By default it takes only those whose 30-day grace window has run
out (the ones the background sweep would wipe anyway); `--ignore-grace`
takes recently deleted ones too. More than 1000 repos at once is refused.
Without `--apply` it lists them with a digest over the bucket name, their
uids and config etags; performing it takes `--apply --plan-digest HEX
--i-understand-purge`, and the digest must still match. Each repo is wiped
only if its config is still the one the plan showed (a repo restored or
deleted again since is reported as `conflict` and left alone), and a
restore attempted while its wipe runs is refused. Each wipe leaves a
`repo.purge.start` audit entry before it and a `repo.purge`,
`repo.purge.conflict` or `repo.purge.failed` entry after it, naming the
uid and plan digest. A failed wipe may have deleted part of the repo; it
stays listed as deleted, cannot be restored, and planning and running the
purge again finishes it. It cannot be undone except from a backup
(`gitquarry restore --repo`).

Stdout carries only the answer: a tab-separated table with a header row, or
with `--json` one JSON document (`plan_digest`, `items`/`results`,
`skipped`, or `repos` for `list`). Notes and errors go to stderr, so a
script can capture the digest from stdout and feed it back.

`repos list --usage` (read-only) reports instead of listing: one `owner` row
per owner in the selection with its repo count and `selected_bytes` (pack
plus LFS of the selected repos), then `used_bytes` against `quota_bytes` and
the `percent` used. `used_bytes` and `quota_bytes` are the figures the push
quota gate uses (the whole owner, release assets included, live and in the
release trash, read from their metadata; no quota is `-`),
so the report agrees with what gets refused; repos without an owner have
none. Below come the `--top N` largest repos of the selection (default 10).
Selectors narrow it, so `--inactive-since 365d --usage` shows what idle
repos hold. With `--json`: `owners` and `top`.

A quota can still be exceeded. A push is refused only if its owner is already
at the limit, so one that starts below it lands whole. A Git LFS object, a
release asset, a copied repo and a moved one must fit in what is left, less what
others in progress are storing, but each server keeps that last figure in its
own memory: with two servers on one bucket (blue and green during a deploy, for
instance), uploads that each fit by themselves can go over the limit together,
by at most what the other server is storing at that moment. Nothing is lost, and
whatever comes next is refused until there is room again. In the same way, a new
LFS object sent to both servers at once can be counted twice, which `repos
reconcile-usage --apply` corrects. Where the limit must hold, send all writes to
one server.

`repos reconcile-usage` corrects the `lfs_bytes` counter that the quota gate
sums. Uploads only ever add to it, so an upload counted before it landed, or
an LFS object removed out of band, leaves drift charged to the owner. For
each selected repo it lists the repo's LFS objects in the bucket (one
listing, nothing downloaded; the plaintext size is derived from each sealed
object's size, and an object whose size fits no sealed stream makes that repo
`failed` rather than guessed) and prints `recorded`, `actual` and `delta`
with a `state`: `in_sync`, `drifted` (dry-run), `corrected`, `purging`,
`conflict` or `failed`. Without `--apply` nothing is written. With `--apply`
(no `--plan-digest`: every write is a CAS on the etag it read, after
measuring again, so a concurrent upload makes the write conflict rather than
be overwritten) each drifted repo is written and audited as
`repo.reconcile_usage`; a repo whose config changes on five attempts in a row
is reported as `conflict` and left alone, and a repo with a purge under way
(`purging`) is never touched. Exit 1 if any repo ended in `conflict` or
`failed`. `pack_bytes` is not touched here: `gitquarry repack` corrects it.
Release assets have no counter to correct: the quota reads their sizes from
the release metadata and trash records each time it sums.
With `--json`: `applied` and `repos` (`recorded_bytes`, `actual_bytes`,
`delta_bytes`, `state`, `error`).

```sh
gitquarry repos reconcile-usage --namespace alice
gitquarry repos reconcile-usage --namespace alice --apply
gitquarry repos list --usage --top 20
gitquarry repos list --usage --inactive-since 365d
gitquarry repos archive --inactive-since 365d --namespace old-team
gitquarry repos archive --inactive-since 365d --namespace old-team \
  --apply --plan-digest "$DIGEST"
```

## Upgrades and compatibility

Each release's notes start with `compat: rolling` or `compat: stop-the-world`
([`tag-changelog/`](../tag-changelog/), `gitquarry release-compat` prints it).
Rolling means the new release may start next to the previous one on the same
bucket and take over its traffic; stop-the-world means every process of the
previous release (servers, hooks, operator commands) stops first. 0.7.0 is
stop-the-world against 0.6.1, and 0.8.0 against 0.7.0.

At startup the server applies only the migrations the previous release
tolerates (expand). Those that remove what it still uses (contract) wait,
logged at every start, until you run
`gitquarry migrate --contract --apply --previous-release-retired` after the
last process of the previous release is gone. Run it with this release's server
and modules stopped for a minute too, or it ends incomplete (exit 1); running it
again goes on from there. The rule and the classification of each migration:
[release-compat.md](release-compat.md).

After a rolling release, going back one release keeps reading everything. After a
stop-the-world one it may not: once 0.8.0 has stored a pack, an LFS object, a
release file or a package, 0.7.0 refuses the bucket. The way back is then a
replica made by 0.7.0, so before upgrading stop 0.7.0, make one with
`gitquarry backup --with-derived --dest bucket:NAME` to a destination used for
nothing else, and point the backup settings at another before 0.8.0 starts.
With modules, that replica can't be a `path:` directory or a `redb` bucket. A
replica made without `--with-derived` needs `gitquarry backfill-repo-index
--apply` before 0.7.0 starts on it, or `/_readyz` answers 200 and no repo is
found. Publish mirrors that 0.8.0 published to stop after going back. Restoring a
0.7.0 snapshot into the live bucket isn't a way back. Steps:
[Rollback blocked by the reader floor](self-update-concept.md#rollback-blocked-by-the-reader-floor).

If the settings still name the old replica, 0.8.0 doesn't end that way back on its
own: a backup, scheduled or not, that would raise the replica's reader floor fails
with no object written there. In a `path:` directory or a `redb` bucket the bytes
of `s3db.redb` change even so, because opening the file writes to it; what it holds
doesn't, and 0.7.0 still opens it. The server logs it as `scheduled backup failed`,
`/_settings/backup` shows it, and there is no new backup until you do one of
these:

- set another backup destination, which keeps the replica as it is;
- run `gitquarry backup --raise-replica-floor` once, with `--dest` if the replica
  isn't the configured destination, when going back is ruled out. 0.7.0 can't open
  the replica from then on, and the next backups, scheduled ones included, need no
  flag. No setting does this.

A replica that 0.8.0 started from an empty destination never needs the flag for
0.8.0's own data.

### From 0.4.x

Upgrading from 0.4.x to any later version needs the 0.4.x server stopped first,
every process of it, and it must not be started on the bucket again. The first
start of the new version turns the teams of each group into direct members and
permissions (migration `group-members`). If a 0.4.x server that is still running
takes a member or a repo out of a team limited to some repos right then, that
person can keep the access: the migration has already copied it to a permission of
their own on the repo, which nothing takes back. `gitquarry fsck` doesn't list
these permissions.

If one was running, look at the members in the settings of each repo such a team
covered, and remove who shouldn't be there.

## First run (setup wizard)

With no config file anywhere in the resolution order, the first run serves a
setup wizard at `/_setup` on `--web-bind`: pick a driver, enter credentials, and it
verifies them against the bucket, writes the config, and creates the admin
account (audited as `user.add_user` by `operator`) — no restart needed. The wizard only opens through a one-time link
(`/_setup?token=…`), new on every start. Keep the first boot off the public
network anyway, or bind `--web-bind` to loopback until the admin exists.

The link never goes to the log, which only names the file that holds it. Only
the user the server runs as (or root) can read it:

```bash
cat ~/.cache/gitquarry/setup-link-8080     # the port of --web-bind
```

The directory is `$XDG_CACHE_HOME/gitquarry` when that variable is set; in the
container see [Docker](docker.md#first-run). The link carries the address of
`--web-bind`: replace `0.0.0.0:8080` with the one you reach the server at. The
file is deleted when the wizard finishes or stops. One left by a killed server
holds a dead token, and the next wizard on that port replaces it. The wizard
doesn't start if there is anything else at that path, a symlink included, or if
it can't write there.

Where you can't read the server's files, start it with
`GITQUARRY_PRINT_SETUP_TOKEN=1`: the log then carries the link itself, and no
file is written. Whoever reads that log can take over the instance until the
admin exists, so remove the variable afterwards.

A server whose users all lack a password, and with no OIDC, keeps its admin
pages closed. Its link (`/_bootstrap?token=…`) works the same way, in
`.bootstrap-link` inside the mirrors directory: the log names it, the variable
above prints it, and the file goes within seconds of a user getting a password.
If it can't be written the server starts all the same and logs a warning.

The wizard also opens, filled in, when the config exists but its bucket has no
user yet. It never writes to a file that exists: what is changed on the page
holds until the server restarts, and the page and the log name the keys to
change in `gitquarry.toml` to keep it.

## Running without the web UI

`[web] enabled = false` in `gitquarry.toml` (or `--set web.enabled=false`, or
`GITQUARRY__WEB__ENABLED=false`) serves everything but the pages:

| Keeps working | Answers 404 |
| --- | --- |
| git over ssh and HTTP, Git LFS | `/`, repo, merge request, release, issue and search pages |
| `/_api/v1` (and `gq`, `gq mcp`), `/_packages/*` | `/_login*`, `/_logout`, OIDC sign-in and its callback |
| `/_raw/*`: raw files, patches, archives, feeds and release assets of what an anonymous visitor may read | `/_account/*`, `/_settings/*`, `/_users`, `/_groups`, `/_audit` |
| `/_api/*` and `/_federation/*`, which other instances call | `/_peers`, `/_remote/*` |
| webhook deliveries, mirrors, backups | `/_assets/*`, `/_avatar/*`, `/_changelog` |
| `/_healthz`, `/_readyz`, `/_metrics` | `/_setup`, `/_bootstrap` |
| `/_license`: the AGPL's terms and the source link, with the stylesheet and icon it loads | |

There is no setup wizard, so the server refuses to start, naming what to run,
until there is a config, a data key and a user:

```bash
gitquarry init
gitquarry admin create alice --pubkey-file ~/.ssh/id_ed25519.pub
gitquarry token create --user alice --label setup --permission admin_users:write \
  --permission admin_groups:write --permission admin_tokens:write --out setup.token
```

Only an instance admin's token takes `admin_*` permissions, which `admin create`
makes alice. That token manages users, groups and tokens through the API, but
gives nobody power: an instance admin is made with `gitquarry user admin set`. A
token with permissions on repos has to name a repo or group, so the first
repo comes from `gitquarry repo create alice/<repo>`, or from a push over ssh
to `ssh://git@host:2222/alice/<repo>` with `allow_push_create = true`, which
creates it private unless `push_create_visibility` says otherwise. Or from a
token that [only creates repos](api.md#creating-repos), which names none, and
with `--add-created` goes on to work on those it makes:

```bash
gitquarry token create --user alice --label agent --use agent-create \
  --out agent.token
```

It creates in alice's namespace and the groups she owns; `--create-in GROUP`
keeps it to one.

A bucket on the `redb` engine can be open in several processes of one machine at
once (server, modules, hooks, commands), which write one at a time, so a command
runs beside the server. Where the filesystem has no byte-range locks it opens in
one process only: stop the server before running a command on it. So does every
`redb` bucket on 0.7.0.

What the pages set, the commands above or the API do: `gitquarry settings`,
`user`, `repo`, `mirror`, `publish-mirror`, `webhook` and `federation` on the
server, users, groups, tokens, repos, merge requests, releases and issues
through `/_api/v1`. A command writes to the bucket the server reads, which
follows within 10 seconds, or half a minute for a webhook; the settings that
need a restart are in `gitquarry settings --help`.

What still needs a browser, and so the web UI on for a while (`--set
web.enabled=true --web-bind 127.0.0.1:8080` keeps it private): giving, changing
or removing a maintainer or an owner of a group, deleting a user or a group, registering a passkey, an
avatar, and in the tracker the columns of a board, saved filters
and locking or pinning an issue. Editing or deleting a merge request comment,
stars, watched repos and display preferences are only in the pages too.

`/_raw/*` knows the web session and nothing else, so with the UI off it gives a
private repo's files to nobody: read those through `/_api/v1` or git. A deploy
with `scripts/deploy` needs `SMOKE_WEB_UI=no` in its `deploy.conf`.
