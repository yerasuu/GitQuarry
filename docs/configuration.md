# Configuration

Every `gitquarry.toml` key, the external mirror settings and the webhook settings. Webhook delivery format is in [webhooks.md](webhooks.md).

[Back to the README](../README.md)

`gitquarry.toml` lives at the project root. It is resolved from
`GITQUARRY_CONFIG`, then the working directory, then the git root, then the
user-global path.

```toml
allow_push_create = true   # off by default: pushing an unknown repo fails
push_create_visibility = "private"   # of the repos it creates: private | limited | unlisted | public
max_repos_per_account = 0  # most repos a user, or a top-level group with its subgroups, may have; 0 = no limit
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
# allow_insecure_http = true          # needed for an http:// endpoint_url, refused otherwise (see "Plain http endpoints")
passphrase = "..."         # mandatory: encrypts everything uploaded

# [web]
# enabled = true                 # false: no web pages, login or setup wizard; git, the API and the rest stay (operations.md)

# [ssh]
# hybrid_host_key = true         # false: only the Ed25519 host key, without the post-quantum hybrid one (post-quantum.md)

# [api]                          # /_api/v1 limits: lower them, never past the ceiling
# requests_per_minute = 120      # per token (up to 1200)
# failed_auth_per_minute = 30    # per client address (IPv6: per /64), missing or refused token (up to 300)
# max_page_size = 100            # items per listing page (up to 100)
# max_response_bytes = 1048576   # per response body (4096 to 8388608)
# path_required_above_mib = 256  # log and search on a larger repo need a path (0 to 65536)
# max_token_lifetime_days = 365  # most days a new or renewed access token (a federation one too) may live; 0 = no maximum (up to 3650)
# max_sensitive_token_lifetime_days = 90  # the same for one with repo:admin, repo:create, groups:write or confidential_issues:* (1 to max_token_lifetime_days)
# max_admin_token_lifetime_days = 30      # the same for one with admin:* or an admin_* permission (1 to max_sensitive_token_lifetime_days)

# [lfs]                            # Git LFS objects over HTTP
# max_object_bytes = 2147483648    # largest upload, spooled to TMPDIR while hashed; 413 past it (1 MiB to 64 GiB)
# max_concurrent_downloads = 16    # downloads at once, each decrypted whole to TMPDIR first; 503 past it (1 to 1024)

# [webhooks]                       # where repo webhooks may be delivered
# allow_http = false               # also accept http:// destinations
# allow_hosts = []                 # exact host names trusted to resolve to private space
# allow_cidrs = []                 # ranges or single addresses delivery may reach

# [mirrors]                        # external and publish mirrors
# pack_max_memory_mib = 2048       # memory each git process on their packs may take; unset = no limit

# [mirrors.forges."ghes.example.com"]      # one external forge host, quoted
# asset_trusted_cidrs = ["10.0.0.0/8"]     # private ranges its release asset redirects may reach

# [maintenance]                    # off by default
# repack_at_packs = 50             # repack a repo after a push or pull that leaves it with this many packs (2 to 10000); 0 = never

# [hooks]                         # the pre-receive hook's operator log
# log_max_mib = 16                 # size at which gitquarry-hook.log rotates (default 16)
```

A key that `gitquarry.toml` doesn't have, nearly always a misspelt one, is
ignored with a warning that names it, in the log at startup and in `gitquarry
config check`, also when it comes from `--set` or a `GITQUARRY__*` variable. In
`[api]`, `[lfs]`, `[web]`, `[webhooks]`, `[mirrors]` and `[maintenance]` it stops
startup instead.
`gitquarry-tracker` and `gitquarry-artifacts` warn in their logs in the same way
about theirs; `gitquarry-federation` refuses to start.

An ssh push to a repo that doesn't exist is refused, as a fetch of it is, unless
`allow_push_create = true`. Then it creates the repo, when the pusher may write
in that namespace, with `push_create_visibility`: `private` unless set, whatever
the visibility of the other repos there. A push over HTTP never creates a repo.
Under a name that a repo moved away from, the new repo is
no more open than the moved one either, even if that one was deleted since
(`limited` and `unlisted` together give `private`). Repos that exist are not
changed by these keys. Both can be given as `GITQUARRY__ALLOW_PUSH_CREATE` and
`GITQUARRY__PUSH_CREATE_VISIBILITY` or with `--set`; any other visibility stops startup.

