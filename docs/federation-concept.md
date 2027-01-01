# Federation between GitQuarry instances

Status: describes the code on `develop`. Where an older design document
(`docs/federation-binary-split-concept.md`, `docs/federation-test-catalog.md`)
disagrees with this one, the code is the tie-breaker and this document follows
it. Written for the project owner and for operators who configure and run
federation.

Federation is optional. Without a `[federation]` section in `gitquarry.toml`
core runs standalone and every federation route answers 503
("federation is not configured on this instance").

## 1. What it is

Independent instances (each with its own bucket, S3 provider, passphrase and
users) can be linked. A linked instance's public repos can be listed, browsed
and forked from the local one, and a user can act on the other side with a
fine-grained token. Nothing is shared at the storage level: every cross-instance
call goes through the other instance's public HTTP surface or its git URL, never
its bucket.

A link is **unidirectional**: A links B without B doing anything; B links A
separately if it wants the reverse. Two independent `Peer` records in two
buckets.

Four layers:

1. **Link and discovery.** Which instances this one knows, and which repos they
   list as public (`/_api/*`, gossip).
2. **Real content.** Browse a peer's repo through a local mirror fetched with
   `git fetch`, and fork it into this instance.
3. **Search.** Metadata of peers' public repos, plus content of mirrors that
   already exist locally.
4. **Collaboration on private repos.** Fine-grained access tokens, a per-user
   credential for a peer, and a merge-request API and tab.

## 2. Process layout

Two processes per instance, talking only over loopback HTTP:

| Process | Binary | Listens on | Config file |
|---|---|---|---|
| core | `gitquarry` (crates `gitquarry-server`, `gitquarry-core`, `gitquarry-webui`) | the public web and ssh ports, plus `[federation].internal_bind` (loopback) | `gitquarry.toml` with `[federation]` |
| federation | `gitquarry-federation` | `listen` (loopback) | `gitquarry-federation.toml` |

- Core's public web port is the only externally reachable port. Other instances
  reach federation through core, which proxies `/_api/*` and `/_federation/*`
  byte for byte (2 MiB body cap) to federation's `listen`.
- Both directions of the loopback calls carry the shared `internal_token`
  (`x-internal-token`, plus a wire protocol version header; a mismatch is 401 or
  409). Federation's whole router requires it, not only its `/_internal-out/*`
  part.
- Core's `/_internal/*` API binds `internal_bind`, which must be a loopback
  address (core refuses to start otherwise). Federation's own `listen` is NOT
  validated as loopback by the code (see section 11): keep it on `127.0.0.1`.
- Federation owns `.conf/peers`, `.conf/tokens` and `.conf/peer-tokens/<uid>/`
  in the same bucket as core (same passphrase, same cipher). Core never reads
  them directly.
- Everything stored is sealed like the rest of the bucket. A decrypt failure is
  a hard error.

### Deployment contract

