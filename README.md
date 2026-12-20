# GitQuarry

A self-hosted git forge whose only storage is an object bucket. One binary
serves `ssh://`, git smart-HTTP and a web UI over the same S3-compatible
bucket — no database, no separate git server, and nothing leaves the process
unencrypted.

> **Pre-alpha.** Formats and flags still move between versions. Run it against
> a bucket you can afford to lose.

## What it offers

- **Git hosting on object storage** — multi-repo, one repo per requested path
  under the bucket's `repos/` prefix. Real `git upload-pack`/`receive-pack`
  are exec'd, so protocol negotiation stays git's; concurrent pushes are
  resolved with compare-and-swap on the refs object. Git LFS (batch API,
  locks), instance-signed merge commits, CODEOWNERS.
- **Two transports, no surprises** — `ssh://` with pubkey auth and git
  smart-HTTP with basic auth, both on the same per-repo permission model.
  There is no `git://` daemon and no direct-to-bucket remote helper.
- **Encrypted at rest, always** — XChaCha20Poly1305 under an Argon2id-derived
  per-bucket key. Mandatory, with no opt-out; the storage provider sees object
  names and nothing else. Deleting a user, revoking a personal or federation
  access token, or unlinking a peer credential also purges the sealed copy the
  storage keeps of the deleted record, so no password hash, TOTP seed or token
  outlives its deletion. Copies left by deletions made before that purge stay
  until the next deletion in the same collection (for peer credentials and
  mirrors, of the same user or repo); `gitquarry fsck --archived-credentials`
  counts them per collection without touching anything, and with `--apply`
  forgets them and counts again, exiting 1 if any copy is left.
- **Web UI** — summary, refs, tree, blob with syntax highlighting, log, commit
  diff, compare, blame, stats, activity feed, releases with assets, per-repo
  settings. Markdown with fenced highlighting and GitHub-style alerts, where
  `#N` links issue N and `!N` merge request N of the same repo (only
  `closes #N` closes anything on merge); Atom feeds and patch/rawdiff/snapshot
  exports; light/dark themes; English and Spanish. Server-rendered, with
  JavaScript as progressive enhancement only.
- **Merge requests** — reviews, inline comments, required reviewers, merge /
  squash / rebase / fast-forward, and conflict reports that hand you the
  commands to resolve locally. With the tracker on, a merged MR closes the
  issues its title or description names (`closes #N`, `fixes #N`,
  `resolves #N`) only when it merges into the default branch, as on GitHub;
  the repo's settings (required reviewers page) can make a merge into any
  branch close them too.
- **Accounts and permissions** — SSH keys, password and OIDC login, passkeys
  (a physical security key, or the device, a password manager or wallet, or
  a phone) to sign in alone or in place of the code, TOTP two-factor with
  recovery codes, personal access tokens, GPG keys, groups with direct
  members and nested subgroups, a five-tier permission ladder
  (guest/reporter/developer/maintainer/owner), and public/limited/private/
  unlisted repo visibility. An unlisted repo is left out of the index,
  search, profiles, group pages and federation, and its pages carry
  `noindex`, but anyone with its URL can read and clone it without signing
  in: its name can be guessed, so it is not a secret. A repo set to unlisted
  can't be read by an earlier version (its config fails to load), so set it
  back to another visibility before downgrading.
- **Repo management** — create, fork, star, watch, topics, archive, transfer
  between namespaces, protected branches and tags, signed-commit enforcement,
  default-branch selection, and instance-wide search over filenames and commit
  messages.
- **External mirrors** — push to, pull from or sync both ways with GitHub,
  GitLab or Codeberg, optionally limited to branches matching glob patterns,
  with two-way merge request sync. Pulled refs pass the same checks as a
  push.
- **Federation (optional)** — a separate `gitquarry-federation` process for
  peer discovery, browsing and forking repos from other instances,
  cross-instance merge requests and fine-grained tokens.
- **Issues, boards and milestones (optional)** — a separate
  `gitquarry-tracker` process behind the repo pages, enabled by `[tracker]`.
- **Package registry (optional)** — a separate `gitquarry-artifacts` process
  serving raw files and an npm registry at `/_packages/<namespace>/...`, with
  per-owner quotas and token scopes, enabled by `[artifacts]`.
- **Ops** — audit log, `/_healthz`, `/_readyz` and `/_metrics`, server settings editable
  from the UI with conflict detection, scheduled backups (bucket replica plus
  config snapshots), automatic data migrations, idle- and size-based mirror
  eviction, graceful shutdown.

Storage drivers: S3, Cloudflare R2 and a local filesystem directory.

## Quick start

### Docker

```bash
cp deploy/gitquarry.minio-test.toml.example gitquarry.toml   # then edit it
echo GITQUARRY_VERSION=0.7.0 > deploy/.env                    # the release to run
docker compose -f deploy/docker-compose.yml up -d gitquarry
```

The image comes from Docker Hub (`yerasuu/gitquarry`); to run a build of your
own, see the header of `deploy/docker-compose.yml`.

Signing in over plain HTTP, such as `http://<server IP>:8080` on a LAN, fails
with "invalid or expired CSRF token" once the instance's public URL starts
with `https://`: every cookie then carries `Secure` and the browser drops it
on a plain-HTTP address, so the login form never finds its cookie. Sign in
through the HTTPS address, or through an ssh tunnel to `http://localhost:8080`
(Chrome and Firefox accept `Secure` cookies on `localhost`; Safari does not).

Ports: `8080` for the web UI and smart-HTTP, `2222` for SSH. The image also
carries `gitquarry-tracker`, `gitquarry-artifacts` and `gitquarry-federation`;
a module runs only if you start it and configure its section.

Two named volumes keep state across `docker compose up --force-recreate`:

| Volume | Mounted at | Holds |
|---|---|---|
| `gitquarry-spool` | `/var/lib/gitquarry` | s3db write spool (`resilience.local_dir`): writes accepted but not yet in S3 |
| `gitquarry-mirrors` | `/var/cache/gitquarry` | local mirror cache (`--mirrors-dir`), refillable from S3 |

The compose file sets `XDG_DATA_HOME` and `XDG_CACHE_HOME` so the built-in
defaults land there: the spool is `/var/lib/gitquarry/gitquarry/<bucket>` and
the mirrors `/var/cache/gitquarry/gitquarry/mirrors/<bucket>`. To pin them in
`gitquarry.toml` instead (paths are inside the container):

```toml
# [buckets.<name>.resilience]
# local_dir = "/var/lib/gitquarry/gitquarry/<name>"
# and, as a flag: --mirrors-dir /var/cache/gitquarry/gitquarry/mirrors/<name>
```

The image runs as an unprivileged user, uid/gid `10001`, never as root:

- `gitquarry.toml` (and `gitquarry-tracker.toml`, `gitquarry-artifacts.toml`,
  any `file:` secret) is bind-mounted read-only and must be readable by uid
  10001 on the host: `sudo chown 10001:10001 gitquarry.toml && sudo chmod 600
  gitquarry.toml`. Mode 0640 with group 10001 also works, but the server logs a
  warning for a config holding literal secrets that its group can read. The
  file stays on the host, never in the image. An unreadable file stops the
  start with `couldn't read config … no read permission`.
- New volumes come up owned by 10001 (Docker copies the image directory's
  ownership into an empty named volume). Volumes an image before 0.7.0 wrote
  as root keep root ownership: stop the containers and chown them once, from
  the new image, before starting it:

  ```bash
  docker compose -f deploy/docker-compose.yml down   # never -v
  # blue/green: gitquarry-spool gitquarry-mirrors-blue gitquarry-mirrors-green
  for v in gitquarry-spool gitquarry-mirrors; do
    docker run --rm --user 0:0 --entrypoint chown -v "$v:/v" gitquarry:0.7.0 -R 10001:10001 /v
  done
  ```

  A spool or mirrors directory uid 10001 can't write stops the start with
  `the spool directory … is not writable by the user this server runs as`
  (`mirrors` likewise) instead of failing the first push.
- The setup wizard can't write `/app/gitquarry.toml` inside the image: create
  the file on the host and mount it.

Recreating the container without the spool volume loses queued writes that
have not reached S3 yet. Never `docker compose down -v` a real deployment.
Lose only the mirrors volume and the cost is re-downloading mirrors.