`max_repos_per_account` (`GITQUARRY__MAX_REPOS_PER_ACCOUNT`, `--set`) limits how
many repos an account may have, whichever way it gets them: the web, the API,
`gq`, a token with `repo:create`, a fork (from a peer too), a template, an ssh
push or a move from another account. There is no limit unless it is set to 1 or
more.

- An account is a user, or a top-level group with all its subgroups. A repo
  counts for the account whose name its path starts with, whoever created it, so
  one in a group never counts for a person. Only instance admins create
  top-level groups, and subgroups share the group's limit. Repos with no
  namespace share one limit.
- Deleted repos count until they are purged, 30 days later or when an instance
  admin does it before. Restoring one is therefore never refused.
- Instance admins have no limit, wherever they create or move a repo, and
  neither do the operator's commands (`gitquarry repo create`, `repo move`,
  `restore`). What they create counts for the account like any other.
- Repos beyond a limit set later stay as they are; the account gets no more
  until it is under it.
- Creations at once never add up to more than the limit, also with two servers on
  the same bucket, as long as both have the key: during a blue/green deploy that
  introduces it, the old one doesn't. One cut by a crash may count for up to a day.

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

Release assets of a GitHub mirror are downloaded from the address the forge
redirects to, which must be on the public internet: `https`, the default port,
a DNS name. A GitHub Enterprise Server whose asset storage is on a private
network needs its ranges declared for its host:

```toml
[mirrors.forges."ghes.example.com"]
asset_trusted_cidrs = ["10.0.0.0/8"]
```

The key is the host in the mirror's URL, quoted, without scheme, port or
wildcard (an IP literal works, with or without brackets for IPv6). The ranges
apply to redirects that come from mirrors of exactly that host and to no other
forge, not even a subdomain, because the forge chooses where it redirects and
what is fetched there is stored as the asset: declare a range only for a forge
you trust with everything in it. Mirrors of the same host on different ports
share its ranges. Only the listed ranges (CIDRs or single addresses, host bits
zero) are allowed as redirect targets, and a target inside them may then use
plain `http`, another port or an IP literal; every other private address stays
refused, and a cloud metadata address only when listed exactly. Redirect hops
connect straight to the resolved address and ignore `HTTP_PROXY`/`HTTPS_PROXY`.
A malformed entry, a host name as a range for instance, stops startup, and so
does the former `[mirrors] asset_trusted_cidrs`, which opened its ranges to
every forge; `gitquarry config check` prints the ranges per host.

`[mirrors] pack_max_memory_mib` limits the memory of each git process that
reads or writes the packs a mirror exchanges with its forge (`index-pack`,
`unpack-objects`, `pack-objects`, and the `rev-list` that checks what arrived),
or the pack a history publish mirror keeps in the bucket. A
small pack can be made to need far more memory than its size, so set it when a
forge, or whoever can push to a repository mirrored from it, isn't trusted with
this server's. Past it the run is stopped and the mirror's refs show an error
that names the key; the next run tries again. There is no limit by default,
because a large repository or file needs a lot too, and `index-pack` more the
more processors there are. It is a watch, not a hard limit: it looks ten times a
second, adds up nothing between processes, and works on Linux only. It covers
neither fetches from federation peers, which have a fixed limit, nor clones and
pushes to this server. `gitquarry repack` and merges made on this server aren't
covered either, even in a repository mirrored from a forge. Like every key it can be given as
`GITQUARRY__MIRRORS__PACK_MAX_MEMORY_MIB` or `--set mirrors.pack_max_memory_mib=2048`.

