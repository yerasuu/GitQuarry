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
Tested by `crates/gitquarry-server/tests/deploy_bluegreen.rs`.

## Invocation

```sh
deploy.sh [--config FILE] --tag vX.Y.Z [--stop-the-world] [--watch-minutes N] [--dry-run]
deploy.sh [--config FILE] --from-ssh
```

| Argument | Meaning |
| --- | --- |
| `--tag vX.Y.Z` | the release; must match `^v[0-9]+\.[0-9]+\.[0-9]+$` |
| `--stop-the-world` | allow a release whose notes declare `compat: stop-the-world`: stop the old colour first (see below) |
| `--watch-minutes N` | the watch window after the flip, 0 to 1440; overrides `WATCH_MINUTES` |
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
With `--from-ssh`, `SSH_ORIGINAL_COMMAND` may hold only `[A-Za-z0-9.= -]`,
is split on spaces with globbing off, and goes through the same grammar
minus `--config` and `--from-ssh`. `restrict` turns off forwarding and the
pty. Install the scripts from the *running* release's checkout, owned by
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
   the release dir into a fresh `mktemp -d`.
2. **Verify.** `verify-release.sh` on that dir against `SIGNERS`; then the
   runtime's `install` from that same dir.
3. **Compat.** `tag-changelog/vX.Y.Z.md` read from the commit
   `verify-release.sh` vouched for, fed to the new binary's
   `gitquarry release-compat`. `stop-the-world` without `--stop-the-world`
   is refused (exit 1); a missing or invalid declaration too.
4. **Config check.** `gitquarry config check` with the new binary and the
   instance's config: every `env:`/`file:` secret source resolves, file
   modes pass, each bucket opens with its passphrase, the module sections
   are valid. It writes nothing; a bucket with no encryption config yet is
   reported `not initialised` and passes. Any `fail` line (exit 1) refuses
   the release; its `warn` and `fail` lines are shown, never a secret value.
   A release older than the command fails this gate too.
5. **Data revisions.** `gitquarry migrate` (dry run) with the new binary:
   its data revision and the bucket's reader floor; a binary that can't read
   the bucket fails here. The previous release's revision comes from
   `$STATE_DIR/revisions/<tag>`, else from its own `migrate`, else stays
   unknown (warning: no automatic rollback this time).
6. **Start** the idle colour (cleared first) on the new release.
7. **Ready.** Poll its `/_readyz` until 200, up to `READY_TIMEOUT`.
8. **Smoke.** `smoke.sh` against the colour's direct ports.
9. **Flip** traffic to it; `$STATE_DIR/active` follows.
10. **Drain.** `stop` the old colour (SIGTERM, drain, bounded by
   `STOP_TIMEOUT`). Its release stays installed.
11. **Watch.** Poll the new colour's `/_readyz` every `WATCH_INTERVAL` for
    `WATCH_MINUTES`; `WATCH_FAILURES` failures in a row end the window.

A failure in 1 to 8 stops the new colour and exits 1; the old one was never
touched. A failure in 11 rolls back when the reader floor allows it:
`min_reader` (read again now, with the new binary, so what the failed
release wrote counts) must not exceed the previous release's data revision
(release-compat.md, rule 5). Then the old colour restarts on its release,
must pass `/_readyz` (no smoke: it is the release that served until now),
takes the traffic back and the new colour stops: exit 3. Otherwise nothing
is restarted and the script exits 4 with the reason, e.g. `the bucket's
reader floor is 3, above v0.6.1's data revision 2: only a backup goes back`.

### Stop-the-world short cut

`--stop-the-world` is the documented short stop for a release that can't run
next to the previous one (release-compat.md): after steps 1 to 5 it stops
the old colour first (downtime starts), then 6 to 9 as above. A gate failure
then stops the new colour and restarts the old one if the reader floor
allows it (exit 3), else exits 4. A failure in the watch window after such a
flip never rolls back on its own (exit 4): the previous release may not
read what the new one wrote, and the reader floor only records some of
that. Contract migrations stay the operator's step
(`gitquarry migrate --contract --apply --previous-release-retired`).

## Configuration

`deploy.conf`: one `KEY=value` per line, `#` comments, the value literal to
the end of the line (no quotes, no expansion). Unknown keys are refused. The
file must not be world-writable; it may hold the smoke credentials, so keep
it `0600` and owned by the deploy user.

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
| `SMOKE_SSH_KEY`, `SMOKE_HTTP_TOKEN`, `SMOKE_HTTP_USER`, `SMOKE_HTTP_PASSWORD` | from the environment | smoke.sh's credentials; passed to smoke.sh only |
| `AUDIT_CMD`, `RUNNER_CMD` | empty | the hooks below |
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
| `start COLOUR TAG` | start `COLOUR` on `TAG` with its own mirrors and cache dir (the instance lock refuses a shared one); return once launched |
| `stop COLOUR` | SIGTERM, wait for the drain, return once it is gone; succeed when it isn't running |
| `flip COLOUR` | send every new connection to `COLOUR`; connections already open stay where they are |
| `run COLOUR TAG ARGS...` | run `gitquarry ARGS` of release `TAG` with the instance's config, stdin passed through, without serving (`release-compat /dev/stdin`, `config check`, `migrate`) |