Core and `gitquarry-federation` are upgraded **together**. The loopback contract
between them changed in the unreleased line (for example
`/_internal-out/credential/{peer}` now returns `web_base_url` and `link_id`
because core sends a user's credential to the address federation bound it to),
and the wire version header only catches a protocol version mismatch, not every
field change. Deploy both from the same release and restart both.

Other operational points:

- `internal_token` must be identical in both configs. `internal_token_previous`
  (optional, both sides) is accepted while rotating and never sent
  (`docs/secret-rotation.md`; `gitquarry rotate internal-token`).
- `passphrase` in `gitquarry-federation.toml` must equal the bucket passphrase in
  `gitquarry.toml`.
- `core_internal_url` in `gitquarry-federation.toml` must include the
  `/_internal` path segment, for example `http://127.0.0.1:8090/_internal`
  (federation appends `repos/public` etc. to it).
- `trust_forwarded_for = true` in `gitquarry.toml` is needed behind a reverse
  proxy. Core names the client to federation in `X-Forwarded-For` (the same
  client address core's own rate limits use, an IPv6 client counted as its /64),
  and federation's public rate limit keys on it. Without the setting every caller
  behind the proxy shares the proxy's single address and one rate-limit bucket.
  Turn it on only when the proxy always sets or appends that header; a client
  that can set it freely rotates its own bucket.
- `allow_insecure_peers` exists in both configs and must agree (section 9).
- SIGTERM/SIGINT: federation stops accepting, lets open requests finish for
  `shutdown_grace_secs` (default 120, range 1 to 3600), drops a gossip tick or a
  call to a sister under way (an auto-link being written is finished, a ban list
  already received is applied), starts no new gossip or sister-reconcile pass and
  exits; a second signal exits at once. Core probes
  federation's signed `/_internal/health` and reports `module:federation` down
  when it does not answer 200 within 2 s (wrong token 401, other wire version
  409; see `docs/operations.md`).
- Federation listens first and contacts gossip seeds in the background, so a slow
  or hostile seed does not delay startup.

## 3. Configuration

### `gitquarry.toml`, `[federation]` (optional)

| Key | Default | Meaning |
|---|---|---|
| `internal_bind` | required | Loopback address of core's `/_internal/*` API. Non-loopback is refused. |
| `internal_token` | required | Shared secret; empty is refused. |
| `internal_token_previous` | none | Accepted during a rotation, never sent. |
| `federation_url` | required | Federation's `listen` address, where core forwards its proxy routes. |
| `allow_insecure_peers` | `false` | Lets core's own peer calls (the layer-2 `git fetch`, the remote merge-request tab) use `http://` and internal addresses. Lab only. |

Related top-level key: `trust_forwarded_for` (default `false`).

### `gitquarry-federation.toml`

Resolved like core's: `GITQUARRY_FEDERATION_CONFIG`, then the current directory,
then the git root, then the user's global config. Storage keys are the same as
core's bucket (`driver`, `bucket`, ...). Secret values accept `env:NAME`,
`file:/path` or a literal. Flags: `--config PATH`, `--set KEY=VALUE`.

| Key | Default | Meaning |
|---|---|---|
| `passphrase` | required | Must match the bucket's. Empty refused. |
| `instance_name` | required | What this instance calls itself in gossip and in a sister handshake: the name others must link it under. Same rule as a new peer name (section 6). |
| `listen` | required | `ip:port` federation binds, on loopback. |
| `core_internal_url` | required | Core's `/_internal` URL (see above), on loopback. Any other path stops startup. |
| `allow_non_loopback` | `false` | Lets `listen` and `core_internal_url` leave loopback. Plain HTTP there carries `internal_token` in clear, so it is logged as a warning at startup and needs a private network or TLS ([configuration.md](configuration.md)); an `https://` `core_internal_url` doesn't warn. |
| `internal_token` / `internal_token_previous` | required / none | As above. |
| `own_web_base_url`, `own_git_base_url` | none | This instance's public URLs. Both are needed to initiate gossip and to take part in a sister handshake. They follow the rule for a peer's URLs: `https://` (the git one may be `ssh://`) and no internal address or `localhost`, unless `allow_insecure_peers`. Without them the instance still answers gossip but never initiates it, and answers a sister handshake with 503. If the git URL is not on the web URL's host a warning is logged, since other instances drop such an instance from gossip. |
| `seed_peers` | `[]` | Gossip bootstrap web URLs. An invalid one (or `http://` without the opt-in) stops startup. |
| `gossip_interval_secs` | `300` | Period of the gossip and auto-link tick. |
| `auto_link_min_sources` | `3` | Manually linked peers that must vouch for a candidate (auto-linked ones do not count). `0` is refused. |
| `auto_link_min_age_secs` | `86400` | Minimum time a candidate has been in the gossip table before auto-link. |
| `rate_limit_public_max` | `60` | Requests per window, unauthenticated, per client address. |
| `rate_limit_public_window_secs` | `60` | |
| `rate_limit_token_max` | `120` | Requests per window with a valid token, per token owner. |
| `rate_limit_token_window_secs` | `60` | |
| `rate_limit_peer_override_by_ip` | `true` | Whether a peer's own `rate_limit_override` applies (heuristic, section 8). `false` ignores every override. |
| `sister_reconcile_interval_secs` | `300` | Period of the sister ban-list reconciliation. |
| `allow_insecure_peers` | `false` | Permits `http://` peers, gossip candidates and seeds, and internal addresses. Lab only; logged as a warning at startup. |
| `shutdown_grace_secs` | `120` | 1 to 3600. |

A key that is not in this table or among the storage driver's stops startup.

There is no key for how often peers' repo lists are refreshed: federation fetches
a peer's `/_api/repos` on demand and caches the answer for 60 s per peer (a
failure for 5 s, doubling up to 60 s while the peer stays down). An expired
answer up to 5 minutes old is still served while the new one is fetched in the
background; only a peer with nothing to show is waited for, at most 3 s. At most
8 peers are asked at once, for at most 30 s per round.

`gitquarry config check` validates core's `[federation]` section and, when it
finds the module's own config, fails on whatever in it would stop
`gitquarry-federation` from starting (a warning while `[federation]` is absent).

## 4. Roles and who may do what

| Action | Gate (enforced in core before proxying) |
|---|---|
| `/_peers` (list, link, unlink, access level, ban, unban, rate limit, sister request) | session, CSRF, and `is_admin` or `is_federation_moderator`; all but a ban also ask who is there, as `/_users` does |
| `/_account/tokens` (own tokens, own peer credentials) | any logged-in user, CSRF; creating a token also asks who is there, as `/_account/pat` does; answered with `Cache-Control: no-store` |
| `POST /_remote_pulls/comment`, `POST /_remote_pulls/create` | any logged-in user, CSRF |
| `/_api/*`, `/_federation/*` | none at core; federation applies its own rules (sections 6 to 8, 10) |
| `/_remote/<peer>/<repo>` | core, see section 5 |

`is_federation_moderator` is a global `User` flag distinct from `is_admin`: it
grants the `/_peers` page without instance admin. Only an admin grants it.
`gitquarry federation` asks for no account: whoever can read the config and
its passphrase may run it, as with every other server command.

## 5. Routes

### Served by core

| Route | Notes |
|---|---|
| `GET /_remote/{peer}/{*repo}` | Browse a peer's repo from a local mirror. Views: summary, tree, blob, log, blame, commit, merge-requests tab. Details below. |
| `/_peers` GET/POST, `/_account/tokens` GET/POST, `POST /_remote_pulls/comment`, `POST /_remote_pulls/create` | Proxied to federation after the gates above, with `X-Gitquarry-User`, `-User-Uid`, `-Csrf`. For an action on the first two that changed something federation answers with `X-Gitquarry-Audit` (form-encoded `action`, `target`, `detail`; never a secret); core writes it to the audit trail under the session's user and takes it off the answer. Core waits up to 2 minutes for an action; one that gets no answer is recorded as `peer.unconfirmed`, `federation_token.unconfirmed` or `peer_credential.unconfirmed`. |
| `/_api/instance`, `/_api/repos`, `/_api/repos/{*name}`, `/_api/pulls` (GET, POST), `/_api/pulls/detail`, `/_api/pulls/comment`, `/_api/pulls/merge`, `/_api/banned-peers` | Public passthrough to federation; `Authorization` rides through unchanged. |
| `/_federation/gossip/announce`, `/_federation/gossip/peers`, `/_federation/sister/handshake`, `/_federation/sister/verify`, `/_federation/sister/ban-event`, `/_federation/sister/bans`, `/_federation/sister/end` | Public passthrough. Instance to instance, over the internet, not loopback-only. |
| `/_internal/*` on `internal_bind` | Federation to core: `authorize`, `repos/authorize-and-summarize`, `repos/visible`, `repos/public[/{*name}]`, `repos/uid-for-name`, `token-lifetime`, `merge-requests[/list|/comment|/merge]`, `repos/fork-from-remote`. |

There is no `/_profile/<user>/tokens` and no `/_peers/{name}/ban`: tokens live at
`/_account/tokens`, and every `/_peers` mutation is one `POST /_peers` with an
`action` field (`add_peer`, `delete_peer`, `set_access_level`, `ban_peer`,
`unban_peer`, `set_rate_limit`, `request_sister`, `end_sister`).

An instance with `[web] enabled = false` still serves every route its peers
call: `/_api/*`, `/_federation/*` and git. Its own pages (`/_remote`,
`/_peers`, `/_account/tokens`, `/_remote_pulls/*`) answer 404, and
`gitquarry federation peer|sister|token` on the server does what `/_peers` and
the token half of `/_account/tokens` do. The commands change the bucket, not
the running `gitquarry-federation`, which can take up to a minute to use a new
rate limit or peer list; what a peer may do changes at once. Peer credentials
have no command, since only this instance's own pages use them.

### Served by federation (`listen`, reached only through core)

- Public group, rate limited (section 8): the `/_api/*` and `/_federation/*`
  routes above.
- Session group: `/_peers`, `/_account/tokens`, `/_remote_pulls/comment`,
  `/_remote_pulls/create`.
- `GET /_internal/health` (core's readiness probe).
- Core-only lookups `/_internal-out/*`: `peer/{name}` (web and git URL, access
  level, banned), `peers`, `peer-repos`, `credential/{peer}`, `POST fork`,
  `POST tokens/resolve`, `POST tokens/revoke-owner`.

### Remote browse (`/_remote/<peer>/<repo>`)

- Resolves the peer through federation. A banned or unknown peer is a 404, at
  any access level.
- Only repos the peer itself lists as public can be browsed, mirrored and
  forked. Any other name is a 404, except its merge requests (`?view=merges`,
  `?view=merge`, `?view=new_merge`) for a logged-in user with a credential for the peer (section
  10) that the peer accepts for that repo, whatever its visibility there. The
  peer decides, its answer is reused for as long as any other (below), and no
  mirror of the repo is made. Without a credential the peer is not asked. When
  it refuses, fails or has no such merge request, the answer is the same 404 as
  for a repo that doesn't exist.
- An **anonymous** visitor never makes the server fetch: they see what is already
  mirrored, otherwise they are sent to the login page. A logged-in user triggers
  the fetch.
- Limits (core): a mirror is re-fetched at most once a minute; at most 4 peer
  fetches run at once, one per peer plus a single second one shared by all
  peers (a request waits up to 30 s for a slot, then 503); each git
  run is killed after 10 minutes or once the pack it writes passes 1 GiB, and
  earlier if the peer stalls: no pack within 3 minutes, or one that grows by
  less than 600 KiB in a minute (10 KiB/s); a fetch that fails after 30 s or
  more keeps the peer from being fetched for as long as it ran (503); each git
  process gets 1 GiB of memory (over two million refs) and indexes a pack with
  4 threads whatever the machine has, and a run that needs
  more, lists over 64 MiB of refs before a first fetch or prints over 256 MiB
  of messages is killed and keeps the peer waiting 30 s; so does a repo with
  more than 100,000 refs (one for every four parts of a name), counted before a
  first fetch and before any fetch writes its refs, and any of these removes the
  repo's mirror; packing the mirror to fork it gets the same 1 GiB, and the fork
  fails if it needs more; refs are packed into one file after each fetch; a peer
  gets at most 256 mirrors; a failed first fetch leaves no mirror behind. The
  mirror lives under the mirrors dir at `_remote/<peer>/<repo>` and ages out
  through the normal mirror sweep.
- Error pages of a peer's repo do not show the git command line or the peer's
  address; the detail goes to the log.
- The merge-requests tab (`?view=merges`, `?view=merge`, and `?view=new_merge`,
  the form to open one) of a listed repo sends
  an anonymous visitor to the login page. A logged-in view reuses the peer's
  answer for 15 s (3 s for a single merge request), failures included. One
  account gets 120 visits to these views, comments (`/_remote_pulls/comment`) and
  new merge requests (`/_remote_pulls/create`) a minute, counted together over all peers and repos; past that it gets the same
  429 for any peer, repo or number, existing or not, and neither federation nor
  the peer is asked. The list links to its next page (`&before=`) when the peer
  sends `X-Gitquarry-Next-Before`; an earlier version doesn't and ignores
  `before=`, so its list has one page and a notice with how many are missing.

## 6. Peers, access levels, bans, sisters

### Peer record

`.conf/peers/<name>.json`: `name`, `web_base_url`, `git_base_url`, `linked_at`,
`access_level`, `banned` (+ `ban_reason`, `banned_at`, `banned_by`),
`rate_limit_override`, `auto_linked`, `sister_requested`, `sister_confirmed`,
`synced_from_sister`, `sister_ban_overridden`, `banned_web_url` (only in the stub
of a sister's ban), and `link_id` (random, minted per
link; see section 10, "Peer credential").

A new peer name is made of ASCII letters, digits, spaces and `.`, `_`, `-`, `:`,
starts with a letter or a digit and has at most 128 bytes. A peer stored before
that rule under another name keeps working and can be managed and unlinked.
The peer name is also the key under which bans, credentials and gossip refer to
it. Linking validates the name and both URLs and does a live
`GET <web>/_api/instance` round trip; a dead or non-gitquarry URL is refused, as
is re-adding a name that is currently banned (unban first), or linking an
address (host and port of the web URL) that is banned or already linked under
another name: an instance that changed its name is deleted, then linked anew.

### URL rules (link time, gossip, core's fetch)

- Web URL: `https://`; git URL: `https://` or `ssh://`. `http://` only with
  `allow_insecure_peers`. `git://` is refused.
- At most 512 bytes, no whitespace or control characters, no credentials in the
  URL, host and ssh user plain names (letters, digits, `.`, `-`, `_`; not
  starting with `-`), IPv6 literals only if they parse.
- Under the secure transport a peer's git URL must resolve to public addresses
  when linked. Outbound peer calls (federation and core) dial only public
  addresses, are pinned to the addresses checked, never follow redirects, time
  out at 10 s and read at most 8 MiB of response (federation). A stored peer
  whose web or git URL is `http://` or has credentials in it gets no request or
  credential at that URL, is named in the log at startup and is marked on
  `/_peers`: delete it and link it again.
- Core fetches from an `ssh://` peer at the checked address with
  `HostKeyAlias`, batch mode, and its own `core.sshCommand` (see below).
- Every git run against a peer ignores the server account's own git setup:
  system and user git config, credential helpers and `~/.netrc`. ssh keys and
  `~/.ssh/config` still apply.
- A peer linked by gossip must have its git URL on the host of its web URL; an
  admin may link a peer whose git service is elsewhere.

### ssh configuration for `ssh://` peers

ssh would resolve the peer's name again, so under the secure transport core
puts the first checked address in the URL and runs git with
`core.sshCommand=ssh -o BatchMode=yes -o 'HostKeyAlias=<name>'`
(`[<name>]:<port>` off port 22). For a peer whose URL names a host:

- `Host` and `Match host` blocks in the server user's `~/.ssh/config` or in
  `/etc/ssh/ssh_config` that match the name no longer apply, because ssh is
  given the address. A `User`, `Port`, `IdentityFile`, `ProxyJump` or
  `ProxyCommand` set there is lost. `Host *` blocks still apply. Put the user
  and port in the peer's git URL, and keep the key in a default identity file
  or under `Host *`.
- `core.sshCommand` from git's own configuration is overridden.
- The host key is looked up and recorded under the name, so `known_hosts`
  needs an entry for `<name>` (or `[<name>]:<port>`), not for the address.
  Batch mode cannot prompt: an unknown key or an encrypted identity file fails
  the fetch.

A URL that already names an IP address, and any peer under
`allow_insecure_peers`, is not pinned: core sets no `core.sshCommand`, so the
one in git's configuration and the matching `~/.ssh/config` blocks apply.

Pinned or not, git runs against a peer with a cleared environment:
`GIT_SSH_COMMAND`, `GIT_SSH` and `SSH_AUTH_SOCK` of the server process are not
passed on, so a key held only by an ssh agent is not offered unless the ssh
configuration names the agent's socket (`IdentityAgent`).

### Access levels

| Level | Allows |
|---|---|
| `browse_only` | Browse `/_remote/<peer>/*` and list/search its public repos. |
| `browse_and_fork` | Adds forking from it into a local namespace. |
| `full` | Adds sending a user's peer credential: the live merge-request tab on the peer, also of repos it doesn't list, and posting comments to it. |

A manual link starts at `full`; a gossip auto-link starts at `browse_only`. A
moderator changes it on `/_peers`. **Ban is checked before the level** at every
enforcement site (browse, fork, credential lookup, comment, search, listings), so
a banned peer is cut off whatever its level.

### Bans

- Reason is mandatory, at most 500 characters, one line, no control characters.
  Ban sets `banned`, `ban_reason`, `banned_at`, `banned_by` (the acting username).
- **Public by design**: `GET /_api/banned-peers` (no auth) lists every banned peer
  with `peer_name`, `git_base_url`, `ban_reason`, `banned_at`, `banned_by`.
  `GET /_api/instance` returns `{name, version, total_bans_issued}`;
  `total_bans_issued` counts only bans this instance issued itself, never ones
  inherited from a sister, and is recomputed live. `name` is this instance's own
  public host (from `own_web_base_url`) or the fixed label `gitquarry`, never
  derived from storage config. Nothing acts on another instance's
  `total_bans_issued`; it is exposure only.
- A ban is of the instance, told by the host and port of its web URL. In a bucket
  where one instance is linked under two names (versions up to 0.7 allowed it) the
  ban is stored on the link it was put on and cuts every other one off too:
  browsing, forks, merge requests, credentials, rate limit override, sister sync.
  The exception is a sister's ban of one link, which doesn't reach another that
  is a sister here, is being made one, or had its sister ban lifted.
- Whether a ban covers an instance is noted in `.conf/index/instance-bans/`, one
  object per instance, so that a request doesn't read every peer. The peers'
  records decide: the entry is unsettled before a ban is stored, worked out again
  from them at least ten minutes later, and checked against them at startup and
  at each sister reconciliation. Without an entry, or with an unsettled one, the
  records are read; one that can't be read refuses the peer. Backups leave them out.
- Unban clears the ban and resets the level to `browse_only` (never restores the
  old level). From any of the links it lifts every ban of the instance and resets
  every link. Links are reset before a ban is lifted, so one that changed at the
  same time leaves the instance banned; if only some bans could be lifted, the
  error says which, the instance stays banned, and unbanning again lifts the rest.
  One that fails after changing anything, links that were only reset included, is in
  the audit trail as `peer.unban` with `incomplete: ...`.
- A banned peer cannot be deleted (the ban would be lost); unban first. A banned
  peer is never auto-linked and is not asked for gossip.
- Unlinking a sister ends the relationship, deletes the credentials held for it and
  lifts the bans it brought before its record goes. If a step fails, the ones before
  it stay done and are in the audit trail as `peer.remove` with `incomplete: ...`;
  unlinking again does the rest.
- Ending a sister relationship that fails partway is likewise in the audit trail, as
  `peer.end_sister` with `incomplete: ...`; ending it again does the rest.
- When it is the sister that ends it (`/_federation/sister/end`), federation reports
  the same `peer.end_sister`, complete or `incomplete: ...`, and core records it
  under the actor `sister:<name>`. No other public route writes to the trail.
- A ban also holds for whatever name comes with that host and port later: a manual
  link, an auto-link, an announce and a sister handshake are all refused until
  the unban. So does a sister's ban of a name not linked here,
  through the web URL it carries (`banned_web_url` in the stub), unless the
  instance there is a sister of this one, is being made one, or had its sister
  ban lifted here; from a sister on a version that sends no web URL it covers
  the name alone.
- Banned peers are left out of `/_internal-out/peers` and `peer-repos`, so they
  vanish from the index and search.

### Sister instances (shared ban lists)

Two instances can converge on one ban list:

1. Only a **manually linked** peer (not auto-linked) can be a sister.
2. Both admins independently press "request sister" on their side. The first side
   stores a handshake secret and calls the peer's
   `POST /_federation/sister/handshake {instance_name, secret}`; the peer
   re-checks the secret by calling back `POST /_federation/sister/verify` and
   answers `{ok}` only if it already requested too. Until both sides did,
   `sister_requested` waits; the second request confirms both sides. The
   `instance_name` sent is this instance's own, from its config (section 3), which
   the other side must have linked it under.
3. Once confirmed: every local ban or unban is pushed to every sister at once
   (`POST /_federation/sister/ban-event`, `Authorization: Bearer <secret>`), and
   every `sister_reconcile_interval_secs` the full list of each sister
   (`GET /_federation/sister/bans`, the bans that sister issued itself, never
   ones it learned from another) is merged in both directions, so a lost push
   is repaired. Banning a sister suspends all of it, both ways, until it is
   unbanned. Both carry `peer_name`, `git_base_url`, the reason, who banned and
   when, and an optional `web_base_url`, which older versions neither send nor
   mind.
4. A ban learned from a sister is stored with `synced_from_sister` and keeps the
   original `banned_by` and reason. A sister's ban of an unknown name creates a
   ban-only stub peer, removed when the ban is lifted.
5. Bounds on what a sister can do: at most 500 of its bans stand at once; a
   reconciliation takes at most 50 new ones (the rest wait for a later round); it
   cannot ban a peer that is, or is being made, a sister; its reason is clamped
   to 500 characters and `banned_by` to 64, control characters replaced, a
   `banned_at` that is not a timestamp replaced; a ban always lands by peer name
   even if its git URL fails today's rules (stored without the URL). A ban echoed
   back from the sister it came from is not re-attributed.
6. Unbanning a peer whose ban came from a sister sticks
   (`sister_ban_overridden`): that sister's list no longer re-bans it until it is
   unlinked and linked again. Banning it locally instead makes the ban this
   instance's own (the sister can't lift it), and lifting that one sticks too,
   also when the sister's ban came after the local one. For a name nobody linked, a
   record of that decision stays: `/_peers` shows it as "not linked", it is
   never called, and deleting it or linking the peer drops the decision (a
   gossip auto-link keeps it).

`end_sister` ends the relationship on this side (or withdraws a request) and
keeps the peer linked, and banned if it was: the secret is deleted and the bans
that sister brought are lifted. It is how to be rid of a banned sister without
the sync resuming between its unban and its deletion.

Ending it, or deleting the sister, also tells the other side
(`POST /_federation/sister/end`, `Authorization: Bearer <secret>`, no body), which
then ends it the same way: it keeps its peer, drops the secret and lifts the bans
this instance brought. The call is best-effort and made once, after the ending
here: a sister that is unreachable, or runs a version without the route, stays
one on its own side, with its calls answered 401, until its admin ends it too. A
banned sister is not told, and its own notice is refused with a 401.

Sister secrets are stored as an instance-level credential under the system uid
sentinel and compared in constant time. They never expire or rotate (section 11).

### Unlinking

Deleting a peer first purges every user's credential for it and its sister
secret, then lifts the bans it brought as a sister (nothing else ever would),
then removes the record; if a credential cannot be purged or a ban lifted the
peer stays linked so the unlink can be retried. Mirrors already on disk are left to the
mirror sweep.

## 7. Discovery: gossip

- Unauthenticated peer-to-peer endpoints: `POST /_federation/gossip/announce
  {instance: {name, web_base_url, git_base_url}, known_peers: [...]}` and
  `GET /_federation/gossip/peers`. The first answers with up to 64 random table
  entries (discovery, vouching for none), the second with up to 64 of the peers
  this instance has linked and not banned, marked `vouched: true` and read from
  storage at most every 30 s, and at once after a change on `/_peers` or a
  sister's ban in this process.
- An inbound announce is cut to 64 candidates, the announcer included, and each
  has to **confirm its name** before it is stored: `GET
  /_federation/gossip/peers?confirm=<name>&at=<web_base_url>` at its own URL
  answers `confirmed: true` only when that is its `instance_name` and its
  `own_web_base_url` (host and port). The same check applies to
  every candidate learned any other way.
  All announces together hold at most 128 of those checks at once, and a caller
  (by the address the rate limit counts) takes one only while it holds fewer than
  are left free: 64 when it is alone, less as others take part. A candidate past
  that is skipped, not queued; the announcer comes before the peers it relays.
  Relayed entries carry no reporter, so an anonymous caller cannot forge
  corroboration.
- Outbound: at start (in the background) federation announces to each
  `seed_peers` entry (needs `own_*_base_url`), again to one that failed after 10 s and then
  twice as long each time (at most 1 h, 10 attempts, about 2.5 h in all), and every `gossip_interval_secs`
  to a random sample of up to 8 table entries (the bans are read first, and nothing is announced while they can't be; each announce takes at most 30 s;
  answers are verified 16 at a time and only the first 64 entries are considered).
- Table (in memory, lost on restart): at most 500 entries; names must be valid
  peer names (the rule for a new one, section 6), URLs at most
  512 bytes, git URL on the web URL's host. Eviction drops anonymous entries
  before ones a linked peer vouches for; one linked peer vouches for at most 64
  entries. An entry keeps the URLs first reported under its name: other URLs are
  ignored until nobody reported it for 24 h, except that an entry no linked peer
  vouches for gives way to one that a linked peer does. One instance (host and
  port of the web URL) has at most one entry nobody vouches for. A linked or banned name always
  gossips as that peer (or not at all).
- Expiry: an entry nobody reported and that answered no announce for 24 h is
  dropped, and so is a linked peer's vouch it hasn't repeated for 24 h. A URL
  that fails is not dialed nor passed on for 5 min, doubling up to 1 h; after 5
  failures in a row its entry is dropped unless a linked peer vouches for it.
  One list or announce causes at most one dial per instance.
- **Corroboration**: on each tick federation pulls every non-banned linked peer's
  own `GET /_federation/gossip/peers` and credits the verified entries to that
  peer. A list without `vouched: true` (an older version, which lists everything
  it heard of) credits nobody.
- **Auto-link**: a candidate not yet linked is promoted when at least
  `auto_link_min_sources` **manually** linked peers (an auto-linked one never
  counts, whatever its level; at least 1, told apart by the host and
  port of their web URL) vouch for it AND it has been in the table
  for at least `auto_link_min_age_secs`. Both conditions are required. Promotion
  uses the same path as a manual add (including the `/_api/instance` round trip)
  with `browse_only` and `auto_linked = true`, and is logged. A banned name, an
  instance stored under another name (banned included) and this instance itself
  are never promoted; without `own_*_base_url` nothing is, since it could not
  recognise itself.

Auto-link is a deliberate relaxation of "an admin always links explicitly": the
threshold is the compensating control, and an auto-linked peer gets the minimum
capability. To switch discovery off, leave `seed_peers` empty and
`own_*_base_url` unset (the instance still answers announces).

## 8. Rate limiting

Applies to the public group (`/_api/*` and `/_federation/*`) and to creating
tokens, as a sliding window kept in memory (it resets on restart):

- **Public bucket**: key is the client address in `X-Forwarded-For` as set by
  core; limit `rate_limit_public_max` per `rate_limit_public_window_secs`.
  Exceeding it gives 429 `rate limit exceeded`.
- **Token bucket**: a valid bearer token is limited per token owner
  (`rate_limit_token_max` per window).
- **Cost**: a merge request call (`/_api/pulls*`) makes core do several calls'
  work, so it counts as that many requests: with a token, 6 to open one, 4 to
  list or read, 3 to comment or merge; without one, 2 to read. With a token,
  `/_api/repos/{name}` counts 3. Everything else counts as 1, a token's
  `/_api/repos` included, however many repos it names. A call that
  costs more than the whole limit takes all of it.
- **Token form**: creating a token on `/_account/tokens` counts 1 plus 2 per repo
  named against a limit of its own per user, with the token bucket's numbers.
- An unknown bearer token falls into the public bucket. A client that sent as
  many unknown tokens as the public limit allows only has the tokens looked up
  that resolved within the last 10 minutes, from any address, until the window
  frees up, so token guessing cannot cost a bucket read each time:
  `/_api/repos*` and `/_api/pulls*` answer any other token from it with 429, since
  it may be a good one of somebody behind the same address. The last 1024 tokens
  are remembered, as hashes and in memory only, and a revoked one is refused at
  once. A sister's secret is not such a token.
- **Per-peer override**: `/_peers` can set a linked peer's own public limit
  (requests per window; empty returns it to the instance limit). It applies to
  callers whose address equals the host of that peer's web or git URL. That is a
  text match on the caller address, never an identity proof: anyone sharing the
  peer's egress address gets the same treatment and the peer can evade it by
  calling from elsewhere. Overrides are cached for 30 s (dropped at once by any
  `/_peers` change and by a sister's ban); `rate_limit_peer_override_by_ip = false` ignores them all.
- Core has its own separate limits (git, login, API); they are not federation's.

## 9. Transport policy

Peers are reached over `https://` only (`ssh://` also for a git URL) because peer
calls carry tokens, credentials and the sister secret. `allow_insecure_peers` in
`gitquarry-federation.toml` accepts `http://` and internal addresses for
federation's calls; the same key in core's `[federation]` does the same for
core's own fetch and merge-request tab. A lab on one host needs both set.
Federation logs a warning at startup when it is on, and names stored peers that
are now refused.

## 10. Content, tokens and credentials (layers 2 to 4)

### Fork

A user forks a peer's repo into a local namespace (the fork form takes the peer
and the source repo). Core re-checks the destination namespace and ownership,
before the copy and again once it is made, for the account that asked and never for
another one that has taken its username since;
federation re-checks the link (not banned, level at least `browse_and_fork`) and
that the peer lists the repo as public at that moment;
core then fetches the peer's git URL and seeds the new repo (`forked_from`
records the peer). A fork is a snapshot, not a live link. The page waits up to
15 minutes for it; core finishes it even if the browser leaves first. An empty
repo is refused, and a fork that fails removes what it wrote.