`[maintenance] repack_at_packs` makes the server run `gitquarry repack` by
itself: each push adds a pack to the bucket, and after a push, merge, API
commit or external mirror pull that leaves a repo with that many, they are
consolidated into one (or more, of up to 1 GiB each; packs of half that or more
don't count). It is off by default (`0`). The packs are counted in the bucket, so those of a push that
failed after its upload count too: the repack deletes them and corrects the
repo's size, which didn't include them. It keeps what the command keeps, such as the
objects of refs an external mirror deleted that can still be restored. Weigh
before turning it on:

- The repo is downloaded whole to `TMPDIR` and its new packs uploaded. Clones,
  pushes and pages of that repo wait until it ends; other repos don't. One repo
  is repacked at a time.
- A low number repacks a busy repo often: start at 50 or more.
- What the server pulls from an external mirror counts too, also just before
  serving a clone, which then waits for the repack like any other. `gitquarry
  mirror sync` runs outside the server and doesn't start one; the next push or
  pull does.
- A failure is logged (`automatic repack failed`), changes nothing for clients
  and isn't tried again for an hour.
- Stop any server up to 0.7.0 on the same bucket first: it can lose a push that
  is under way during a repack.

The local copy of a repo (`--mirrors-dir`) drops the packs the bucket no longer
has the next time it is opened after a repack, by the server or the command.
The key can be given as `GITQUARRY__MAINTENANCE__REPACK_AT_PACKS` or
`--set maintenance.repack_at_packs=50`.

`gitquarry-hook.log`, in each mirror's git directory, is the pre-receive hook's operator log, one append per
push. Once it passes `log_max_mib` the file moves to `gitquarry-hook.log.1`,
replacing the previous rotation, and a fresh log starts: two generations at
most, so it never grows without bound. A push never fails because of rotation.

Every secret, here and in the federation, tracker and artifacts configs
(`passphrase`, `internal_token`, `internal_token_previous`, and a bucket's `access_key_id` and
`secret_access_key`), can be a literal, `env:NAME` (environment variable
`NAME`) or `file:/abs/path` (the file's contents minus one trailing newline, as
Docker secrets and systemd credentials write them). A missing variable, a
missing, unreadable or empty file, or a relative path stops startup with an
error naming the key and the source, never the value. A literal that itself
starts with `env:`, `file:` or `literal:` takes a `literal:` prefix, removed
once: `"literal:env:x"` is the value `env:x`. A `file:` secret that
group or others can write stops startup, and one they can only read logs a
warning (Docker mounts secrets 0444); a config holding a literal secret is held
to the same rule. `gitquarry config check` runs all of this without starting
the server.

A module's `internal_token` can change without stopping both sides of the pair
at once: each side also accepts `internal_token_previous` when it is set, while
it always sends `internal_token`. `gitquarry rotate internal-token --out FILE`
writes a new token to a new 0600 file and prints the three phases that roll it
out; see [secret-rotation.md](secret-rotation.md).

Writes that can't reach the bucket right away are spooled locally and replayed
by the server, at startup and every minute. Each bucket's spool lives under the
user's data dir (`~/.local/share/gitquarry/<bucket>` on Linux) unless
`[buckets.<name>.resilience] local_dir` says otherwise; a relative path there
resolves against the directory holding `gitquarry.toml`.

An on-disk s3db cache (`[buckets.<name>.resilience.cache.backing]` with
`kind = "disk"` or `"redb"` and a `dir`) is emptied every time the server
starts and belongs to one server, since each would fill up to the whole
`max_bytes`. A clean stop deletes it, and the next start what a crash left. A
relative `dir` lands under the user's cache dir
(`~/.cache/gitquarry/s3db-cache/<bucket>/<dir>` on Linux), and a second
server on the same directory refuses to start. Git hooks and the one-shot
commands (`fsck`, `migrate`, `backup`...) always cache in memory and never
touch it.

`resilience.cache.ttl_ms` (milliseconds, 30 s by default) is how long the server
may miss a change another process made in the bucket. Users, groups, tokens,
passkeys, SSH keys, grants and repo configs are the exception: they are cached
for two seconds at most, always in memory, so an access revoked from the
command line or another instance stops working within that time.

Three keys under `[buckets.<name>.resilience]` have a new name since 0.8.0:
`base_backoff` is `base_backoff_ms`, `circuit_breaker.open_duration` is
`circuit_breaker.open_duration_ms` and `cache.ttl` is `cache.ttl_ms`, still in
milliseconds. The old ones keep working with a warning; both names of one key in
the same section stop startup.

To run federation alongside, add a `[federation]` section with
`internal_bind`, `internal_token` and `federation_url` (see
`deploy/gitquarry.minio-test.toml.example`); without it, the federation routes
answer 503. Core reaches peers itself for the remote browse/fork `git fetch`
and the remote PR tab, under the same rule as federation below: `https://`
(or `ssh://`) to public addresses only, pinned to the addresses it checked,
no redirects. `allow_insecure_peers = true` in that `[federation]` section
lifts it for a lab, like the key of the same name in
`gitquarry-federation.toml`.

An `ssh://` peer named by host is reached at the checked address, so
`~/.ssh/config` blocks for its name, `core.sshCommand`, `GIT_SSH_COMMAND` and
`SSH_AUTH_SOCK` do not apply to it; its host key must be in `known_hosts`
under the name. See
[federation-concept.md](federation-concept.md#ssh-configuration-for-ssh-peers).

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

The other keys of `gitquarry-federation.toml`: `passphrase` (the bucket's),
`instance_name` (required: what this instance calls itself in gossip and in a
sister handshake, so the name others must link it under; same rule as a peer
name, ASCII letters, digits, spaces and `.`, `_`, `-`, `:`),
`listen` (an ip:port on loopback), `core_internal_url` (core's `internal_bind`
address with the `/_internal` path, for example
`http://127.0.0.1:8090/_internal`; also on loopback), `allow_non_loopback`
(false; true lets those two leave loopback, with a warning at startup when
`internal_token` would travel over plain HTTP),
`internal_token` and the optional `internal_token_previous`, `own_web_base_url`
and `own_git_base_url` (this instance's public URLs, both needed to start
gossip or a sister handshake; held to the same rule as a peer's, so `https://`
and no internal address unless `allow_insecure_peers = true`), `seed_peers` (default none), `gossip_interval_secs` (300),
`auto_link_min_sources` (3, at least 1; only manually linked peers count), `auto_link_min_age_secs` (86400),
`rate_limit_public_max` (60) and `rate_limit_public_window_secs` (60) for
unauthenticated `/_api/*` and `/_federation/*` callers per client address,
`rate_limit_token_max` (120) and `rate_limit_token_window_secs` (60) per token
owner, `rate_limit_peer_override_by_ip` (true) and
`sister_reconcile_interval_secs` (300). A key it doesn't know stops startup.
Behind a reverse proxy set
`trust_forwarded_for = true` in `gitquarry.toml`, or every caller shares the
proxy's address and one public rate limit; core and `gitquarry-federation` must
be upgraded together. The full description is
[federation-concept.md](federation-concept.md).

To run the issue tracker, add a `[tracker]` section with `internal_bind`,
`internal_token` and `tracker_url`; `internal_bind` and the tracker's `listen`
must be loopback unless `allow_non_loopback = true` is set (in `[tracker]` and in
`gitquarry-tracker.toml`; startup then logs a warning). The tracker reads its own
`gitquarry-tracker.toml` (`passphrase`, a loopback `listen`, `core_internal_url`,
`internal_token`, and optionally `shutdown_grace_secs`, default 120, 1 to 3600).

`allow_non_loopback` does not encrypt anything: both listeners speak plain HTTP,
and every request between core and the tracker carries `internal_token`, enough
for whoever reads it off the network to call either API as any user. Run core
and the tracker on different hosts only over a private network nobody else is on
(a WireGuard tunnel, a dedicated VLAN), or over TLS: leave both listeners on
loopback without `allow_non_loopback`, put a TLS-terminating proxy in front of
each, and use its `https://` address in `tracker_url` and `core_internal_url`.
Firewall the ports to the other host either way. `[federation]` and
`[artifacts]` have no such option: core's `internal_bind` for them is always
loopback.

The same goes for the addresses each side calls: `tracker_url`, `artifacts_url`,
`federation_url` and every module's `core_internal_url` get `internal_token` with
each request. An `http://` one whose host isn't `localhost` or a loopback IP is
accepted but logged as a warning at startup (`gitquarry config check` prints it
for the three in `gitquarry.toml`), since it is only safe over a private network
like the above; use `https://` otherwise. `gitquarry-federation` also refuses a
`core_internal_url` off loopback, `https://` included, without
`allow_non_loopback = true`. These calls ignore `HTTP_PROXY`, `HTTPS_PROXY` and
`ALL_PROXY` and fail on a redirect, so each address must be the final one and
reachable directly.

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
409 `too_many_versions`; deleting versions or raising the limit makes room.

Deleting a version or a package gives its bytes back to the quota, except for
a file another version of the same owner still uses. `npm unpublish` does it
for npm, and `DELETE /_api/v1/packages/...` for both formats
([api.md](api.md)); either needs a maintainer of the namespace. There is no
undo.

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
instead; `npm view`, `npm unpublish` and other clients still get the 413 and
must raise `max_packument_bytes` or keep the package's version count down
(`DELETE /_api/v1/packages/...` works whatever the size).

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
internal_bind = "127.0.0.1:8095"           # core's loopback API for artifacts
internal_token = "..."                     # non-empty, same as gitquarry-artifacts.toml's
# internal_token_previous = "..."          # only while rotating, see secret-rotation.md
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
| `/_packages/<namespace>/npm/<name>/-rev/<rev>` | `PUT`, `DELETE` (`npm unpublish` of a version, of the package) |
| `/_packages/<namespace>/npm/<name>/-/<filename>/-rev/<rev>` | `DELETE` (the last step of `npm unpublish`) |

Authenticate with an API personal access token from `/_account/pat` (kind
"API") holding `packages:read` (download) or `packages:write` (publish, delete), sent
as `Authorization: Bearer`; such a token needs no repo, and says [in which
namespaces](api.md#packages) it holds them. API tokens carry
scopes (`repo:read`, `repo:write`, `repo:merge`, `repo:admin`, `repo:create`, `tracker:read`,
`tracker:write`, `packages:read`, `packages:write`, `account:read`,
`account:write`, `admin:read`, `admin:write`) and may confine a repo to
paths; they work on `/_api/v1` and `/_packages/*` and are refused by git, and
git tokens are refused by both. What it may do is the
lower of its scope and your own permission over the namespace (reporter to
download, developer to publish, maintainer to delete). A logged-in browser session works too, with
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

Tarball URLs are built from the public URL set in `/_settings/network` or with
`gitquarry settings network`, or from the request's host when it is unset. Bodies stream through core both
ways; a transfer that moves no byte for 5 minutes is cut, and errors are JSON
`{"code", "message", "hint"}`.

The addresses of Git LFS transfers, the links in the API's answers and the http
clone URL on a repository's page follow the request's `Host` and `X-Forwarded-Proto`; without the latter they take the scheme of the public URL,
if the request came to its host. See
[operations.md](operations.md) for what a reverse proxy must send.

Passkeys stay off until the instance's public URL is set in
`/_settings/network`: they are bound to that origin, never to whatever `Host`
a request carries.

Users, groups, per-repo settings and the SSH host key are not local files:
they live encrypted in the bucket under `.conf/`, so a fresh container keeps
its identity.


## External mirror settings

Each external mirror is set up in the repo's mirrors tab and stored in the
bucket, not in `gitquarry.toml`. Beside the URL, token, provider and
direction, a mirror carries these settings; every one is off or empty unless
set, except the two retentions, which run at 30 days:

| Setting | Default | Meaning |
|---|---|---|
| `branch_patterns` | empty (every branch) | Short branch names or globs (`main`, `release/*`) the mirror syncs. |
| `tag_patterns` | empty (every tag) | Short tag names or globs (`v*`, `release/**`); a full `refs/...` name is refused. At most 64. |
| `move_tags` | off | Move a tag on the other side when it moved on one side. Never a protected tag. |
| `deletions` | `off` | `off` leaves a ref deleted on one side alone on the other; `confirm` queues each deletion for approval; `auto` applies it on the next sync. Valid with every direction: `push_only` only ever deletes on the forge, `pull_only` only here. On a mirror created before upgrading to the version that added this check, the first sync with deletions on deletes nothing. |
| `max_deletions_per_run` | unset: 5 or a tenth of the synced refs (rounded up), whichever is smaller | 1 to 1000. A run that would delete more applies none. |
| `applied_retention_days` | unset: 30 | 1 to 365. How long the record of a deletion the mirror applied is kept: until then `gitquarry mirror restore` can recreate the ref and `gitquarry repack` keeps its objects. |
| `release_trash_retention_days` | unset: 30 | 0 to 365. Days a release or asset this mirror deleted here stays in the release trash; then its sync **deletes the bytes for good**. 0 never purges. See [mirror-releases.md](mirror-releases.md#release-trash). |
| `on_diverge` | `manual` for every class | What happens when an object changed on both sides, per class: `branches`, `tags`, `releases`, `assets`. `manual` touches neither side and marks it diverged. `local_wins` (needs a direction that pushes), `remote_wins` (needs one that pulls) and `newest_wins` (needs `bidirectional`) overwrite the losing side automatically: for branches and tags as a recorded, restorable forced sync; for `releases` by copying the winner's title, notes and flags, with the losing version kept in the release's link (the last 3) and audited as `mirror.release.force`. For releases `newest_wins` compares creation/publication dates and decides only when they are more than 10 minutes apart and neither side is a mirror's copy. `assets` is stored but has no effect yet. Releases: [mirror-releases.md](mirror-releases.md). |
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
would. Releases have their own rules (see [mirror-releases.md](mirror-releases.md)); the `assets` level does nothing yet.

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
resolution off, keeps deletion records for 30 days, and forgets a
`release_trash_retention_days` of 0 (never purge). Set them again after
upgrading back.

## Plain http endpoints

An `endpoint_url` that starts with `http://` is refused unless
`allow_insecure_http = true` is set beside it, in the `[buckets.<name>]` of an
`s3` driver and beside `driver` in each module's file. What is stored is
encrypted before it is sent, but object names, sizes and the signed requests
travel in the clear, and whoever is on the way can drop or replay them: keep it
for a store on the same machine or on a private network. It is `false` by default
and an `https://` endpoint ignores it.

## What the bucket has to allow

- **Conditional writes.** The server behind an `s3` or `r2` bucket must honour
  `If-None-Match` and `If-Match` on `PUT`: they are what keeps two pushes, or two
  servers, from overwriting each other. AWS S3, Cloudflare R2, MinIO and RustFS
  do. It is checked before the first write of every process and of every bucket it
  opens, backup destinations included. On a server that ignores either header all
  writes fail with "this S3 endpoint doesn't honour conditional writes" and nothing
  is stored; reads go on working. Upgrade that server or move to another.
- **Read, write, list and delete** on the whole bucket. A policy that names
  prefixes has to include `.conf/s3-delete-probe/`, where that check and the one for
  conditional deletes store a small object and delete it: without write access
  there, no write is made anywhere.
- Without delete access, each process that writes leaves one or more small objects
  under `.conf/s3-delete-probe/`, in a backup destination too. They hold no data, no
  backup copies them and they can be deleted at any time.
- A server over a bucket or replica that is only to be read needs read and list
  access alone, once a server of the same version has started on the bucket with
  write access: that one stores the ssh host keys and brings the data up to date. It
  warns at startup that a test write failed, as does any other server whose bucket
  takes no writes.

A large object is downloaded to the temporary directory (`TMPDIR`) under a name
like `.gitquarry-download-*` or `.s3db-download-*`. A process that is killed can
leave one there, sealed as in the bucket: delete it once nothing is running.

## Endpoints without conditional deletes

Removing a token, a user, a group, a package version, a renamed repo's old name
and much else is a delete that must only succeed if the object is still the one
that was read, sent as a `DELETE` with `If-Match`. AWS S3 honours it; MinIO
ignores it and R2 may. There the object is replaced instead, on the condition
that it hasn't changed, by a marker: the 20 bytes `s3db deleted object` and a line
feed. GitQuarry takes a marker for no object: it isn't read, listed, backed up or
copied to a replica, and creating the object again replaces it. There is nothing to
configure.

- A marker stays in the bucket until its object is created or deleted again. To
  remove them, stop every process that uses the bucket, modules included, and
  delete the objects with exactly that content.
- GitQuarry 0.7.0 and earlier take a marker for a damaged object, and so does any
  version that opens as a `local` bucket the files a raw copy (`mc mirror`,
  `rclone`) made. Remove them first, in that copy or before going back.
- Credentials that may write but not delete get markers on any endpoint.

A config with `allow_unconditional_delete`, which builds before the 0.8.0 release
needed on those endpoints, still loads: the key has no effect and is logged as a
warning at startup and by `gitquarry config check`. Remove it.