`scripts/deploy/runtime-compose.sh` implements it over
`deploy/docker-compose.bluegreen.yml`: `install` loads `gitquarry-image.tar`
from the release dir (a `docker save` of `gitquarry:X.Y.Z`), `start`/`stop`
are `compose --profile COLOUR up -d`/`stop`, `run` is `compose run --rm -T`,
and `flip` rewrites a [Traefik file provider](https://doc.traefik.io/traefik/providers/file/)
file with one router, `priority: 10000` (above the label routers' default,
[router priority](https://doc.traefik.io/traefik/routing/routers/#priority)),
pointing at `gitquarry-COLOUR@docker`. Its settings are `RUNTIME_ENGINE`,
`RUNTIME_COMPOSE_FILE`, `RUNTIME_PROJECT`, `RUNTIME_TRAEFIK_FILE` and
`RUNTIME_HOST` in `deploy.conf`. ssh is not behind Traefik yet (kb #314):
each colour publishes its own ssh port, and clients follow whichever one the
operator gives them.

## Hooks (seams for kb #311 and #312)

Not implemented here, only called:

- `hook_audit` → `AUDIT_CMD EVENT key=value...` at each step: `start`,
  `verified`, `stop`, `start-colour`, `gates-passed`, `flipped`, `drained`,
  `watch-failed`, `rollback`, `finish`. No secret is ever an argument. A
  failing hook is a warning, never a failed deploy.
- `hook_runner` → `RUNNER_CMD CODE RESULT TAG` once at the end, for a runner
  that isn't the ssh client. The ssh client reads the exit status and the
  `result=` line.

## Modules

`deploy/docker-compose.bluegreen.yml` runs core only: the tracker and the
artifacts registry are not covered, so an instance that uses them cannot be
deployed with this script yet. Why, and what is open:

- The module services of `deploy/docker-compose.yml` (profile `modules`)
  share core's network namespace because everything between them is
  loopback. Per colour that means two more services each (`network_mode:
  service:gitquarry-COLOUR`) and `config check`, `/_readyz` and `smoke.sh`
  would have to wait for them: `/_readyz` fails while a configured module is
  down, so a colour whose `gitquarry.toml` has `[tracker]` or `[artifacts]`
  never passes the gate without them.
- The runtime adapter starts and stops only `gitquarry-COLOUR`
  (`up -d --no-deps`, `stop`); it would need the module services in
  `start`, `stop` and `run`, and a module must run the same release as its
  colour (artifacts-concept.md), so each colour needs its own module
  containers on its own image tag.
- During the overlap the old and the new colour would each run a module
  against the same bucket. Whether two tracker or artifacts processes may
  write one bucket at once, and across two releases, is not established
  (the tracker's index and relation writes are read-modify-write), so
  nothing here assumes it. A safe plan needs that settled first, probably
  with a stop-the-world step for the modules.

Until then, an instance with modules runs `deploy/docker-compose.yml
--profile modules` (a restart-style deploy), or the operator stops the
modules and removes their sections before a blue/green deploy. For the
plain compose file, each module needs `gitquarry-tracker.toml` or
`gitquarry-artifacts.toml` next to `gitquarry.toml`, and `gitquarry.toml`
needs the matching section with the same `internal_token` (README, Docker).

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
- a release whose `/_readyz` answers 503 (a configured tracker that is down)
  is stopped before the flip, the old colour never touched;
- a crash in the watch window rolls back to the old colour;
- a crash in the watch window with the reader floor above the old release's
  revision stops with exit 4 and restarts nothing;
- a `stop-the-world` release is refused without the flag and deployed with
  it, the old colour stopped first;
- `--dry-run`, also through `--from-ssh`, writes and calls nothing;
- bad arguments, a bad `SSH_ORIGINAL_COMMAND` and a missing config exit 2.

Not run anywhere: Traefik (the file-provider flip, its health checks, how it
treats connections open at the flip), `runtime-compose.sh`, docker or podman
compose, image archives, MinIO or S3, and a release older than the reader
floor's binary. The switch proves the script's ordering (flip before drain,
no listener closed under clients), not Traefik's behaviour.