### Search

`/_search` includes peers' metadata (name, description, topics, from the 60 s
peer repo cache) and the **content** of a peer repo's mirror only while the peer
is linked, not banned, and still lists the repo as public. Mirrors of banned or
unlinked peers, or of repos made private or deleted, stay out (they age out of
disk). With federation down no peer mirror is searched. A search never triggers
a fetch: content is only searchable for repos someone already browsed or forked.

### Fine-grained access tokens (`/_account/tokens`)

A user creates a token on instance B so that another instance (or a git client)
can act as them on chosen repos:

- Scope: an explicit non-empty list of at most 256 repos (stored by core uid). Each repo must
  exist and be usable by the creator, otherwise the form says it does not exist
  (no existence oracle). `write` adds pushing, opening merge requests and
  commenting; `merge` adds merging and nothing else. Neither implies the other. Never "all repos".
- A token stored before `merge` existed has it off, whatever its `write`: it no
  longer merges. A token can't be changed, so create a new one where merging is
  wanted. Withholding `merge` doesn't stop a `write` token from pushing over git
  to a branch its owner may push to: protect the target branch for that.
- Creating one in the web asks to confirm who is there first (password, 2FA
  code, passkey or a new sign-in through OIDC). Core checks it, since
  federation has no session, and keeps what was typed to itself.
