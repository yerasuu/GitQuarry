# Self-update without downtime (concept and runbook)

Design accepted as [decision #327](../.brain/0327-autoactualización-n-sin-ca-das-desde-el-pr.md)
(kb #294's report, phases #299–#324). This document is what the operator
reads: how a release reaches a running instance without dropping git or
web traffic, what is safe and what is not while two versions overlap, and
what to do when it goes wrong. It restates for operators what
[deploy-bluegreen.md](deploy-bluegreen.md) specifies mechanically and
[release-compat.md](release-compat.md) formally.

## Phases

1. **Phase 1 (shipped):** ordered shutdown, `/_readyz`, reader floor
   (`min_reader`), per-instance directories, expand/contract migrations, a
   signed release, and `deploy.sh` blue/green behind Traefik, executed by
   an external runner. This document covers phase 1.
2. **Phase 2 (shipped):** `gitquarry-ci` back on `develop`, jobs on a
   separate runner, encrypted secrets, two-person approval — the pipeline
   runs the same `deploy.sh`.
3. **Phase 3 (done):** a staging rehearsal restoring the latest backup
   before a production deploy, and a standby or canary instance on
   another host.

Per the accepted decision, no rolling self-deploy is performed before
0.7.0 is published.

## How a rolling deploy keeps the service up

One host runs one instance with two *colours*, `blue` and `green`, each a
complete set of containers (core plus its modules, same release) with its
own ports, mirrors directory and cache. Exactly one colour serves;
Traefik fronts HTTP, each colour publishes its own ssh port until #314
moves ssh behind the proxy.

`deploy.sh --tag vX.Y.Z` then does, in order: fetch the tag, verify the
signature against the operator's signers list, gate on the release's
`compat:` declaration, gate on `gitquarry config check` with the new
binary, gate on `gitquarry migrate` (dry run: data revision and reader
floor), stop the old colour's *modules* only, start the new colour, wait
for `/_readyz`, smoke it, flip traffic, drain the old colour (SIGTERM,
120 s HTTP/ssh grace per decision D5, bounded by `stop_grace_period`,
150 s), and watch the new colour for `WATCH_MINUTES`. Any gate failure
before the flip leaves the old colour serving untouched (exit 1); a
failure in the watch window rolls back automatically *if* the reader
floor allows it (exit 3), otherwise stops with exit 4 and no restart.
(The drain grace is `--shutdown-grace`, default 120 s,
`crates/gitquarry-server/src/serve.rs`; `STOP_TIMEOUT`, 200 s, sits
above compose's `stop_grace_period: 150s`.)

While the two colours overlap, this is safe because:

- refs always go through compare-and-swap, so old and new cores write
  refs.json without losing an update;
- sessions (sealed cookies) and the ssh host key are shared formats, both
  colours accept them;
- the modules never double-run: a rolling deploy stops the serving
  colour's modules before the new colour's start (see
  [deploy-bluegreen.md](deploy-bluegreen.md#modules), kb #373).

What is *not* safe during the overlap, and why the gates exist:

- a release that writes a shape the old release cannot read, or needs a
  contract migration applied before it serves — such a release must
  declare `compat: stop-the-world` in its tag changelog;
- raising the reader floor above the old release's data revision —
  after that, automatic rollback to the old release is impossible and
  `deploy.sh` exits 4 (`only a backup goes back`);
- migrating the bucket's data revision upward with the old colour still
  writing — expand migrations are chosen so an old process keeps reading
  and writing correctly after them; contract migrations run only after
  the old release is retired (`gitquarry migrate --contract --apply
  --previous-release-retired`), with the server and its modules stopped,
  as the operator's step.

## Release compatibility rule

Every tag changelog from v0.7.0 declares `compat: rolling` or
`compat: stop-the-world` against the previous release; the criteria and
the full tables live in [release-compat.md](release-compat.md). A
stop-the-world release needs `--stop-the-world` on the deploy: the old
colour is stopped first (brief, announced downtime starts), then the new
one starts and is gated as usual.

## Runbook

### Normal deploy (rolling)

1. Cut the release (tag `v*`, signed, per #308/#307) and let CI build and
   publish the image and its signature.
2. From the runner host:
   `ssh deploy@host -- --tag v0.8.0` (a `--dry-run` first is cheap and
   touches nothing).
3. Watch the last line: `deploy: result=ok ...`. Read `deploy.log` for
   the per-step detail.
4. Post-deploy checks:
   - `/_readyz` answers 200 (or `gitquarry healthcheck` exits 0);
   - the banner, an `ls-remote`, a push and a pull on the canary repo
     over ssh and HTTP — `smoke.sh` already did this against the colour's
     direct ports; repeat through the public endpoints;
   - the tracker and artifacts answer (an issue page loads, an artifact
     downloads);
   - the bucket reads and writes (a config save sticks).
5. Only when the new release has proved itself, retire the previous one's
   pending contract migrations if any:
   `gitquarry migrate --contract --apply --previous-release-retired`.

### Release declared `stop-the-world`

Same as above but with `--stop-the-world`; announce the brief downtime
first. After the gates (steps 1–5 of the script, no downtime yet) the old
colour is stopped completely, the new one starts and flips. A gate
failure tries to bring the old colour back (exit 3 if the reader floor
allows, exit 4 otherwise); a watch failure after the flip is exit 4, no
automatic rollback — the previous release may not read what the new one
wrote.

### Manual rollback

Automatic rollback only covers a failure inside the watch window with the
reader floor still at or below the old release's data revision. Outside
that window, roll back by hand:

1. Decide the target release `vX.Y.Z` (the one installed on the other
   colour, read from `$STATE_DIR/<colour>.tag`).
2. Check it is actually possible: the bucket's current `min_reader`
   (printed by `gitquarry migrate` as `at data version X of Y, reader
   floor N`) must not exceed `vX.Y.Z`'s data revision (see the
   [revision table](release-compat.md)). If it does, **stop**: a binary
   of that release cannot read the bucket. Do not start it to "try it";
   see [the next section](#rollback-blocked-by-the-reader-floor).
3. If it is possible, redeploy it: `ssh deploy@host -- --tag vX.Y.Z`
   (the script handles colour installation; the old release stays
   installed, so this is a normal deploy onto the known-good tag).
4. Verify with the post-deploy checks above.

### Rollback blocked by the reader floor

When `min_reader` is above the target release's revision, the bucket
holds objects that release cannot read, and it stays closed to it for
good: nothing lowers the floor, `gitquarry restore` included, because a
restore doesn't delete what was written after the snapshot. Restoring an
older snapshot into the live bucket is therefore not a way back.

The way back is another bucket: a replica (`gitquarry backup` to a
`bucket:` or `path:` destination) or a copy of the bucket that the old
release made before the upgrade and can still open. From v0.8.0 on, a
backup that would raise the floor of such a replica, scheduled ones
included, fails and writes no object there; only `gitquarry backup
--raise-replica-floor`, by hand, gives it up. Backups to it then stop
until you act, so before upgrading to a release that raises the floor,
v0.8.0 among them:

1. Keep the old release's binaries and the config files as they are.
2. Stop the old release, modules included, and check that its processes
   have exited.
3. With everything stopped, make a full backup with the old release's
   binary to a destination that is used for nothing else: a new bucket,
   declared as `[buckets.NAME]` in `gitquarry.toml`.

   ```bash
   gitquarry backup --with-derived --dest bucket:NAME
   ```

   - `--with-derived` copies the rebuildable indexes too, the repo name
     index among them. A default backup leaves them out (see step 5 of the
     way back).
   - With modules, don't use `path:` or a `redb` bucket as `NAME`. 0.7.0
     needs `engine = "redb"` to open such a copy (without it: `refusing to
     initialize bucket encryption`) and opens a `redb` bucket from one
     process only, so core and its modules don't start on it (`Database
     already open. Cannot acquire lock`).
   - Use the command, not "run now" in `/_settings/backup` of 0.7.0, which
     can leave out a push made just before.
4. Before the new release starts, point the backup settings at another
   destination with the new release's binary, so that its scheduled
   backups go on. A `path:` directory has to exist already.

   ```bash
   gitquarry settings backup --dest bucket:OTHER   # or path:/abs/dir
   ```

To go back, knowing that everything done since that backup is lost:

1. Stop both colours (`compose stop` on the project, or
   `deploy.sh`'s runtime adapter `stop blue` and `stop green`), modules
   included.
2. Work on a copy of the replica if you can, to keep it as a way back.
3. Point `gitquarry.toml` and each module's file, as the old release had
   them, at that copy (or at the replica itself). The passphrase is the
   same.
4. `gitquarry migrate` of the old release, which writes nothing, has to
   open it and print a floor no higher than its own revision (`reader
   floor 3` or lower for 0.7.0). If it refuses, a newer release raised the
   floor there and it can't be used.
5. If the backup was made without `--with-derived` (and the backup
   settings didn't include the derived class), rebuild the indexes with the
   old release **before starting it**:

   ```bash
   gitquarry backfill-repo-index --apply
   ```

   Without this, `/_readyz` still answers 200, but clones over ssh and HTTP
   fail (`repo 'owner/name' doesn't exist`) and repo pages answer 404. With
   `allow_push_create = true`, a push then creates a new repo under that
   name, and rebuilding the index afterwards leaves the original without a
   name (`'owner/name' is still claimed by another live repo, left
   alone`). Rebuilding while the server runs can leave repos missing for a
   while.
6. Whichever you use stops being a replica: stop the backups that write
   to it, and delete `.conf/replica.json` if it is there (releases from
   v0.8.0 on mark their replicas; see [operations.md](operations.md)).
7. Start the old release with an empty mirrors directory and run the
   post-deploy checks, **a clone included**: `/_readyz` alone doesn't show
   that repos are found. Then set the backup destination again
   (`/_settings/backup`), since the replica has the source's settings. Keep
   the bucket the new release wrote until you have recovered from it what
   you need.

A publish mirror that the new release published to doesn't go on after the
way back: the old release reports `the public branch is at ..., which this
mirror didn't publish` (`public ref` in history mode) and overwrites
nothing.

If your only copy from before the upgrade is a `path:` directory and you run
modules, convert it with the old release, server and modules stopped:
declare it as a bucket (`driver = "local"`, `bucket = "/that/directory"`,
`engine = "redb"`, the same `passphrase`) next to a new non-`redb`
`[buckets.NAME]`, then run

```bash
gitquarry backfill-repo-index --bucket replica --apply
gitquarry backup --bucket replica --with-derived --dest bucket:NAME
```

where `replica` is the name you gave the directory's section. Then go back
using `NAME`.

Never start a binary older than the floor against the live bucket "just
to look": `migrations` guards it, and an old process that did get in
would rewrite new shapes without their new fields.

### If a deploy ends in exit 4 (needs a human)

Nothing is restarted by the script. Read `deploy.log`'s last lines for
the reason (reader floor, unknown revision, a stop or restart that
failed, an interrupt after the flip, or a post-flip failure under
stop-the-world). Then decide manually between the two sections above:
manual rollback to the other colour, or diagnose-forward by starting the
new colour again through the runtime adapter. Do not flip traffic to a
colour you have not seen pass `/_readyz` and smoke.

### Post-incident / audit

Each deploy, rollback and contract migration lands in the audit log
(`server.deploy`, `server.rollback`, `instance.migrate`; see
[deploy-bluegreen.md](deploy-bluegreen.md#audit-trail)), and the first two in
`deploy.log`. Include the `result=` line and the tag in any
incident report.

## What is tested, and what only the host proves

`deploy_bluegreen.rs` exercises the real script, gates, rollback and
module rule with plain processes and a `socat` switch. Not yet exercised
anywhere: Traefik's own behaviour at the flip, `runtime-compose.sh`
against real docker/podman, real module binaries in a deploy, image
archives, MinIO, and a release older than the reader floor's binary —
see the end of [deploy-bluegreen.md](deploy-bluegreen.md#what-the-tests-prove-and-what-they-dont)
and `scripts/deploy/DOCKER-CHECK.md`, the owner's script for the Docker
side.
