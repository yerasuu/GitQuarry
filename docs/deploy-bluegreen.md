# Blue/green deploy (kb #309)

`scripts/deploy/deploy.sh` installs one release on the host it runs on: it
starts the idle colour next to the serving one, gates it, moves traffic, and
drains the old colour. It is phase 1 of the self-deploy chain (kb #294): an
external runner calls it over ssh with a key that can run nothing else.

Building blocks it calls, each with its own contract:
[release-signing.md](release-signing.md) (`verify-release.sh`),
[release-compat.md](release-compat.md) (`gitquarry release-compat`, the reader
floor), `scripts/deploy/README.md` (`smoke.sh`), and
`deploy/docker-compose.bluegreen.yml` (colours, volumes, `stop_grace_period`).
Tested by `crates/gitquarry-server/tests/deploy/deploy_bluegreen.rs`.

## Invocation

```sh
deploy.sh [--config FILE] --tag vX.Y.Z [--stop-the-world] [--watch-minutes N] [--approved-by NAME] [--dry-run]
deploy.sh [--config FILE] --from-ssh
```

| Argument | Meaning |
| --- | --- |
| `--tag vX.Y.Z` | the release; must match `^v[0-9]+\.[0-9]+\.[0-9]+$` |
| `--stop-the-world` | allow a release whose notes declare `compat: stop-the-world`: stop the old colour first (see below) |
| `--watch-minutes N` | the watch window after the flip, 0 to 1440; overrides `WATCH_MINUTES` |
| `--approved-by NAME` | who approved this deploy, for the audit trail: up to 64 of `[A-Za-z0-9._-]`, starting with a letter or digit. Recorded as the caller says it, not verified |
| `--dry-run` | print the plan from the config and the state; fetch, start, write and call nothing |
| `--config FILE` | the operator config, default `/etc/gitquarry/deploy.conf`; never accepted from the remote side |
| `--from-ssh` | take the arguments above from `SSH_ORIGINAL_COMMAND` |

Every option is given at most once; anything else is a usage error. The script
never evaluates an argument, a config value or the remote command.

| Exit | Meaning |
| --- | --- |
| 0 | deployed: the new colour serves and passed the watch window |
| 1 | a gate failed; the old colour kept serving (rolling: it was never touched). Also: another deploy holds the lock |
| 2 | usage or setup error (arguments, config, state); nothing was touched |
| 3 | rolled back: the previous colour serves the previous release again |
| 4 | stopped, needs a human: no automatic way back (reader floor, unknown revision, a restart or stop that failed, an interrupt after the flip, a failure after a stop-the-world flip) |

The last line on stdout is always `deploy: result=<ok|gate-failed|rolled-back|needs-human> exit=N tag=vX.Y.Z active=<colour>`
(usage errors excepted: one line on stderr). Every line also goes, with a
timestamp, to `$STATE_DIR/deploy.log`.

### Restricted ssh key

In the deploy user's `authorized_keys`
([sshd: AUTHORIZED_KEYS FILE FORMAT](https://man.openbsd.org/sshd#AUTHORIZED_KEYS_FILE_FORMAT)):

```
command="/opt/gitquarry/scripts/deploy/deploy.sh --config /etc/gitquarry/deploy.conf --from-ssh",restrict ssh-ed25519 AAAA... deploy-runner
```

The runner then runs `ssh deploy@host -- --tag v0.8.0` (or with `--dry-run`;
the `--` keeps ssh from reading `--tag` as its own option).
With `--from-ssh`, `SSH_ORIGINAL_COMMAND` may hold only `[A-Za-z0-9._= -]`,
is split on spaces with globbing off, and goes through the same grammar
minus `--config` and `--from-ssh`. `restrict` turns off forwarding and the
pty. The runner around that key (users, unit, secrets, rotation) is in
[deploy-runner.md](deploy-runner.md). Install the scripts from the *running* release's checkout, owned by
root: the signers list and the scripts must never come from the release
being installed.

A dropped ssh session does not stop the deploy (it ignores `SIGHUP` and
`SIGPIPE`); read the outcome in `deploy.log` or through `RUNNER_CMD`.
`SIGINT`/`SIGTERM` before the flip stop the new colour and exit 1; after it,
exit 4.

## Steps

Rolling (the default):

1. **Fetch.** With `RELEASE_REMOTE` set, `git fetch` the tag into
   `RELEASE_REPO` (never overwriting a local tag). `FETCH TAG DIR` downloads
   the release dir into a fresh `mktemp -d`, without the `gq-*` files: they
   are signed apart, and step 2 refuses them.
2. **Verify.** `verify-release.sh` on that dir against `SIGNERS`; then the
   runtime's `install` from that same dir.
3. **Compat.** `tag-changelog/vX.Y.Z.md` read from the commit
   `verify-release.sh` vouched for, fed to the new binary's
   `gitquarry release-compat`. `stop-the-world` without `--stop-the-world`
   is refused (exit 1); a missing or invalid declaration too.
4. **Config check.** `gitquarry config check` with the new binary and the
   instance's config: every `env:`/`file:` secret source resolves, file
   modes pass, each bucket opens with its passphrase, the module sections
   are valid, and so are the modules' own configs where the runtime finds
   them: a module that would refuse to start stops the deploy. It writes
   nothing; a bucket with no encryption config yet is reported
   `not initialised` and passes. Any `fail` line (exit 1) refuses the
   release; its `warn` and `fail` lines are shown, never a secret value.
   A release older than the command fails this gate too.
   A module `gitquarry.toml` enables and neither `RUNTIME_MODULES` nor
   `EXTERNAL_MODULES` lists also refuses the release; one listed and not
   enabled is a warning. With an adapter other than `runtime-compose.sh` and
   no `RUNTIME_MODULES` in `deploy.conf`, the first is a warning too.
5. **Data revisions.** `gitquarry migrate` (dry run) with the new binary:
   its data revision and the bucket's reader floor; a binary that can't read
   the bucket fails here. The previous release's revision comes from
   `$STATE_DIR/revisions/<tag>`, else from its own `migrate`, else stays
   unknown (warning: no automatic rollback this time).
6. **Modules.** `stop-modules` the old colour: its modules only, if it has
   any (see Modules below); its core keeps serving.
7. **Start** the idle colour (cleared first) on the new release, with its
   modules.
8. **Ready.** Poll its `/_readyz` until 200, up to `READY_TIMEOUT`.
9. **Smoke.** `smoke.sh` against the colour's direct ports.
10. **Flip** traffic to it; `$STATE_DIR/active` follows.
11. **Drain.** `stop` the old colour (SIGTERM, drain, bounded by
   `STOP_TIMEOUT`). Its release stays installed.
12. **Watch.** Poll the new colour's `/_readyz` every `WATCH_INTERVAL` for
    `WATCH_MINUTES`; `WATCH_FAILURES` failures in a row end the window.

A failure in 1 to 5 exits 1 with the old colour never touched; one in 6
to 10 stops the new colour, gives the old one its modules back
(`start-modules`, then `/_readyz` again if it was ready before) and exits 1,
or 4 when they don't come back. A failure in 12 rolls back when the reader floor allows it:
`min_reader` (read again now, with the new binary, so what the failed
release wrote counts) must not exceed the previous release's data revision
(release-compat.md, rule 5). Then the old colour restarts on its release,
after the new colour's modules stop, and must pass `/_readyz` (no smoke:
it is the release that served until now),
takes the traffic back and the new colour stops: exit 3. Otherwise nothing
is restarted and the script exits 4 with the reason, e.g. `the bucket's
reader floor is 3, above v0.6.1's data revision 2: only a backup goes back`.

### Stop-the-world short cut

`--stop-the-world` is the documented short stop for a release that can't run
next to the previous one (release-compat.md): after steps 1 to 5 it stops
the old colour first, modules included (downtime starts), then 7 to 10 as
above. A gate failure
then stops the new colour and restarts the old one if the reader floor
allows it (exit 3), else exits 4. A failure in the watch window after such a
flip never rolls back on its own (exit 4): the previous release may not
read what the new one wrote, and the reader floor only records some of
that. Contract migrations stay the operator's step
(`gitquarry migrate --contract --apply --previous-release-retired`, with the
serving colour and its modules stopped for a minute).

v0.8.0 is such a release, and v0.7.0 enforces the floor. It goes above v0.7.0's
revision with the first push, LFS upload or release file (the smoke test's own
push is one), or already when the new colour starts if the instance has
`[artifacts]`; from then on a failed gate
exits 4, and the only way back is a replica that v0.7.0 made and can still open.
Make one right before the deploy, to a destination of its own, and point the
scheduled backup elsewhere: v0.8.0 refuses to back up to a replica that this
would shut v0.7.0 out of, unless told to with `--raise-replica-floor`
([what to do](self-update-concept.md#rollback-blocked-by-the-reader-floor)).
Its `gitquarry migrate --contract` seals old objects again, which is optional and
can wait for as long as you like. It needs a stop of its own.

## Configuration

`deploy.conf`: one `KEY=value` per line, `#` comments, the value literal to
the end of the line (no quotes, no expansion). Unknown keys are refused. The
file must not be readable or writable by everyone, or `deploy.sh` refuses it
(exit 2); it may hold the smoke credentials, so keep it `0600` and owned by
the deploy user.

| Key | Default | Meaning |
| --- | --- | --- |
| `STATE_DIR` | required | the state below |
| `RUNTIME` | required | the runtime adapter (absolute path) |
| `FETCH` | required | `FETCH TAG DIR` puts the release's files in `DIR` |
| `RELEASE_REPO` | required | git dir holding the release tags |
| `RELEASE_REMOTE` | empty | fetch the tag from this remote first |
| `SIGNERS` | required | operator-managed signers list |
| `BLUE_WEB`, `GREEN_WEB` | `http://127.0.0.1:8080`, `:8081` | each colour's direct web port |
| `BLUE_SSH`, `GREEN_SSH` | `127.0.0.1:2222`, `:2223` | each colour's direct ssh port |
| `READY_TIMEOUT` | 180 | seconds for `/_readyz` |
| `WATCH_MINUTES`, `WATCH_INTERVAL`, `WATCH_FAILURES` | 10, 15, 3 | the watch window |
| `STOP_TIMEOUT` | 200 | seconds for a `stop` (above `stop_grace_period`, 150 s) |
| `RUNTIME_TIMEOUT` | 600 | seconds for any other adapter or fetch call |
| `SMOKE_REPO`, `SMOKE_HOST_KEY_FILE`, `SMOKE_USER`, `SMOKE_TIMEOUT` | required, empty, `git`, 30 | smoke.sh's arguments |
| `SMOKE_WEB_UI` | `yes` | `no` for an instance with `[web] enabled = false`: smoke.sh runs with `--no-web-ui` |
| `SMOKE_SSH_KEY`, `SMOKE_HTTP_TOKEN`, `SMOKE_HTTP_USER`, `SMOKE_HTTP_PASSWORD` | from the environment | smoke.sh's credentials; passed to smoke.sh only |
| `AUDIT_CMD`, `RUNNER_CMD` | empty | the hooks below |
| `EXTERNAL_MODULES` | empty | enabled modules that run outside the adapter (see Modules); any of `tracker`, `artifacts`, `federation`, comma-separated, none also in `RUNTIME_MODULES` (exit 2) |
| `RUNTIME_*` | | exported as they are to the adapter and `FETCH` |

Nothing is printed with `set -x`, no environment is dumped, the smoke
credentials never reach another command, and captured output is shown with
the token, password and key path replaced by `***`.

## State

| Path | Content |
| --- | --- |
| `active` | `blue` or `green`: the colour that serves |
| `blue.tag`, `green.tag` | the release each colour last ran |
| `revisions/vX.Y.Z` | that release's data revision |
| `deploy.log` | every line printed, timestamped |
| `lock/` | held during a deploy (`pid` inside); remove it by hand only if no deploy runs |

Bootstrap, once, by hand: write the serving colour to `active` and its tag
to `<colour>.tag`. Write `revisions/<tag>` too when the running release's
`gitquarry migrate` prints no `data version X of Y, reader floor N` line
(0.6.1 and earlier): 2 for 0.6.0 and 0.6.1 (release-compat.md, revision
table). Without it the first deploy has no automatic rollback.

## Runtime adapter

`RUNTIME VERB ARGS...`, exit 0 on success, output only shown on failure:

| Verb | Contract |
| --- | --- |
| `install TAG DIR` | make the verified release in `DIR` runnable; never remove an earlier one |
| `start COLOUR TAG` | start `COLOUR` on `TAG` with its own mirrors and cache dir (the instance lock refuses a shared one), and its modules on the same release; return once launched |
| `stop COLOUR` | SIGTERM core and modules, wait for the drain, return once they are gone; succeed when nothing runs |
| `stop-modules COLOUR` | as `stop`, for `COLOUR`'s modules only; its core keeps running; succeed when there are none |
| `start-modules COLOUR TAG` | start `COLOUR`'s modules on `TAG` next to its running core; leave one that runs alone; succeed when there are none |
| `flip COLOUR` | send every new connection to `COLOUR`; connections already open stay where they are |
| `run COLOUR TAG ARGS...` | run `gitquarry ARGS` of release `TAG` with the instance's config, stdin passed through, without serving (`release-compat /dev/stdin`, `config check`, `migrate`, `record-deploy`) |

`scripts/deploy/runtime-compose.sh` implements it over
`deploy/docker-compose.bluegreen.yml`: `install` loads `gitquarry-image.tar`
from the release dir (a `docker save` of `gitquarry:X.Y.Z`), `start`/`stop`
are `compose --profile COLOUR up -d`/`stop` (plus the `RUNTIME_MODULES`
services under `--profile modules-COLOUR`, recreated on start so they join
the new core's namespace), `stop-modules`/`start-modules` the same for the
module services alone, `run` is `compose run --rm -T`,
and `flip` rewrites a [Traefik file provider](https://doc.traefik.io/traefik/providers/file/)
file with one router, `priority: 10000` (above the label routers' default,
[router priority](https://doc.traefik.io/traefik/routing/routers/#priority)),
pointing at `gitquarry-COLOUR@docker`. Its settings are `RUNTIME_ENGINE`,
`RUNTIME_COMPOSE_FILE`, `RUNTIME_PROJECT`, `RUNTIME_TRAEFIK_FILE`,
`RUNTIME_HOST` and `RUNTIME_MODULES` in `deploy.conf`. ssh is not behind Traefik yet (kb #314):
each colour publishes its own ssh port, and clients follow whichever one the
operator gives them.

## Audit trail

At its end each deploy adds entries to the instance's audit trail
(`/_audit`), through the runtime's `run COLOUR TAG record-deploy ...`:

| Action | Target | Detail |
| --- | --- | --- |
| `server.deploy` | the release asked for | `result=` as in the last line, `previous=` the release that served, `digest=` the sha256 of its signed `SHA256SUMS` (absent when it failed before verifying), `approved_by=` when `--approved-by` was given |
| `server.rollback` | the release gone back to | `result=ok`, or `needs-human` when the way back failed too; `previous=` the release that failed |

A rolled-back deploy leaves both. A dry run, a usage error and a deploy
refused by the lock leave none. The entry is written by the serving
release until the new one has read the bucket's data version, and by the new
one from then on; a release older than `record-deploy`, or a bucket that is
down, gives a `warning:` line and never changes the outcome. The actor is
who ran `deploy.sh`: its `GITQUARRY_ACTOR`, else `SUDO_USER`, else its user
name (the deploy user under `--from-ssh`, where `approved_by` names the
person). `deploy.sh` sets `GITQUARRY_ACTOR` for `run`, and an adapter that
starts a container must pass it in. `gitquarry record-deploy` takes only release tags, a digest, a
fixed set of results and a name, so no credential fits in an entry.
`gitquarry migrate --contract --apply` records `instance.migrate` itself.

## Hooks

For the operator's own tools, only called here:

- `hook_audit` → `AUDIT_CMD EVENT key=value...` at each step: `start`,
  `verified`, `stop`, `stop-modules`, `start-colour`, `gates-passed`,
  `flipped`, `drained`, `watch-failed`, `rollback`, `finish`. No secret is ever an argument. A
  failing hook is a warning, never a failed deploy.
- `hook_runner` → `RUNNER_CMD CODE RESULT TAG` once at the end, for a runner
  that isn't the ssh client. The ssh client reads the exit status and the
  `result=` line.

## Modules

An instance with `[tracker]`, `[artifacts]` or `[federation]` deploys
blue/green too, with one rule: **two releases of a module never run at once.** A rolling deploy
stops the serving colour's modules (only them: its core keeps serving git
and the web UI) before it starts the new colour with its own modules.

### Why: two module processes on one bucket (kb #373)

Same release, two processes: safe by construction.

- Neither module keeps state outside the bucket that another process can
  make wrong (for deletes, see the last point), except the tracker's list of a
  repo's issues, which can be up to 10 seconds behind the other process but
  never shows an issue it has made confidential: each
  builds a plain backend, no write spool and no cache (`gitquarry-tracker/src/main.rs`
  and `gitquarry-artifacts/src/main.rs`, `gitquarry_config::open_bucket` then
  `get_or_create_cipher`), so nothing local is shared or locked.
- Every read-modify-write is a compare-and-swap on the object's etag. The
  tracker: issue, comment, milestone and board puts take `expected_etag`
  (`storage/issues.rs` `put_issue`, `domain/board.rs`), the number
  counters are a get and a put on its etag (`issues.rs`, `milestones.rs`),
  index entries go through `Collection::update`
  (`storage/issue_index.rs` `update_issue_links`), and the index
  reconcile is written for two writers on one issue
  (`domain/issue/index.rs` `reconcile`), with pending markers so a reader
  never trusts an entry mid-write (`IndexState::trusted`). Artifacts: quota
  usage and version counts go through `storage/cas.rs` `update`, a
  time-bounded CAS loop (`storage/quota.rs` module docs: concurrent
  publishes never lose an update).
- Deleting packages: to decide whether a blob is still used, artifacts keeps
  what each version record says in memory (`storage/reclaim.rs`
  `StoredVersions`). A publish leaves its process's claim in
  `artifacts/quota/claim/current`, and a delete that finds another claim than
  the one it read the records under reads them all again. While two processes
  publish, deletes are slower for it; if the records can't be read within two
  minutes, or the claim can't be read, the blobs stay stored and charged. No
  process holds the bucket: one that is killed never keeps another from
  starting, publishing or deleting, except for the blobs it was reclaiming
  (up to 10 minutes). Tested with two real processes by
  `crates/gitquarry-artifacts/tests/service/two_processes.rs`.

`gitquarry-federation` has not been analysed for two processes on one bucket,
and the deploy needs no such analysis: the rule above never lets two run.

Two releases, one process each: not proven, and refused here.

- The modules check the reader floor (release-compat.md, rule 5) since 0.8.0,
  and only when they start (`gitquarry_config::open_module_cipher`): one that is
  running when the floor goes up carries on, and those of 0.7.0 never look.
- Records are serde structs without `deny_unknown_fields` or a catch-all:
  an older module that rewrites an object a newer one wrote drops the new
  fields with a valid CAS (the same loss release-compat.md lists for
  0.6.1's core against 0.7.0's tracker fields).
- A `gitquarry-artifacts` from before package deletion (0.7.0 and earlier)
  makes no claim and waits for no reclaim when it publishes, so a newer one
  deleting on the same bucket could remove a blob it is about to reuse.
- The tracker's issue index names its own layout (`issue_index.rs`,
  `BUILT_NAME = "built-v1"`, "an index built by another version reads as
  not built and is rebuilt"). Two layouts on one bucket would each see the
  other's index as unbuilt and rebuild over it.
- The `compat:` line of a release is a statement about core's data and the
  loopback contract (release-compat.md); nothing checks it against module
  records.

### How the pieces fit

- **Ports and binds.** Each colour's modules run in that colour's network
  namespace (`network_mode: service:gitquarry-COLOUR` in
  `deploy/docker-compose.bluegreen.yml`), as in `docker-compose.yml`. So
  `internal_bind` (loopback only: `require_loopback` in
  `gitquarry-core/src/config/mod.rs`), `tracker_url`, `artifacts_url`,
  `federation_url` and the modules' `listen` and `core_internal_url` hold the same values for
  both colours and one shared `gitquarry.toml` and module file each. A
  runtime without namespaces (the test adapter) gives each colour its own
  ports instead, e.g. with `GITQUARRY__TRACKER__INTERNAL_BIND` and
  `GITQUARRY__TRACKER__TRACKER_URL`.
- **Periodic work.** Both colours run the scheduled backup's check and the
  mirror sweep while they overlap. A lease in the bucket (`.conf/leases/`,
  `gitquarry-core/src/lease.rs`) lets one of them run a due backup and one
  at a time sync a repo's mirrors, and the old colour starts neither once
  it is unready; see operations.md.
- **Tokens.** One `internal_token` per module, the same in both colours:
  each core only ever reaches its own colour's loopback, so a token never
  crosses colours. A rotation (secret-rotation.md) is unchanged.
- **Release and wire version.** A colour's modules run that colour's
  image, so core and module are always one release; the wire header
  (`gitquarry-wire` `WIRE_PROTOCOL_VERSION`, `ipc::wire_version_matches`)
  would turn a mix into a 409.
- **Readiness.** Core's `/_readyz` polls each configured module's
  `/_internal/health` with its token and wire header
  (`gitquarry-core/src/readiness.rs`, `run_checks`, `check_module`) and
  answers `503 not ready: module:<name>` while one is down. So the new
  colour passes the gate only with its modules up, and the old colour
  answers 503 from the moment its modules stop.

### What it costs

From `stop-modules` to the flip (start, `/_readyz`, smoke) the old colour
serves git over ssh and HTTP and the web UI, but its issue, board,
milestone, package and federation routes fail (peers' requests included).
Federation's gossip table lives in memory, so the new process fills it again
from `seed_peers` and its ticks. With a Traefik health check on
`/_readyz` the old colour drops out of rotation at that moment instead, and
everything answers 503 until the flip. Either way the window lasts as
long as the new colour takes to pass its gates. A gate failure brings the old colour's modules back
(`start-modules`) and waits for its `/_readyz` again when it was ready
before the deploy; a failure there is exit 4.

### Setting it up

1. `deploy.conf`: `RUNTIME_MODULES=` with the modules the instance runs, any
   of `tracker`, `artifacts` and `federation`, comma-separated (the adapter
   rejects anything else). An enabled module that runs outside the adapter (on
   another host, or as a service of its own) goes in `EXTERNAL_MODULES`
   instead. No deploy starts, stops, upgrades or rolls back such a module:
   that is the operator's, including never running two releases of it at once,
   and both colours must be able to reach it. Do not run it as one of the
   compose file's module services, which `stop` and `stop-modules` stop
   whether listed or not.
2. Their `gitquarry-tracker.toml`, `gitquarry-artifacts.toml` and
   `gitquarry-federation.toml` next to `gitquarry.toml`, as for
   `docker-compose.hub.yml`; `gitquarry.toml` holds the matching sections with the same
   `internal_token`.
3. Bootstrap the serving colour with its modules:
   `docker compose -f deploy/docker-compose.bluegreen.yml --profile blue
   --profile modules-blue up -d gitquarry-blue gitquarry-tracker-blue`
   (plus `gitquarry-artifacts-blue` and `gitquarry-federation-blue`, as
   configured).

## What the tests prove, and what they don't

`deploy_bluegreen.rs` runs the real script, `verify-release.sh`, `smoke.sh`
and two real `gitquarry` processes on one local `files` bucket, with signed
releases made by `make-provenance.sh` and `sign-release.sh` and throwaway
keys. Its runtime adapter starts plain processes, and a `socat` switch that
reads the target port per connection stands in for the proxy:

- a good release takes over while `git ls-remote` loops over ssh and HTTP
  through the switch, without one failed call; the old process is gone and
  its release kept;
- a config the new release's `gitquarry config check` rejects (a passphrase
  that doesn't open the bucket) stops the deploy before `migrate` or any
  start, naming neither passphrase;
- an enabled module that `RUNTIME_MODULES` leaves out stops it at the same
  point, and a listed one that isn't enabled only warns;
- an enabled module in `EXTERNAL_MODULES` passes that check and is left running
  through a good deploy (`deploy_script.rs` covers an unknown name and one in
  both lists);
- a release whose `/_readyz` answers 503 (a configured tracker that is down)
  is stopped before the flip, the old colour kept serving;
- a crash in the watch window rolls back to the old colour;
- a crash in the watch window with the reader floor above the old release's
  revision stops with exit 4 and restarts nothing;
- a `stop-the-world` release is refused without the flag and deployed with
  it, the old colour stopped first;
- with a tracker per colour (a fake behind `socat` that answers core's
  health probe, 503 for the broken release, and each colour's core on its
  own `[tracker]` ports): the old colour's tracker stops before the new
  colour starts; a failed gate restarts it and the old colour is ready
  again; a rollback stops the new colour's tracker before the old colour
  starts; and in all three no tracker ever starts while the other colour's
  runs;
- a deploy, a failed gate and a rollback each leave their entries in the
  bucket's audit trail;
- `--dry-run`, also through `--from-ssh`, writes and calls nothing;
- bad arguments, a bad `SSH_ORIGINAL_COMMAND` and a missing config exit 2.

`runtime_compose.rs` runs `runtime-compose.sh` with a fake `podman` that only
records its calls: which services each verb names, on which image and in what
order (an old colour's module containers removed before its core is
recreated), and that the compose file defines every one of them.

Run once by hand, not by any test: a deploy with `runtime-compose.sh` over
podman and signed throwaway releases. A good deploy, a gate failed by a broken
tracker and a rollback passed.

Not run anywhere: Traefik (the file-provider flip, its health checks, how it
treats connections open at the flip), real Docker, the federation services in
a deploy, MinIO or S3, and a release older than the reader floor's binary. The
switch proves the script's ordering (flip before drain,
no listener closed under clients), not Traefik's behaviour.