`stop_grace_period` is 150 s: Docker kills after 10 s by default, which cuts
clones and pushes in flight. On SIGTERM the server stays up but unready for
`shutdown_unready_secs` (5 s), drains for up to `shutdown_grace_secs` (120 s)
and gives forced ssh disconnects 5 s (see [Running](#running)): 130 s at the
defaults, so 150 s leaves 20 s of margin. Raise the stop timeout with either
setting, or Docker kills the drain halfway.

The image `HEALTHCHECK` runs `gitquarry healthcheck`, which GETs `/_readyz`
on port 8080 (see [Health endpoints](#health-endpoints)). The container reads
unhealthy while the setup wizard runs and from the first SIGTERM on.

To run the tracker and the package registry, create `gitquarry-tracker.toml`
and `gitquarry-artifacts.toml` next to `gitquarry.toml` (from
`gitquarry-tracker.toml.example` and `gitquarry-artifacts.toml.example`), add
`[tracker]` and/or `[artifacts]` to `gitquarry.toml` with the same
`internal_token` as each module file; the compose file starts both modules with core:

```bash
docker compose -f deploy/docker-compose.yml up -d
```

Each module is a sibling container in core's network namespace, because
module and core talk over loopback only: the module's `listen` and
`core_internal_url` must match core's `tracker_url`/`artifacts_url` and
`internal_bind`. The compose file has no profile for them: to run core alone,
start only that service (`up -d gitquarry`). After recreating `gitquarry`, recreate the modules too
(`up -d --force-recreate`): they stay attached to the old namespace.
Core's `/_readyz` is 503 while a configured module is down. The module config
files are in `.dockerignore`, so they never enter an image layer; federation
is not part of the compose file.

For blue/green, use `deploy/docker-compose.bluegreen.yml` instead (profiles
`blue` and `green`). Both colours share the spool volume: each process spools
to its own locked file, and a survivor replays what the other left queued
about a minute after it exits. Each colour has its own cache volume, holding
its mirrors and any on-disk s3db cache: the server locks
`<mirrors dir>/.instance.lock` and `<cache dir>.lock` while it runs, and a
second server pointed at either refuses to start. The lock is `flock`, so it
holds across containers on one host but not on NFS or across hosts. Only HTTP goes through Traefik: ssh is published on a host port per
colour (2222 blue, 2223 green) until the ssh relay (#314) exists. The flip
between colours is the deploy script's job (#309), not the compose file's.
Each colour runs its own tracker and registry on its own release under the
`modules-blue`/`modules-green` profiles (`RUNTIME_MODULES` for the deploy
script); only one release of a module runs at a time, so a deploy stops the
old colour's modules before it starts the new colour (see
[docs/deploy-bluegreen.md](docs/deploy-bluegreen.md#modules)). The whole
self-update story — overlap safety, rollback and the operator runbook — is
[docs/self-update-concept.md](docs/self-update-concept.md).

On a Raspberry Pi, or to run the image published to Docker Hub instead of building it, see
[docs/deploy-raspberry-pi.md](docs/deploy-raspberry-pi.md) and
`deploy/docker-compose.hub.yml`.

### From source

Needs Rust 1.98+ and network access to the `s3db` dependency repo
(`.cargo/config.toml` already sets `net.git-fetch-with-cli`). At runtime the
host also needs `git`, `ssh-keygen` and `gpg` on `PATH`.

```bash
cargo build --release -p gitquarry
./target/release/gitquarry --bucket mybucket
```

With no config file anywhere in the resolution order, the first run serves a
setup wizard at `/_setup` on `--web-bind`: pick a driver, enter credentials, and it
verifies them against the bucket, writes the config, and creates the admin
account — no restart needed. The wizard only opens through the link the
server logs at startup (`/_setup?token=…`); the token is new on every start.
Keep the first boot off the public network anyway, or bind `--web-bind` to
loopback until the admin exists.

### Cloning

```bash
git clone ssh://git@host:2222/team/project
git clone https://host/team/project
```

## Configuration

`gitquarry.toml` lives at the project root. It is resolved from
`GITQUARRY_CONFIG`, then the working directory, then the git root, then the
user-global path.

```toml
allow_push_create = true   # off by default: pushing an unknown repo fails
shutdown_grace_secs = 120  # SIGTERM drain, 1 to 3600 seconds (--shutdown-grace overrides)
shutdown_unready_secs = 5  # unready phase before the drain, 0 to 300 seconds (--shutdown-unready overrides)

[buckets.myrepo]
driver = "s3"              # s3 | r2 | local
bucket = "myrepo"
region = "eu-west-1"
endpoint_url = "https://s3.example.com"
access_key_id = "..."
secret_access_key = "..."
path_style = true
passphrase = "..."         # mandatory: encrypts everything uploaded

# [api]                          # /_api/v1 limits: lower them, never past the ceiling
# requests_per_minute = 120      # per token (up to 1200)
# failed_auth_per_minute = 30    # per client address (IPv6: per /64), missing or refused token (up to 300)
# max_page_size = 100            # items per listing page (up to 100)
# max_response_bytes = 1048576   # per response body (4096 to 8388608)
# path_required_above_mib = 256  # log and search on a larger repo need a path (0 to 65536)
# max_token_lifetime_days = 365  # most days a new or renewed access token may live; 0 = no maximum (up to 3650)

# [lfs]                            # Git LFS objects over HTTP
# max_object_bytes = 2147483648    # largest upload, spooled to TMPDIR while hashed; 413 past it (1 MiB to 64 GiB)
# max_concurrent_downloads = 16    # downloads at once, each decrypted whole to TMPDIR first; 503 past it (1 to 1024)

# [webhooks]                       # where repo webhooks may be delivered
# allow_http = false               # also accept http:// destinations
# allow_hosts = []                 # exact host names trusted to resolve to private space
# allow_cidrs = []                 # ranges or single addresses delivery may reach
```

Repo webhooks are delivered from the server itself, so a destination is
checked before any request leaves: `https://` only (`http://` with
`allow_http`), no credentials in the URL, no fragment, at most 2048 bytes, a
host given as a name, a dotted-quad IPv4 or a bracketed IPv6 address (shorthand
forms such as `127.1` or `0x7f000001` are refused). The name is resolved and
the destination refused if any address it resolves to is loopback,
unspecified, private (RFC 1918, `fc00::/7`), CGNAT (`100.64.0.0/10`),
link-local, multicast, broadcast, reserved, documentation or benchmarking, also
when wrapped in an IPv4-mapped, IPv4-compatible, NAT64, 6to4 or Teredo IPv6
address. `allow_cidrs` (e.g. `"10.20.0.0/16"`, host bits zero, `/0` refused)
and `allow_hosts` (names, not addresses) open exactly what they list. Cloud
metadata endpoints (`169.254.169.254`, `100.100.100.200`, `192.0.0.192`,
`fd00:ec2::254`) stay refused even inside an allowed range or behind an allowed
name, unless `allow_cidrs` lists that exact address. A malformed entry stops
startup; `gitquarry config check` prints the policy in force.

Every secret, here and in the federation, tracker and artifacts configs
(`passphrase`, `internal_token`, `internal_token_previous`, and a bucket's `access_key_id` and
`secret_access_key`), can be a literal, `env:NAME` (environment variable
`NAME`) or `file:/abs/path` (the file's contents minus one trailing newline, as
Docker secrets and systemd credentials write them). A missing variable, a
missing, unreadable or empty file, or a relative path stops startup with an
error naming the key and the source, never the value. A literal that itself
starts with `env:`, `file:` or `literal:` takes a `literal:` prefix, removed
once: `"literal:env:x"` is the value `env:x`. On unix a `file:` secret that
group or others can write stops startup, and one they can only read logs a
warning (Docker mounts secrets 0444); a config holding a literal secret is held
to the same rule. `gitquarry config check` runs all of this without starting
the server.

A module's `internal_token` can change without stopping both sides of the pair
at once: each side also accepts `internal_token_previous` when it is set, while
it always sends `internal_token`. `gitquarry rotate internal-token --out FILE`
writes a new token to a new 0600 file and prints the three phases that roll it
out; see [docs/secret-rotation.md](docs/secret-rotation.md).

Writes that can't reach the bucket right away are spooled locally and replayed
by the server, at startup and every minute. Each bucket's spool lives under the
user's data dir (`~/.local/share/gitquarry/<bucket>` on Linux) unless
`[buckets.<name>.resilience] local_dir` says otherwise; a relative path there
resolves against the directory holding `gitquarry.toml`.

An on-disk s3db cache (`[buckets.<name>.resilience.cache.backing]` with
`kind = "disk"` or `"redb"` and a `dir`) is emptied every time the server
starts, so it belongs to one server: a relative `dir` lands under the user's
cache dir (`~/.cache/gitquarry/s3db-cache/<bucket>/<dir>` on Linux), and a
second server on the same directory refuses to start. Git hooks and the
one-shot commands (`fsck`, `migrate`, `backup`...) always cache in memory and
never touch it.

To run federation alongside, add a `[federation]` section with
`internal_bind`, `internal_token` and `federation_url` (see
`deploy/gitquarry.minio-test.toml.example`); without it, the federation routes
answer 503. Core reaches peers itself for the remote browse/fork `git fetch`
and the remote PR tab, under the same rule as federation below: `https://`
(or `ssh://`) to public addresses only, pinned to the addresses it checked,
no redirects. `allow_insecure_peers = true` in that `[federation]` section
lifts it for a lab, like the key of the same name in
`gitquarry-federation.toml`.

Federation itself reads `gitquarry-federation.toml` (see
`deploy/gitquarry-federation.minio-test.toml.example`). Peers are reached over
`https://` only (`ssh://` is also accepted for a git URL), because peer calls
carry peer tokens and the sister-handshake secret: a peer, gossip candidate or
`seed_peers` entry with `http://` is refused, loopback included; a peer whose
host resolves to a loopback, private, link-local or other internal address is
never contacted, and redirects are never followed. `allow_insecure_peers = true`
lifts both for a lab or test setup and is logged as a warning at startup. A peer stored with
`http://` before this rule stays in the bucket, but federation sends it no
request and hands core no credential for it, and `/_peers` marks it; re-add it
with `https://` or set the key. `shutdown_grace_secs` (default 120, 1 to 3600)
is how long a SIGTERM lets in-flight requests finish.

To run the issue tracker, add a `[tracker]` section with `internal_bind`,
`internal_token` and `tracker_url`; the tracker reads its own
`gitquarry-tracker.toml` (`passphrase`, a loopback `listen`, `core_internal_url`,
`internal_token`, and optionally `shutdown_grace_secs`, default 120, 1 to 3600).

The optional `gitquarry-artifacts` binary (package registry; CI artifacts are
not wired in yet) reads its own `gitquarry-artifacts.toml`, found as `GITQUARRY_ARTIFACTS_CONFIG`
> cwd > git root > user config dir. It needs `passphrase` (the bucket's own),
a loopback `listen`, `core_internal_url` and a non-empty `internal_token`;
`max_blob_bytes`, `quota_bytes`, `max_versions_per_package`,
`max_packument_bytes`, `max_concurrent_downloads`, `max_concurrent_publishes`,
`download_idle_timeout_secs`, `shutdown_grace_secs` (how long a SIGTERM lets
uploads and downloads finish; a streaming download holds the drain for up to
that long, whatever `download_idle_timeout_secs` says) and the core timeouts
are optional and checked against a range at startup. See
`gitquarry-artifacts.toml.example`.

`quota_bytes` counts each owner's unique blobs and every version record (its
manifest and file list, as stored), so a new version of an already-stored
tarball still costs its record. A record has to fit in one storage object
(256 KiB): a larger manifest is refused with 413 `request_too_large` before
anything is stored or charged.

A package holding `max_versions_per_package` versions refuses the next with
409 `too_many_versions`; versions can't be deleted one by one, so only deleting
the package or raising the limit makes room.

The packument (`GET .../npm/<name>`) is sent a version at a time, after a
first pass that checks its size against `max_packument_bytes` (default 64 MiB)
and that every version decrypts. A larger one is refused with 413
`packument_too_large`; a version that can't be read is a 500 before anything is
sent. A body that fails once it is streaming (a record that stops decrypting,
or a publish in between that takes it past the cap) cuts the connection rather
than end in a shorter document that still parses.
An `Accept` of `application/vnd.npm.install-v1+json` gets npm's abbreviated
form: of each version only what installing needs, without readmes or scripts,
so it stays well under the cap that a full one may reach. npm 11 sends that
`Accept` only when it inflates a lockfile; resolving a new dependency it asks
for the full document (`application/json`). So that a package whose full
document is over the cap still installs, a request with `npm-command: install`
(or `ci`) that would get the 413 is answered with the abbreviated form
instead; `npm view` and other clients still get the 413 and must raise
`max_packument_bytes` or keep the package's version count down.

Every download and publish works through files in `TMPDIR`, up to about twice
`max_blob_bytes` each, so `max_concurrent_downloads` (default 16) and
`max_concurrent_publishes` (default 4) bound that disk. A request past either
is refused at once, not queued: 503 `busy` with `Retry-After`, the same answer
as a publish that keeps losing to concurrent writes. A download keeps its slot
until its client has taken the whole file or hung up, or has taken no chunk
for `download_idle_timeout_secs` (default 60, 1 to 3600): then the connection
is cut with an error, never ended as if the file were complete, and the slot
is free. The limit is on the wait for each chunk, not on the whole transfer,
so a slow client that keeps reading is not cut. `gitquarry-core`'s proxy has
its own 300 s idle timeout, so a value above that is bounded there first.

To run it alongside, add an `[artifacts]` section to `gitquarry.toml`:

```toml
[artifacts]
internal_bind = "127.0.0.1:8093"           # core's loopback API for artifacts
internal_token = "..."                     # non-empty, same as gitquarry-artifacts.toml's
# internal_token_previous = "..."          # only while rotating, see docs/secret-rotation.md
artifacts_url = "http://127.0.0.1:9092"    # gitquarry-artifacts' own listen
```

`core_internal_url` in `gitquarry-artifacts.toml` then points at
`http://<internal_bind>/_internal`. Core answers there whether a user holds a
given tier over a user or group namespace; without the section nothing listens
and artifacts refuses every publish.

Clients reach the registry through core's own port, at
`/_packages/<namespace>/<format>/...`; without `[artifacts]` those routes
answer 503 `artifacts_unavailable`. `<namespace>` is a username or group (a
nested group's `/` written `%2F`) and `<format>` is `raw` or `npm`:

| Route | Methods |
| --- | --- |
| `/_packages/<namespace>/raw/<name>/<version>/<filename>` | `GET`, `HEAD`, `PUT` (upload, optional `x-checksum-sha256`) |
| `/_packages/<namespace>/npm/<name>` | `GET` (packument), `PUT` (`npm publish`) |
| `/_packages/<namespace>/npm/<name>/-/<filename>` | `GET`, `HEAD` (tarball) |

Authenticate with an API personal access token from `/_account/pat` (kind
"API") holding `packages:read` (download) or `packages:write` (publish), sent
as `Authorization: Bearer`; such a token needs no repo. API tokens carry
scopes (`repo:read`, `repo:write`, `repo:admin`, `tracker:read`,
`tracker:write`, `packages:read`, `packages:write`, `account:read`,
`account:write`, `admin:read`, `admin:write`) and may confine a repo to
paths; they work on `/_api/v1` and `/_packages/*` and are refused by git, and
git tokens are refused by both. What it may do is the
lower of its scope and your own permission over the namespace (reporter to
download, developer to publish). A logged-in browser session works too, with
your own permission. Anonymous requests get 401, public packages included,
until packages have a visibility of their own. For npm:

```ini
@alice:registry=https://git.example.com/_packages/alice/npm/
//git.example.com/_packages/alice/npm/:_authToken=gqpat_...
```

A package name belongs to the first namespace that publishes it. An npm
scope is bound to its namespace as well: `@alice/x` is published only through
`/_packages/alice/npm/`, and any other namespace gets 403 `scope_mismatch`. The
match is exact, so a nested group (`team/sub`) or a namespace with uppercase
letters publishes only unscoped packages. A scoped package published under
another namespace before this rule keeps its owner and takes new versions.

Tarball URLs are built from the public URL set in `/_settings/network`, or
from the request's host when it is unset. Bodies stream through core both
ways; a transfer that moves no byte for 5 minutes is cut, and errors are JSON
`{"code", "message", "hint"}`.

Passkeys stay off until the instance's public URL is set in
`/_settings/network`: they are bound to that origin, never to whatever `Host`
a request carries.

Users, groups, per-repo settings and the SSH host key are not local files:
they live encrypted in the bucket under `.conf/`, so a fresh container keeps
its identity.

## Running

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
   `gitquarry.toml`; default 120, 1 to 3600). The periodic sweeps start no
   new pass. Progress is logged every 10 s.
4. Whatever is still running then is cut: ssh clients read `server
   restarting, retry the operation`, HTTP connections are closed. The log
   says how many of each were cut.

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
| `gitquarry fsck [--apply]` | Report (or remove) objects gitquarry never wrote inside a repo prefix |
| `gitquarry fsck --archived-credentials [--apply]` | Count, per collection, the sealed copies the storage archived of deleted users, personal and federation access tokens, peer credentials, external or publish mirrors and webhooks (counts only, never contents). `--apply` forgets them and counts again; exit 0 none left, 1 a copy is left or the bucket failed. Without `--apply` nothing changes |
| `gitquarry repack <repo> [--max-pack-size BYTES] [--apply]` | Consolidate a repo's accumulated packs into as few as fit under the cap (1 GiB by default); keeps the objects of refs an external mirror deleted that can still be restored |
| `gitquarry mirror deletions --repo OWNER/NAME [--mirror ID]` | List each external mirror's queued deletions and the records of those it applied (`restorable`, `restored`, `expired`) |
| `gitquarry mirror restore --repo OWNER/NAME --mirror ID --ref REF --side local\|remote [--apply]` | Recreate a branch or tag a mirror deleted, at its recorded sha, on the side it was deleted from; never over a ref that exists again. Without `--apply` it only says what it would do |
| `gitquarry mirror diff --repo OWNER/NAME --mirror ID --ref REF [--file PATH] [--local-offset N] [--remote-offset N]` | Show how a diverged branch or tag differs between this repo and the mirror's remote: both shas, merge base, each side's own commits and changed files (same limits as the web view); `--file` shows that path's patch on each side. Read-only |
| `gitquarry mirror force --repo OWNER/NAME --mirror ID --ref REF --direction local\|remote [--apply --confirm-ref REF [--confirm-head]]` | Overwrite one side of a diverged ref. `--direction` names the side that is **overwritten**: `remote` = this repo wins (the remote's ref is replaced), `local` = the remote wins (this repo's ref is replaced). Without `--apply` only the preview (both shas, the commits the overwritten side loses). `--apply` needs `--confirm-ref` equal to `--ref`, plus `--confirm-head` for the default branch, and overwrites exactly the shas the same run's preview showed (refuses if a side moved). Protected refs are never forced; 10 forces per mirror per 24 h; the overwritten sha stays restorable; audited as `mirror.ref.force` by `operator`. Exit 0 done, 1 refused or failed |
| `gitquarry migrate [--apply]` | Report (or run) pending bucket data migrations; the server runs these itself at startup and leaves contract ones (below) |
| `gitquarry migrate --contract [--apply --previous-release-retired]` | Report (or run) the contract migrations, once no process of the previous release is left |
| `gitquarry config check [--config PATH]` | Validate the config without starting or writing anything: resolve every secret source and check file modes, open each bucket with its passphrase (one not initialised yet is reported, not created), validate `[federation]`, `[tracker]` and `[artifacts]` and read the modules' own configs when found, and print the `[webhooks]` destination policy. One `ok`/`warn`/`fail` line per check, secret sources by kind only (`literal`, `env:NAME`, `file:PATH`); exit 0 nothing failed, 1 a check failed, 2 bad arguments. The deploy script's config gate |
| `gitquarry rotate internal-token --out FILE` | Write a new 256-bit module `internal_token` (URL-safe base64) to FILE, created 0600 and never overwritten, and print the three phases that roll it out with `internal_token_previous` ([docs/secret-rotation.md](docs/secret-rotation.md)). Never prints the token or edits a config; exit 0 written, 1 not written, 2 bad arguments |
| `gitquarry release-compat <tag-changelog/vX.Y.Z.md>` | Print `rolling` or `stop-the-world` as a release declares it; exit 0 valid, 1 invalid, 2 unreadable |
| `gitquarry backup [--dest DEST] [--minimal \| --with-derived] [--snapshot-blobs]` | Replicate the bucket and snapshot its config to the backup destination |
| `gitquarry restore --list` / `restore <snapshot-id> [--apply]` | List snapshots, or write one back over the live data |
| `gitquarry backfill-repo-index` | One-time backfill for repos predating the owner/visibility indexes |

Backups are configured at `/_settings/backup` and stored in the bucket's
`.conf/global.json`, not in `gitquarry.toml`. A run is a replica (every object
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
one of its packs fails; `restore --repo` takes git, LFS and releases from the
replica even when the snapshot has them.

The web UI ships no TLS of its own. Put it behind a reverse proxy for anything
that is not localhost.

## Upgrades and compatibility

Each release's notes start with `compat: rolling` or `compat: stop-the-world`
([`tag-changelog/`](tag-changelog/), `gitquarry release-compat` prints it).
Rolling means the new release may start next to the previous one on the same
bucket and take over its traffic; stop-the-world means every process of the
previous release (servers, hooks, operator commands) stops first. 0.7.0 is
stop-the-world against 0.6.1.

At startup the server applies only the migrations the previous release
tolerates (expand). Those that remove what it still uses (contract) wait,
logged at every start, until you run
`gitquarry migrate --contract --apply --previous-release-retired` after the
last process of the previous release is gone. A new stored format is first
shipped read-only and only written by the release after it, so a rollback by
one release keeps reading everything. The rule and the classification of
each migration: [docs/release-compat.md](docs/release-compat.md).

## External mirror settings

Each external mirror is set up in the repo's mirrors tab and stored in the
bucket, not in `gitquarry.toml`. Beside the URL, token, provider and
direction, a mirror carries these settings; every one is off or empty unless
set:

| Setting | Default | Meaning |
|---|---|---|
| `branch_patterns` | empty (every branch) | Short branch names or globs (`main`, `release/*`) the mirror syncs. |
| `tag_patterns` | empty (every tag) | Short tag names or globs (`v*`, `release/**`); a full `refs/...` name is refused. At most 64. |
| `move_tags` | off | Move a tag on the other side when it moved on one side. Never a protected tag. |
| `deletions` | `off` | `off` leaves a ref deleted on one side alone on the other; `confirm` queues each deletion for approval; `auto` applies it on the next sync. Valid with every direction: `push_only` only ever deletes on the forge, `pull_only` only here. |
| `max_deletions_per_run` | unset: 5 or a tenth of the synced refs (rounded up), whichever is smaller | 1 to 1000. A run that would delete more applies none. |
| `applied_retention_days` | unset: 30 | 1 to 365. How long the record of a deletion the mirror applied is kept: until then `gitquarry mirror restore` can recreate the ref and `gitquarry repack` keeps its objects. Not in the mirrors tab yet. |
| `on_diverge` | `manual` for every class | What happens when an object changed on both sides, per class: `branches`, `tags`, `releases`, `assets`. `manual` touches neither side and marks it diverged. `local_wins` (needs a direction that pushes), `remote_wins` (needs one that pulls) and `newest_wins` (needs `bidirectional`) overwrite the losing side automatically, as a recorded, restorable forced sync. `releases` and `assets` are stored but have no effect yet. |
| `sync_priority` | 50 | 0 to 100. Orders the mirrors of one repo within a sweep (highest first) and breaks ties when two mirrors disagree; it never overwrites anything by itself. |

Automatic conflict levels act on branches and tags only, in the periodic
sweep and on "sync now", never in the sync that runs before a clone, fetch
or push is served. Each overwrite goes the same way as a forced sync from the
mirrors tab: it is refused if either side moved since the sync read it, the
overwritten sha is recorded (actor `mirror:<id>`, with the level) and can be
put back with the tab's restore button for `applied_retention_days`,
`gitquarry repack` keeps its objects meanwhile, and it is audited as
`mirror.ref.force` with `(automatic: on divergence <level>)` in the detail.
They never touch a protected branch or tag or the default branch (left
diverged with the reason `protected`), a tag on a tree or a blob, or a tag
that moved on one side only (that is `move_tags`). Manual and automatic
forces share one cap of 10 per mirror in 24 hours; past it the rest stay
diverged and the mirror's last error names them. A divergence you undid
with the restore button is not redone while its record is kept; set the
class back to `manual` to stop the level for good.

`newest_wins` compares the committer date of each branch tip, and the
tagger date of an annotated tag or the committer date of the commit a
lightweight tag points at. Equal dates, a missing date, or a date more than
10 minutes ahead of the server's clock leave the ref diverged as `manual`
would. Releases and assets don't sync yet, so their levels do nothing.

Deleting a mirror from the mirrors tab also purges everything stored
under it: its deletion queue, the records of the deletions and forced
overwrites it applied, and its linked merge requests. While any of those
records can still restore a ref, the first click only shows how many there
are and asks for a second confirmation, since once they are gone nothing can
be restored and `gitquarry repack` no longer keeps their objects. The
deletion is audited as `mirror.delete` with the number of records purged.
The sealed copy the storage keeps of a deleted mirror, forge token included,
is purged as well, for external and publish mirrors alike, and so is any such
copy an earlier deletion in the same repo left behind. Changing a mirror's
token keeps no copy of the old one.

`sync_priority` orders one repo's mirrors in each sweep, highest first and
equal priorities by mirror id: a ref a higher mirror pulls is already here
when the lower one compares against it.

Deletions never touch protected branches or tags or the default branch, are
capped per run, and stay restorable for `applied_retention_days`: restoring
a ref here on a bidirectional mirror also pushes it back to the forge on the
next sync (and one restored on the forge is pulled back here), since neither
side then remembers it as deleted.

A tag can't be deleted while its release exists: delete the release first,
then the tag. The refs tab refuses it with a message, a push of
`:refs/tags/<tag>` is rejected, and a mirror whose forge deleted the tag
keeps it here, marked diverged with the reason `protected`, until the release
is gone; the tag and its release are never touched by the mirror meanwhile.

Downgrading: an earlier version ignores these settings and drops them the
next time it writes the mirror, which every sync does, so after a downgrade
every mirror syncs all tags with deletions, tag moves and automatic conflict
resolution off, and keeps deletion records for 30 days. Set them again after
upgrading back.

## Webhook settings

A repo's webhooks are set up in its settings, webhooks tab, and stored in the
bucket under the repo (`repos/<uid>/webhooks`), sealed like everything else.
The repo's owners and maintainers (and instance admins) can open the tab and
manage them; anyone else is refused, and a private repo answers as if it
didn't exist to those who can't see it. A repo has at most 20 webhooks.

Each webhook stores a destination URL, checked against `[webhooks]` when it is
saved (see Configuration), the events it is for (`push`, `issue`,
`merge_request`, `merge_request_updated`, `merge_request_comment`,
`merge_request_review`, at least one), whether it is active, who created it and
when, and a secret. Leave the secret field empty and the server generates one
(32 random bytes, 64 hex digits) and shows it once, on the page that answers
the create, sent `Cache-Control: no-store`: copy it then, it is never shown
again. A secret of your own is 16 to 128 printable ASCII characters without
spaces and is never shown back. After that the tab only says the secret is
configured; "rotate secret" replaces it with a new generated one, shown once
the same way. The list shows each destination without its query, the events,
the state and the count of failed deliveries in a row.

Creating, editing, rotating and deleting are audited as `webhook.create`,
`webhook.update`, `webhook.rotate_secret` and `webhook.delete`, naming the
repo, the webhook id and the destination's host only, never its path, query
or secret. Rotating and deleting keep no copy of the old secret: the sealed
copy the storage keeps of a deleted entry is purged, and `gitquarry fsck
--archived-credentials` sweeps any left in `repos/*/webhooks`. A fork or a
repo created from a template starts without the source's webhooks; purging a
deleted repo removes them.

### Deliveries

Each event a webhook subscribes to becomes a delivery, stored sealed under
`repos/<uid>/webhook-deliveries/<webhook>/<delivery>` and sent by the server
itself, only to destinations the `[webhooks]` keys allow (see
[Configuration](#configuration)); the destination is checked again before
every attempt. The "deliveries" link on a webhook's row opens its log
(`?view=settings_webhooks&deliveries=<id>`, same permission as the tab): the
newest 50 deliveries, newest first, older ones being deleted. Each row shows
when it was queued, the event, a "redelivery" marker, its status (pending,
succeeded, failed), the attempts made, the last HTTP status and duration in
ms, the last failure in words, the next attempt while pending, and the end of
the delivery id (the whole id on hover). The body sent, its signature, the
secret and the receiver's answer are never shown, and the failure is a fixed
code (`destination_refused`, `dns`, `connect`, `timeout`, `redirect`,
`http_status`, `request`, `webhook_inactive`), never text the receiver sent.

A 2xx answer is a success. Anything else is a failure: a 3xx too (redirects
are never followed), a connection that fails or takes more than 5 s, or a
request that takes more than 10 s. At most 4 KiB of the answer is read, and
none of it is kept. A failed attempt is retried after 10 s, 1 min, 10 min,
1 h and 6 h, each with up to 10% added at random: 6 attempts in all, after
which the delivery is failed. A destination the server no longer allows, or
whose name now resolves to a forbidden address, fails at once without being
contacted or retried. A delivery whose webhook was deactivated before it went
out fails as `webhook_inactive` and doesn't count against it. After 20 failed
deliveries in a row (a success resets the count) the webhook is disabled with
the reason "too many failed deliveries", audited as `webhook.disabled` by
`system`; ticking "active" again and saving re-enables it and resets the
count.

"Redeliver", on a finished delivery, queues it again: same id, same body, a
fresh 6 attempts starting now, signed with the webhook's current secret and
sent with `X-GitQuarry-Redelivery: true`. One redelivery per webhook every
10 s; it is audited as `webhook.redeliver` with the webhook and delivery ids
only.

Each attempt is a `POST` with these headers:

| Header | Value |
|---|---|
| `Content-Type` | `application/json` |
| `User-Agent` | `GitQuarry-Webhook` |
| `X-GitQuarry-Event` | `push`, `issue`, `merge_request`, `merge_request_updated`, `merge_request_comment` or `merge_request_review` |
| `X-GitQuarry-Delivery` | the delivery id (a UUIDv7), the same on every attempt and redelivery |
| `X-GitQuarry-Timestamp` | Unix seconds when this attempt was sent |
| `X-GitQuarry-Signature` | `sha256=` and the hex HMAC-SHA256, keyed by the secret, of `<timestamp>.<body>` |
| `X-GitQuarry-Redelivery` | `true`, only on a redelivery |

The timestamp is inside the signature, so a receiver that refuses old
timestamps also refuses a replayed body; the delivery id lets it drop a
delivery it already handled. Every attempt, retries and redeliveries
included, is signed afresh with the time it is sent, so a receiver can keep
its window short: refuse a timestamp more than 5 minutes from its own clock,
and remember the delivery ids it saw for at least that long. Verifying in
Python:

```python
import hashlib
import hmac
import time

def verify(secret: bytes, headers, body: bytes, window: int = 300) -> bool:
    ts = headers["X-GitQuarry-Timestamp"].encode()
    if abs(time.time() - int(ts)) > window:
        return False
    expected = "sha256=" + hmac.new(secret, ts + b"." + body, hashlib.sha256).hexdigest()
    return hmac.compare_digest(expected, headers["X-GitQuarry-Signature"])
```

The body is JSON, schema 1, at most 64 KiB, every key always present:

```json
{
  "schema": 1,
  "event": "push",
  "action": null,
  "repository": { "uid": "<32 hex>", "path": "alice/proj" },
  "sender": { "name": "alice" },
  "number": null,
  "head_sha": null,
  "merge_commit_sha": null,
  "refs": [ { "ref": "refs/heads/main", "before": "<sha>", "after": "<sha>" } ],
  "refs_truncated": false
}
```

v1 sends ids, names, numbers and shas only, never titles, bodies or labels: a
receiver that wants more fetches it with its own credentials. `action` is
`opened`, `closed` or `reopened` for an issue; `opened`, `updated`, `merged`,
`closed` or `reopened` for a merge request; `updated` for
`merge_request_updated`; `created` for a merge request
comment (on the thread or on a diff line); the verdict (`approved`,
`changes_requested`, `commented`) for a merge request review; and `null` for a
push. `number` is the issue or merge request number, `null` for a push;
`refs` is empty for anything but a push, and `before`/`after` are `null` for a
ref the push created or deleted (a branch or tag created has `before: null`,
one deleted `after: null`). `sender` is the pusher when known; for a merge
request, whoever acted: its author when it is opened (`host/login` for one
imported by an external mirror), whoever merged, closed, reopened or edited it
(over the API, the token's owner), and the pusher (or the merger) on a
`merge_request_updated`; the author of a comment or review; and `null` for
issue events and for a close or merge an external mirror recorded from
upstream.

On a `merge_request` or `merge_request_updated` event, `head_sha` is the head
of the source branch when the event was raised (`null` if that branch or its
fork is gone) and `merge_commit_sha` is the commit a `merged` landed as; both
are `null` on every other event, and `merge_commit_sha` on every other action.
A `merge_request` `updated` is an edit of its title, description, labels,
assignees, reviewers or milestone. Commits reaching the source branch of an
open merge request (a push over ssh or HTTP, `POST
/_api/v1/repos/{uid}/commits`, or a merge in GitQuarry into that branch), from
the same repo or from a fork, send one `merge_request_updated` event, action
`updated`, per merge request with the new `head_sha`; a closed or merged one
sends nothing, and neither does deleting the branch. It goes only to webhooks
subscribed to `merge_request_updated`, never to those subscribed to
`merge_request` alone, and a webhook subscribed to both gets it once. A merge
in GitQuarry also sends a `push` of its target branch, `sender` the merger,
`before` the old tip and `after` the merge commit, as if the merger had pushed
it. Marking a merge request draft or ready and editing or deleting a comment
send nothing. A push
whose refs don't fit in 64 KiB keeps those that do, in ref-name order, and
sets `refs_truncated`.

## Object format (SHA-1 and SHA-256)

A repo's hash algorithm is fixed when it is created, and a SHA-1 and a
SHA-256 repo can't push to or fetch from each other. New repos are SHA-1,
whatever `init.defaultObjectFormat` the server's git has (git 3.0 makes
SHA-256 its default). A repo whose bucket data is already SHA-256 stays
SHA-256: its local mirror is always rebuilt in the format of its stored refs
and packs. Pushing from a SHA-256 clone into a SHA-1 repo is refused by git
itself with `fatal: the receiving end does not support this repository's hash
algorithm`.

An external mirror between a SHA-256 repo and a SHA-1 target (an empty target
counts as SHA-1) never pushes or pulls: it records `this repo uses sha256
object format and <provider> only accepts sha1` as its error, shown in the
mirrors tab. Forge repos are SHA-1 unless created as SHA-256, which
[GitHub](https://blog.github.com/changelog/2026-12-03-sha-256-git-repositories-are-now-in-public-preview/)
offers as a preview,
[GitLab](https://about.gitlab.com/blog/gitlab-now-supports-sha256-repositories/)
as an experiment and [Forgejo](https://forgejo.org/2024-04-release-v7-0/) or
[Gitea](https://docs.gitea.com/administration/config-cheat-sheet/) per repo.

There is no in-place conversion. To turn a SHA-256 repo into SHA-1, rebuild
its history in a new repo:

```sh
git clone --mirror ssh://git@host:2222/owner/repo.git old.git   # stays sha256
git init --bare --object-format=sha1 new.git
git -C old.git fast-export --all --signed-tags=strip --signed-commits=strip \
    --tag-of-filtered-object=rewrite | git -C new.git fast-import
git -C new.git fsck --full
# create an empty repo on gitquarry, e.g. owner/repo-sha1, then:
git -C new.git push --mirror ssh://git@host:2222/owner/repo-sha1.git
```

`git clone` has no option to change the format; only
[`fast-export`](https://git-scm.com/docs/git-fast-export) piped into
[`fast-import`](https://git-scm.com/docs/git-fast-import) rewrites it. File
contents, authors, dates and messages are kept, but every commit and tag id
changes, so commit links, merge request heads, other clones and the external
mirrors' last-synced state all name ids the new repo doesn't have: everyone
re-clones. Commit and tag signatures are dropped (they signed the old ids) and
annotated tags come back unsigned. A repo with submodules can't be converted
this way: its gitlinks hold SHA-256 ids, which `fast-import` rejects in a
SHA-1 repo. Once the copy is checked, rename the old repo out of the way and
the new one into its name, then point the external mirror at a SHA-1 target.

## TLS and post-quantum

Outbound TLS (S3, OIDC, federation peers, forge APIs) runs on rustls with the
aws-lc-rs provider, which every binary installs as the process default at
startup and logs. It offers the hybrid X25519MLKEM768 key exchange
([RFC 10024](https://www.rfc-editor.org/rfc/rfc10024)) first and falls back to
classical X25519, P-256 and P-384 for servers without it; post-quantum is
preferred, never required. Inbound TLS is the reverse proxy's, so whether
browsers and git clients get a hybrid key exchange is the operator's choice
there.

The threat model, what to configure in the proxy and how to verify each hop are in
[docs/post-quantum.md](docs/post-quantum.md).

## Personal access tokens

`/_account/pat` mints two kinds of token, each refused where the other
works: git tokens clone and push over HTTPS, API tokens work on `/_api/v1`
and `/_packages/*`. An API token carries scopes, a ceiling per repo and
optional paths; the read-only scopes (`repo:read`, `tracker:read`,
`packages:read`, `account:read`, `admin:read`) are how a token is kept to
reading. `account:*` reaches the owner's own account, tokens and groups;
`admin:*` every user, group and token, and only while the owner is an
instance admin: the check is made on each request, so a demoted admin's
tokens lose it at once. Neither needs a repo, and neither reaches into a
repo.

A token expires after 90 days unless another lifetime is picked: 30 days, a
custom number of days, the maximum, or (with no maximum) no expiry.
`[api] max_token_lifetime_days` sets the most days a token may be created or
renewed for, 365 when the key is left out; asking for more is refused and the
default becomes the maximum when that is lower. Only an explicit `0` lifts the
maximum, and only then is "no expiry" offered. A token keeps the expiry it was
created with: tokens minted before 0.7.0 never expire unless revoked, and a
maximum (the 365-day default included) does not shorten them.

A token manages its own lifetime through the API, with no particular scope:

| Request | What it does |
| --- | --- |
| `POST /_api/v1/tokens/self/renew` `{"days": N}` | Sets the calling token's expiry to N days from now (default 90, or the maximum if lower); more than the maximum is `invalid_parameter`. Under a maximum, never past the token's creation plus that maximum: more days than that is `forbidden`, the default stops there. Changes nothing else about the token. Answers `{token_uid, previous_expires_at, expires_at, max_lifetime_days}` |
| `DELETE /_api/v1/tokens/self` | Revokes the calling token; its next request gets the same `invalid_token` an unknown secret gets. Answers `{token_uid, label}` |

Both take `?dry_run=true` and `Idempotency-Key` like every write, and are
recorded in the audit log (`pat.renew`, `pat.revoke`; a renewal also in the
token's own trail). An expired token can't renew itself: mint a new one.

The owner's other tokens, and for an instance admin everyone's, are managed
through the API too:

| Request | What it does |
| --- | --- |
| `GET /_api/v1/tokens` | The owner's tokens, git and API, this one marked `current` (`account:read`) |
| `GET /_api/v1/users/{user_uid}/tokens` | One user's tokens: your own with `account:read`, anyone's for an admin with `admin:read` |
| `GET`, `DELETE /_api/v1/tokens/{token_uid}` | One token; revoke it (your own with `account:write`, anyone's for an admin with `admin:write`) |
| `POST /_api/v1/tokens/{token_uid}/renew` `{"days": N}` | Renew another token of yours (`account:write`), only one that reaches no further than the calling token: no scope, repo, higher ceiling or path outside its own |

A token answer has `owner_uid`, `label`, `kind` (`git` or `api`), `scopes`,
`repos` (`[{repo_uid, ceiling, paths}]`), `expires_at`, `last_used_at` and
`current`, and never a secret or hash. Another user's token is the same
`not_found` as a missing one unless an admin with `admin:read` asks.

Under a maximum, renewing can't keep a token alive for good: however often
it renews, it expires at the latest its maximum after it was created, and a
token whose stored record has no creation time can't renew at all. Past that
it answers `forbidden`, and the way on is a new token from `/_account/pat`.
With `max_token_lifetime_days = 0` (no maximum), each renewal is bounded only
by the days it asks for, so a token that keeps renewing never expires: leave
the key out, or set a number, to keep a ceiling on every token.

## API resources

`/_api/v1` addresses a repo by its `uid`, which a rename or move never
changes, and everything in a repo below it:

| Request | What it does |
| --- | --- |
| `GET`, `PATCH /_api/v1/repos/{uid}` | The repo; its description, visibility, archived flag |
| `POST /_api/v1/repos/{uid}/forks` | Fork it |
| `GET /_api/v1/repos/{uid}/{tree,blob,commits,diff,search}` | Read it at `?rev=`, with `path`, `base`, `q` and the rest as query parameters |
| `POST /_api/v1/repos/{uid}/commits` | Commit file changes to a branch that is neither the default one nor protected (see below) |
| `GET`, `POST /_api/v1/repos/{uid}/merges` | List merge requests (`?status=`, `?q=`), open one (from a fork: `source_repo` is its uid) |
| `GET`, `PATCH /_api/v1/repos/{uid}/merges/{number}` | One merge request; edit its title, description, labels, assignees, reviewers |
| `POST /_api/v1/repos/{uid}/merges/{number}/{comments,reviews}` | Comment, review |
| `POST /_api/v1/repos/{uid}/merges/{number}/{merge,close,reopen,ready,draft}` | Merge or change its state |
| `GET`, `POST /_api/v1/repos/{uid}/releases` | List releases (drafts only for a token that could publish them), create one, creating its tag at `target` when missing |
| `GET`, `PATCH`, `DELETE /_api/v1/repos/{uid}/releases/{tag}` | One release; edit its title, notes, draft and prerelease flags; delete it and its assets (the tag stays) |
| `POST /_api/v1/repos/{uid}/releases/{tag}/assets?name=` | Upload the request body as an asset, streamed, up to 2 GiB |
| `GET`, `DELETE /_api/v1/repos/{uid}/releases/{tag}/assets/{name}` | Download an asset, delete it |
| `POST /_api/v1/tokens/self/repos` `{"repos": [uid...], "ceiling"}` | Add repos this token created or forked to its own scope (`repo:admin`; 32 per request, 256 per token; a repeat changes nothing) |

Users and groups, by uid, with the web UI's rules (`/_users`, `/_groups`):

| Request | What it does |
| --- | --- |
| `GET /_api/v1/users?username=` | Look a user up (`account:read`); without `username`, every user, for an admin with `admin:read` |
| `POST /_api/v1/users` `{username, email, is_admin, pubkey}` | Create a user, with no password (admin, `admin:write`) |
| `GET`, `PATCH`, `DELETE /_api/v1/users/{user_uid}` | One user; your own preferences (`text_size`, `theme`, `density`, `locale`, `favorites_public`; `account:write`); `is_admin` and `storage_quota_bytes` (admin, `admin:write`); delete (admin, `admin:write`) |
| `GET /_api/v1/groups?name=` | The groups you belong to and their subgroups (`account:read`), every group for an admin (`admin:read`); `name` looks one up by path |
| `POST /_api/v1/groups` `{name, parent, description}` | A subgroup of a group you own (`account:write`), or a top-level group (admin, `admin:write`); you become its owner |
| `GET`, `PATCH`, `DELETE /_api/v1/groups/{group_uid}` | One group; its description (its owners), `storage_quota_bytes` (admin, `admin:write`); delete it once it has no subgroups (admin, `admin:write`) |
| `POST /_api/v1/groups/{group_uid}/members` `{user, role}` | Add a member, or set the role of one (the group's owners, `account:write`) |
| `PATCH`, `DELETE /_api/v1/groups/{group_uid}/members/{user_uid}` | Change a member's role, remove a member |

A user answer always has `username`; its `account` (email, admin flag,
quota, preferences, whether a password and 2FA are set, never their
secrets) is `null` unless it is your own with `account:read` or you are an
admin with `admin:read`. A group answer has `name` (its path),
`parent_uid`, `description`, `storage_quota_bytes`, your own `role` (the
highest over its chain) and its `members`, by username. A group you can't see is the same
`not_found` as a missing one. A change that would leave a group with no
owner is `last_owner`; an admin can't revoke their own admin flag or delete
their own account here. Every write is in the audit log and the token's
own trail.

`GET /_api/v1/repos?full_name=team/api`
finds a name's uid: a page holding that one repo, or an empty one when the
token can't read it. A uid the token can't see, whether it doesn't name it,
its owner can't read it, it was deleted, it never existed or it is not a
uid at all, answers the same `not_found` body; so does a merge request
`{number}` that is missing or not a number, and a release `{tag}` or asset
`{name}` that is missing, a draft the token can't publish, or not a valid
name. A tag or asset name is one path segment: `v1/rc1` is sent as
`v1%2Frc1`. A repo a token created or forked is not in its scope until
`POST /tokens/self/repos` adds it, so the token can't look it up by name
before then: add it by the `uid` the create or fork answered.

Every resource answer starts with the same fields:

| Field | Meaning |
| --- | --- |
| `uid` | The resource's id (a merge request's is its number, a release's its tag, a commit's its sha); `null` only in a dry run of a create, fork or commit |
| `url` | Its absolute API URL, from the request's `Host` |
| `created_at`, `updated_at` | RFC 3339 UTC, `null` where not recorded (a repo made before 0.7.0, a release's `updated_at`) |
| `permission` | The lower of the token owner's permission and the token's ceiling; `null` when the token doesn't name the repo |
| `can` | What this token may do on it: `read`, `write` (push, merge requests, releases), `admin` (settings) |

A `GET` of a resource answers a strong `ETag`. A `PATCH` or `DELETE` takes
`If-Match` with it to apply only to that version:
any other version answers `precondition_failed` (412) and writes nothing;
`*` matches any version. A merge request's state changes and merge take it
too, and its tag covers the source head, so a push since the read is 412.
`If-Match` is optional: without it the write applies to the version the
request read, and a change landing in between is `edit_conflict` (409).

### Searching across repos

`GET /_api/v1/search?type=&q=` finds `q` in every repo the token names and
may read (`repo:read`), in repo uid order, as one page of
`{type, query, items, next_cursor, budget_exhausted}`:

| `type` | Matches | Each item |
| --- | --- | --- |
| `repos` | Name, display name, description, topics | The repo, as `GET /repos/{uid}` answers it |
| `merges` | Title, description, or the number (`12`, `#12`); `status=open` (default), `closed`, `all` | The merge request, plus `repo: {uid, url, full_name}` |
| `commits` | Subjects in the repo's search index, newest first (built after each push; a repo not pushed to since has none) | `{repo, sha, subject}` |
| `code` | Needs `repo`: the per-repo `GET /repos/{uid}/search`, with its `rev`, `path` and `ignore_case` | That endpoint's answer |

`q` is a fixed string matched ignoring ASCII case, never a pattern: 1 to
255 bytes, not starting with `-`, no control characters; anything else, an
unknown `type` or `status`, is `invalid_parameter`. `namespace=` keeps the
repos directly under one user or group, `repo=<uid>` one repo, answered
`not_found` exactly as `GET /repos/{uid}` would. A repo the token can't
read adds nothing, not even to a count; one where the token is confined to
paths adds no merge requests or commits, which span the whole tree (with
`repo=` naming it, that is `forbidden`). One request examines at most 25
repos and never runs git over them; past that the page ends with
`budget_exhausted: true` and a `next_cursor` that resumes at the next repo,
so a page can be short of `limit` and still have more.
### Committing through the API

`POST /_api/v1/repos/{uid}/commits` makes one commit on a branch without a
clone. **It only commits to a branch that is neither the repo's default
branch nor a protected one.** The default branch and every protected branch
take changes through a merge request, whoever asks: even the repo's owner or
an instance admin, who may push to a protected branch over git, gets
`forbidden` (403) here, with a hint naming `POST /_api/v1/repos/{uid}/merges`.
Commit to a feature branch, then open a merge request into the target.

```json
{
  "branch": "fix-login",
  "base_sha": "<the branch's head as read>",
  "message": "Fix the login redirect",
  "create_branch": false,
  "changes": [
    {"op": "put", "path": "src/auth.rs", "content": "...", "executable": false},
    {"op": "put", "path": "assets/logo.png", "content_base64": "iVBORw0..."},
    {"op": "delete", "path": "src/old.rs"},
    {"op": "move", "from": "src/a.rs", "path": "src/b.rs"}
  ]
}
```

- Needs `repo:write` and developer on the repo (the lower of the token's
  ceiling and its owner's permission), and every path, a move's `from`
  included, inside the token's paths.
- `base_sha` is the branch's head the caller read; once the branch has moved
  the commit is refused with `stale_head` (409) and nothing is written.
  With `create_branch: true` the branch must not exist yet (`already_exists`)
  and starts at `base_sha`.
- At most 100 changes, 1 MiB per file and 8 MiB per request
  (`request_too_large`). A path has no `.`, `..` or `.git` segment (in any
  case, or with trailing dots or spaces), no backslash, and appears in one
  change only. A `put` writes a regular file (no symlinks), `delete` removes
  a file, `move` takes a file to a free path. An LFS pointer is an ordinary
  file here; the LFS object itself is not uploaded.
- The commit's author is the token's owner, its committer the instance,
  which signs it with its own key as it signs merge commits.
- It lands the way a git push does: the same compare-and-swap of the branch,
  quota, `require_signed_commits` and `lfs_max_blob_size` checks, size and
  last-push accounting, and a `push` webhook event. It is audited as
  `code.commit`. A branch with `require_signed_commits` refuses it
  (`forbidden`): the instance's signature says the server built the commit,
  not that someone with push access signed it.
- The answer is the commit (`sha`, `tree`, `branch`, `parent`, `changes`)
  with `Location` and `url` pointing at
  `/_api/v1/repos/{uid}/commits?rev=<sha>`. `?dry_run=true` checks it
  against the tree and answers the tree it would commit with `sha` `null`;
  `Idempotency-Key` replays the first answer.
- `?rev=` on reads and `base_sha` here resolve any commit the server's copy of
  the repo still holds, as git does: a commit a force-push left unreachable
  stays readable by its sha, to a token that can read the repo, until the
  server's copy is evicted. Knowing the sha is the only barrier.

### Discovering the API

Two endpoints describe all the others. They need an API token like
`whoami` does (no scope), and answer an anonymous request with the same
`401 unauthenticated`:

| Request | What it answers |
| --- | --- |
| `GET /_api/v1` | `{version, openapi, resources: [{name, url_template, methods, operations}]}`: every route, its URL template, its methods and their `operationId`s |
| `GET /_api/v1/openapi.json` | An OpenAPI 3.1 document of every `/_api/v1` endpoint: path and query parameters with their constraints (`uid` 32 lowercase hex, `{tag}` one percent-encoded segment, `number` from 1, `limit`, `cursor`), `dry_run`, `Idempotency-Key` and `If-Match`, request and answer bodies as JSON Schemas, the error codes and their statuses, the `RateLimit-*`, `ETag` and `Idempotent-Replayed` headers, and per operation the scope it needs (`security`, `x-gitquarry-scope`) and the permission on the repo (`x-gitquarry-permission`) |

Both come from the table the server registers its routes from, so neither
lists a route that doesn't answer or misses one that does. The document is
not held to `[api] max_response_bytes`.

```sh
curl -fsS -H "Authorization: Bearer $GQ_TOKEN" https://git.example.com/_api/v1/openapi.json > gitquarry-openapi.json
gq api spec > gitquarry-openapi.json   # the same document
gq api GET /                           # the index
```

### Batch reads

`POST /_api/v1/batch` runs up to 20 reads in one request, so an agent gets a
tree, a few files and a merge request in one round trip. It needs no scope of
its own: each read is checked as the `GET` it stands for.

```json
{"requests": [
  {"id": "tree",   "path": "/_api/v1/repos/<uid>/tree?path=src"},
  {"id": "readme", "path": "/_api/v1/repos/<uid>/blob?path=README.md&rev=v1.0"},
  {"id": "mr",     "path": "/_api/v1/repos/<uid>/merges/12"}
]}
```

The answer is `{responses: [{id, status, headers, body}]}`, in the order of
`requests`. Each entry is what that `GET` answers this token on its own: the
same status, body and `revision`, the same `not_found` for a repo it can't
see, the same `forbidden` outside its paths, and its `etag`, `retry-after`
and `ratelimit-*` headers. A failing read never fails the others.

- A `path` is a `GET` of a JSON endpoint, from `/_api/v1/`, with only the
  query parameters that endpoint documents, each once. Anything else is
  answered in its own entry and never run: no route (`not_found`), a route
  without `GET` (`method_not_allowed`), a file download, another batch, an
  undocumented or repeated parameter, a host, `.`/`..` segments in any
  spelling, or broken percent-encoding (`invalid_parameter`).
- The whole batch is refused (`invalid_parameter`) when it holds no reads,
  more than 20, an `id` empty, over 64 bytes or repeated, or an unknown
  field, or when the request has a query string; a body over 64 KiB is
  `request_too_large`.
- Rate limit: the batch counts once against the token's window and each
  read it runs once more, so 3 reads cost 4 requests. A read past the limit
  gets its own `rate_limited` entry. The batch's own `RateLimit-*` headers
  are its standing when it was let in; each entry's are its standing after
  that read.
- Size: the whole answer is held to `[api] max_response_bytes`. An entry
  that would take it past is answered `response_too_large` (400) instead,
  and the reads after it still run. A read is never cut short.

```sh
gq api batch tree='repos/<uid>/tree?path=src' readme='repos/<uid>/blob?path=README.md'
gq api batch --input reads.json
```

## API errors

Every `/_api/v1` failure is `{"code", "message", "hint"}`. `code` is one of
a closed list (below), and each code always carries the same HTTP status,
whatever the endpoint. `message` and `hint` are text and may be reworded;
`hint` is always a string saying what to do next (the request or command that
fixes it). A new code is a new release, never a reuse of a close one.
`/_packages/*` answers with these codes when core refuses the request, and
with the registry's own (`quota_exceeded`, `scope_mismatch`, `busy`, ...)
when `gitquarry-artifacts` does.

| `code` | HTTP | Meaning |
|---|---|---|
| `unauthenticated` | 401 | No bearer credential was sent. |
| `invalid_token` | 401 | Malformed, unknown, revoked or expired token, or its owner is gone. |
| `forbidden` | 403 | The token's scopes, ceiling, paths or owner's permission don't allow it. |
| `not_found` | 404 | No such endpoint, repo, revision, path, merge request, release, user, group or token for this token. |
| `method_not_allowed` | 405 | The endpoint doesn't take that method. |
| `invalid_cursor` | 400 | A `cursor` this server did not issue for this listing. |
| `invalid_parameter` | 400 | A parameter, header, path or body field is missing or invalid. |
| `response_too_large` | 400 | The answer is over `[api] max_response_bytes`. |
| `request_too_large` | 413 | The request body is over what the write accepts. |
| `idempotency_key_reused` | 422 | The `Idempotency-Key` was used for a different request. |
| `idempotency_key_in_use` | 409 | The first request with this key is still running. |
| `already_exists` | 409 | A repo, release, branch, user or group with that name exists. |
| `edit_conflict` | 409 | The thing changed between read and write; nothing written. |
| `precondition_failed` | 412 | `If-Match` names an older version of the resource; nothing written. |
| `invalid_state` | 409 | The merge request's status or draft state, or a group's subgroups, don't allow the action. |
| `last_owner` | 409 | The change would leave a group without an owner; nothing written. |
| `stale_head` | 409 | The review or commit names a branch head that is no longer current. |
| `merge_blocked` | 409 | A gate refuses the merge for now. |
| `merge_conflict` | 409 | The merge would conflict; nothing written. |
| `token_scope_full` | 409 | Adding the repos passes the most repos one token may name. |
| `rate_limited` | 429 | Over the rate limit; `Retry-After` says when to retry. |
| `internal` | 500 | Server-side failure; details only in the server log. |
| `artifacts_unreachable` | 502 | `/_packages/*` couldn't reach `gitquarry-artifacts`. |
| `artifacts_unavailable` | 503 | `/_packages/*` on an instance without `[artifacts]`. |

### Rate limits, replays and paging

A response to a request with a valid token, success or error, carries the
token's budget, as draft-ietf-httpapi-ratelimit-headers names the fields:

| Header | Value |
|---|---|
| `RateLimit-Limit` | Requests the token may make per window (`[api] requests_per_minute`). |
| `RateLimit-Remaining` | Requests left in this window. |
| `RateLimit-Reset` | Seconds until the window ends and the quota is whole again. |
| `RateLimit-Policy` | `<limit>;w=60`, the limit and its window in seconds. |
| `Retry-After` | On a `429` only: seconds to wait, equal to `RateLimit-Reset`. |
| `Idempotent-Replayed` | `true` only on a write answered from the stored record of its `Idempotency-Key`; a fresh answer doesn't carry it. |

A response without a valid token (no credential, a refused one, an unknown
route) carries no `RateLimit-*` field, so it tells nothing about any token's
budget. If that client address is past `[api] failed_auth_per_minute`, its
`429` carries only `Retry-After`.

Lists answer `{items, next_cursor}` and take `limit` (default 50, at most
`[api] max_page_size`, itself at most 100; `limit` over the maximum is
`invalid_parameter` and its hint names the maximum). No list gives a `total`:
counting would mean walking the whole history, tree or bucket listing.

`gq` maps the status to its exit code (see below): 401 and 403 to 3, 404 to 4,
409 and 412 to 5, 429 to 6, 5xx to 8, any other 4xx to 1.

## Command-line client (`gq`)

`gq` (crate `gitquarry-cli`) is a `gh`-style client of the `/_api/v1` API: it
reads, searches and edits repos, merge requests and releases without a local
clone. It is built to be driven by AI agents as much as by people: every
command takes `--json`, lists are small and paged, errors carry a stable code
and a hint, and it never prompts unless stdin is a terminal. It is a thin HTTP
client (no server crate linked in) and is not part of the server image yet;
build it with `cargo build --release -p gitquarry-cli` (binary `target/release/gq`).

```sh
# Mint an API token on /_account/pat (kind "API"), then:
gq auth login --host https://git.example.com --with-token < token.txt
gq auth status
```

| Command | What it does |
| --- | --- |
| `gq auth login --with-token` / `status` / `logout` | Store (from stdin, checked against `/whoami`), show, forget a token |
| `gq repo list` / `view` / `create` / `fork` / `edit` | Repos the token names; create needs `repo:admin` and an instance admin |
| `gq code tree` / `cat` / `log` / `diff` / `search` | Read a repo at any revision; `cat --lines A:B`, `search` is a fixed string |
| `gq search QUERY [--type repos\|merges\|commits\|code] [--repo NAME] [--namespace NS] [--status S]` | Search across the token's repos (`GET /_api/v1/search`); `--type code` needs `--repo` |
| `gq code commit --branch B -m MSG --put PATH=FILE --delete PATH --move FROM=TO [--base SHA] [--create-branch]` | Commit local files to a branch that is neither the default nor protected; without `--base`, the branch's head now |
| `gq token add-repo UID... [--ceiling TIER]` | Name repos this token created or forked in its own scope, by the uid `gq repo create` or `fork` printed (`repo:admin`; 32 per call, 256 per token; a repeat changes nothing) |
| `gq token audit [--since TIME] [--action ACTION]` | What this token did (`GET /_api/v1/tokens/self/audit`), newest first |
| `gq token renew [UID] [--days N]` / `revoke [UID] [--yes]` | Push a token's expiry to N days from now (default 90), or revoke it (asks first); this token unless a uid is given |
| `gq token list [--user NAME]` / `view UID` | Your tokens (`account:read`), or a user's for an admin (`admin:read`) |
| `gq user list [--username NAME]` / `view [NAME]` / `edit [NAME]` | Look users up; your own preferences (`--theme`, `--text-size`, `--density`, `--locale`); an admin's `--admin`, `--storage-quota BYTES\|none` |
| `gq user create NAME` / `delete NAME [--yes]` | Create or delete a user (admin, `admin:write`) |
| `gq group list` / `view` / `create [--parent PATH]` / `edit` / `delete [--yes]` | Groups, by path |
| `gq group member add` / `edit` / `remove GROUP USER [--role ROLE]` | A group's members (its owners) |
| `gq mr list` / `view` / `create` / `comment` / `review` / `edit` / `close` / `reopen` / `ready` / `draft` / `merge` | Merge requests, by number |
| `gq release list` / `view` / `create` / `edit` / `delete` | Releases, by tag |
| `gq release asset upload` / `download` / `delete` | Release assets, streamed both ways; `download -o -` writes to stdout |
| `gq api <METHOD> <PATH> [-F k=v] [-f k=v] [--input FILE]` | Any `/_api/v1` endpoint, raw JSON out |
| `gq api spec` | The OpenAPI document of every endpoint (`GET /_api/v1/openapi.json`); `gq api GET /` prints the index |
| `gq api batch ID=PATH... [--input FILE]` | Up to 20 `GET`s in one request (`POST /_api/v1/batch`), raw JSON out; exits 0 when the batch ran, whatever each read answered |
| `gq completion <shell>` | Shell completion script |

The repo is `-R/--repo namespace/name` (nested groups allowed), or `GQ_REPO`;
`gq repo view|fork|edit` also take it as an argument. `gq repo`, `gq code`,
`gq mr` and `gq release` look its uid up with `?full_name=` first, as
`gq search --repo` does (which never reads `GQ_REPO`, so a search stays
across repos unless asked). Every command has
`--help` with examples.

**Repo timestamps.** Every repo answer carries `created_at` and `updated_at`
(RFC 3339, UTC), stored in the repo's own config (`RepoConfig`). `created_at`
is set when the repo is created, forked, made from a template or seeded from a
peer; `updated_at` moves on every write of that config: settings edits, pushes,
being forked or starred. A repo created before 0.7.0 answers `null` for
`created_at`, and for `updated_at` until its config is next written; nothing
backfills them.

**Server and token.** The host is `--host`, else `GQ_HOST`, else the host last
logged in to. The token is `GQ_TOKEN`, else the one stored for that host in
`$XDG_CONFIG_HOME/gq/hosts.toml` (`~/.config/gq/hosts.toml`):

```toml
# Written by gq. Holds API tokens: keep it mode 0600.
default = "https://git.example.com"

[hosts."https://git.example.com"]
token = "gqpat_..."
user = "alice"
```

`gq` writes it 0600 in a 0700 directory and refuses to read it when group or
others can. There is no `--token` flag, so a token never lands in shell
history or a process listing, and `gq` never prints it (`--verbose` traces
method, URL and status only). `http://` is refused except to `localhost`,
`127.0.0.1` and `::1` unless `--allow-http`; redirects are followed only within
the same origin.

**Output.** Without `--json`, results are text for a person on stdout and
notes (next page, truncation, confirmations) on stderr. With `--json`, stdout
is exactly one JSON document: the server's answer as it sent it (lists keep
`items` and `next_cursor`), or on failure
`{"error": {"status", "code", "message", "hint"}}`, with a one-line message on
stderr. `code` is the server's (`not_found`, `stale_head`, `merge_conflict`,
...) or the client's (`usage`, `not_logged_in`, `config`, `network`, `io`,
`invalid_response`, `aborted`). Lists take `--limit` and `--cursor`; `--all`
follows `next_cursor` up to 1000 items and keeps the cursor to resume from.

**Writes.** `--dry-run` sends `?dry_run=true`: the server checks everything
and answers what it would do, changing nothing. `release asset upload
--dry-run` sends no file, only its size as `?size=`, which the server checks
against the 2 GiB cap. Each run sends a fresh
`Idempotency-Key`; pass `--idempotency-key` to make a retry of the same write
safe. `mr merge`, `release delete`, `release asset delete`, `token revoke`,
`user delete`, `group delete` and `group member remove` ask y/N on a
terminal and otherwise refuse with exit 2 unless `--yes`. A read answered
429 with a short `Retry-After` is retried once.

**Audit.** `GET /_api/v1/tokens/self/audit` (any API token, no scope needed,
rate-limited like every read) lists the writes the token itself made through
the API, newest first: `{items: [{at, action, repo, request_id, outcome}],
next_cursor}`. `repo` is the repo's current name (`null` for an event about
no repo), `request_id` the write's `Idempotency-Key` (`null` without one) and
`outcome` is `ok`, since only completed writes are recorded. It takes
`?since=` (RFC 3339, inclusive), `?action=` (such as `repo.create`), `limit`
and `cursor`. Another token's events never show, nor the client address,
user agent or details the instance-wide audit page keeps. An event about a
repo shows only while the token may read that repo: one it names at the
lower of its ceiling and your permission, one it created or forked but has
not added at your permission capped by its repo scopes; a token confined to
paths sees only the repos it names. Revoking the token deletes its trail.

**Exit codes.**

| Code | Meaning |
| --- | --- |
| 0 | success |
| 1 | any other error (bad response, local file, config, aborted) |
| 2 | usage error, or a destructive command without `--yes` and without a terminal |
| 3 | not authenticated or not allowed (401, 403, no token configured) |
| 4 | not found (404) |
| 5 | conflict or failed precondition (409, 412) |
| 6 | rate limited (429; the message gives `Retry-After`) |
| 7 | network or transport failure (DNS, refused, TLS, timeout) |
| 8 | server error (5xx) |

**For agents.** Set `GQ_HOST`, `GQ_TOKEN` and `GQ_REPO` once, add `--json`, and
branch on the exit code and `error.code`:

```sh
export GQ_HOST=https://git.example.com GQ_TOKEN=... GQ_REPO=team/api
gq api spec                                    # every endpoint, its parameters and scopes
gq code tree src --json                        # what is there
gq code cat src/auth.rs --lines 1:120 --json   # read a file without cloning
gq code search "fn login" --json               # find where something lives
gq code log src/auth.rs --limit 5 --json       # who touched it last
gq code commit --branch fix-login --create-branch --put src/auth.rs=auth.rs -m "Fix login redirect" --json
gq mr create --source fix-login --target main --title "Fix login redirect" --json
gq mr view 12 --json                           # reviews, head_sha, mergeability
gq mr review 12 --approve --head <head_sha> --json
gq mr merge 12 --strategy squash --dry-run --json && gq mr merge 12 --strategy squash --yes --json
```

A large file comes back cut on a line boundary with `"truncated": true` and
`end_line`; ask again with `--lines <end_line+1>:`.

## Project layout

| Crate | Role |
| --- | --- |
| `gitquarry-server` | The shipped `gitquarry` binary: CLI, setup wizard, wiring |
| `gitquarry-core` | ssh://, smart-HTTP, git browsing, storage, crypto, auth |
| `gitquarry-domain` | Repo/user/group domain layer and maintenance commands |
| `gitquarry-webui` | Browsing and management UI, login, settings, search |
| `gitquarry-wire` | Shared wire types |
| `gitquarry-auth-crypto` | Password hashing, TOTP, OIDC, WebAuthn (passkeys) |
| `gitquarry-gpg` | GPG key handling and signature verification |
| `gitquarry-i18n` | Locale catalog |
| `gitquarry-mirror-external` | External mirror sync engine |
| `gitquarry-forge-clients` | GitHub, GitLab and Codeberg API clients |
| `gitquarry-federation` | The optional `gitquarry-federation` binary and its library |
| `gitquarry-tracker` | The optional `gitquarry-tracker` binary (issues, boards, milestones) and its library |
| `gitquarry-artifacts` | The optional `gitquarry-artifacts` binary and its library |
| `gitquarry-cli` | The `gq` command-line client of `/_api/v1` (see above) |
| `gitquarry-test-support` | Shared fixtures for the integration tests (dev-only) |

The storage engine is [`s3db`](https://git.yerasuu.com/yerasuu/s3db), a
separate project consumed as a tag-pinned git dependency.

`develop` and `master` carry the core, external mirroring and the optional
federation, tracker and artifacts modules. The remaining optional module
lives on its own branch, a snapshot of the last state where it built:
`feature/cicd` (CI/CD runner and SDKs).

## Learn more

- [CHANGELOG.md](CHANGELOG.md) — what changed in each release
- [tag-changelog/](tag-changelog/) — the technical notes per release; the
  running version's are served at `/_changelog`
- [docs/](docs/) — design notes and roadmap
- [CLAUDE.md](CLAUDE.md) — project conventions

## Licence

[AGPL-3.0-or-later](LICENSE).