- Lifetime: blank means 90 days; otherwise a whole number of days from 1 to
  the operator's maximum, `[api] max_token_lifetime_days` in core's
  `gitquarry.toml` (365 when the key is left out, 3650 when it is `0`), which is
  also the default when lower. Anything else is refused. A token always expires.
- Secret: `token_<40 hex>` (160 random bits), shown once; only its SHA-256 is
  stored. Resolution re-checks the stored hash against the record, so a stale
  index entry fails closed. Revoking deletes the token first (it dies at once),
  then its index entries and the sealed archived copies. Deleting the owning
  account first revokes all its tokens (core calls `tokens/revoke-owner`; if
  federation is unreachable the account is not deleted). Its answer names the
  tokens it revoked, also when it fails, and core audits them if the account
  stays. A failed one also names, in `unconfirmed`, the token whose delete the
  bucket didn't confirm (`null` if there is none), which core audits as
  `federation_token.unconfirmed`; without that field, as from an older
  federation, the entry names the account. A sealed copy it can't purge or an index entry it can't release doesn't
  stop the deletion; the entry is released by a later purge, which finds it by
  the copy. Creating an
  account does the same first, for tokens an earlier account left under the
  name, and creates nothing if they can't be revoked. Federation also logs each
  token as it revokes it, and goes on when core stops waiting for the answer.
- A token stores the account that made it (`owner_uid`) next to its username, and
  core refuses it once the name is another account's, whatever became of its
  revocation. One without it, as 0.8.0 and earlier stored them, opens nothing and
  is listed as no longer working: create it again.
- Never an escalation: core decides on every use (`POST /_internal/authorize`)
  against the owner's current permission; the token only adds a ceiling (reads,
  plus `write` and `merge` if given) and a repo list.
- Also usable as a git credential over smart-HTTP (the token as the Basic-auth
  username, like `https://<token>@host/...`); not over ssh.

### What a caller can do on `/_api`

| Call | Without a token | With a token |
|---|---|---|
| `GET /_api/instance`, `/_api/banned-peers` | public | same |
| `GET /_api/repos[/name]` | public repos | plus private/limited repos the token lists and its owner can still read (Reporter) |
| `GET /_api/pulls?repo=[&before=]` (the newest 500, up to 2 MiB, of those numbered below `before` if given; when N are left out for that, `X-Gitquarry-Omitted: N` and, for the next page, `X-Gitquarry-Next-Before` with the `before` to ask for; `X-Gitquarry-Unreadable: N` when N damaged ones are missing), `/_api/pulls/detail?repo=&number=` (the newest 500 comments and 500 reviews, up to 1 MiB of each; `comments_omitted` and `reviews_omitted` count the rest) | public repos only | a token that lists the repo |
| `POST /_api/pulls` (JSON: repo, source_branch, target_branch, title, description, optional source_repo) | 401 | `write` token covering the repo, owner at least Reporter |
| `POST /_api/pulls/comment` (repo, number, body) | 401 | same |
| `POST /_api/pulls/merge` (repo, number, strategy) | 401 | `merge` token and owner at least Developer |

A `description` or comment `body` is at most 64 KiB with no NUL, as on
`/_api/v1`; past that the answer is 422.

Core records a merge request opened or merged, or a comment sent, this way in its audit
trail, as `merge_request.create`, `merge_request.merge` and `merge_request.comment` on
`<repo>#<number>`, under the token's owner and with `via=federation` as detail. What is
refused, a merge with conflicts included, leaves no entry.

Errors: 401 for a missing or invalid token; 403 naming `merge` when the token
lacks it for a merge, whatever the repo; otherwise 403 with one message for "token does
not cover it", "repo does not exist" and "owner lacks access" alike; core's error
text is never echoed (a generic 502). A bad token on `/_api/repos` is not an
error, it just adds no repos. If core is unreachable `/_api/repos` answers 502,
never an empty list.

### Peer credential and the remote merge-request tab

A user pastes, in `/_account/tokens`, a token minted on peer B for the peer's
name; it is stored sealed and **bound to the peer's `link_id`**: a peer deleted
and linked again under the same name, or whose address changed, needs the
credential pasted again, and unlinking deletes it. Core reads the credential and
the address federation bound it to in one call and sends the secret only to a
peer that is linked at `full`, not banned, and on a permitted transport. The tab
and its comment form (`POST /_remote_pulls/comment`, relayed through federation)
therefore work only on `full` peers. For a repo the peer lists as public the
tab opens without a credential too; for an unlisted, limited or private one the
credential is the only way in (section 5). The tab is a live proxy, never cached
across viewers (beyond the per-view 15 s / 3 s reuse above), because it depends on the
viewer's permission on B.

The tab also opens merge requests (`POST /_remote_pulls/create`, which federation
sends to the peer's `POST /_api/pulls` with the viewer's credential, under the same
conditions as a comment). The author is the owner of the token on B. It pushes
nothing: both branches must already be on B, in the repo or in a fork of it there
(`source_repo`), pushed over git with the same token or any other way. Core checks
the form as it does a local one (64 KiB for the description) and shows it again,
with what was typed, when it is refused. The peer's own words are not shown, and
its 401, 403 and 404 read the same: the credential can't open merge requests there,
or there is no such repo. One the peer never confirmed may still have been opened,
and the message says to look for it first. One that was is in core's audit trail as
`merge_request.create`, with `_remote/<peer>/<repo>#<number>`, and a comment as
`merge_request.comment`. Either that the peer (no answer, a 5xx or one that can't be
read) or federation didn't confirm is there as `merge_request.unconfirmed`; federation
says so with `"unconfirmed": true` next to `error`.

## 11. Known gaps and what is NOT implemented

Not implemented (do not assume them):

- No federation CLI subcommand. The operator surface is the config files, the
  `/_peers` and `/_account/tokens` pages, `gitquarry config check`,
  `gitquarry rotate internal-token`, `gitquarry fsck --archived-credentials`, and
  the two binaries' own flags. `gq` and `docs/api.md` do not cover federation.
- No JSON management API for peers or tokens: management is the HTML pages.
- No editing of an existing peer's URLs (unlink and link again, which also drops
  its credentials).
- No mutual-approval handshake for ordinary links (only sisters have one).
- No token scope finer than read, write and merge.
- No `git://` transport and no ssh token auth.
- No automatic trust scoring or auto-unlink from another instance's
  `total_bans_issued`.
- No signing, nonce or per-peer cryptographic identity: rate-limit override
  attribution is by address text, and peer-to-peer calls use bearer secrets over
  TLS with no version negotiation.
- Sister secrets never expire or rotate.
- The gossip table and the peer repo cache are in memory only.
- A fork does not stay in sync with its source.
- Browsing a peer's repo does not expose its releases, issues, settings or stats
  (summary, tree, blob, log, blame, commit and the merge-request tab only).

Weaknesses seen while verifying this document against the code (not fixed here):

- With `allow_non_loopback` the whole federation router is guarded only by the
  shared token over plain HTTP.
- A sister handshake finds the requester by its `instance_name` among the
  receiver's linked peers, and gossip only takes a candidate under the
  `instance_name` it confirms, so for corroboration and sisterhood to work
  instances must link each other under the name the other announces. Two
  instances may still go by the same name; the one a linked peer vouches for
  wins, else the first.
- `docs/federation-test-catalog.md` section 8 is the original list of suspected
  weaknesses; several (credential binding, URL rules, gossip and sister bounds,
  token lifetimes, error hiding, anonymous `/_remote`, rate-limit attribution)
  have been fixed since it was written.

## 12. Verification

The executable catalogue is `docs/federation-test-catalog.md`. Tests live in each
crate's `tests/` and use the public surface with real sockets. Minimal manual
check: two instances with separate buckets, each with its federation process;
link A to B on `/_peers` (`https://`, or `allow_insecure_peers` on both of each
instance's configs for a lab); confirm B's public repo appears in A's index and
`/_remote/<B>/<repo>` browses after a login; fork it; create a token on B for a
private repo, call B's `/_api/repos` with it as `Authorization: Bearer`, then
revoke it and confirm the next call no longer lists the repo.
