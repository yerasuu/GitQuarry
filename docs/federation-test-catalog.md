# GitQuarry federation: test and verification catalogue

Board task #629. Audience: the project owner and anyone who must verify federation end to end, by hand and in CI.
The goal is adversarial: find problems and harden one of the most sensitive features, not to show that the happy path works.
The catalogue is written to be executed. Every case has an ID, steps, an expected result and the hardening expectation (what the code must refuse or bound).

Read this first:

- Everything here was derived by reading the code at `develop` (first at `7cc7535b`, then brought up to `c07c2b96`), not by running it. Where behaviour could not be confirmed from the code the case says `UNVERIFIED`.
- `RISK` marks a case whose current behaviour looks weak from the code. Each RISK is explained in the case and ranked in section 8.
- `docs/federation-concept.md` describes the code on `develop`; `docs/federation-binary-split-concept.md` is partly historic. Where they disagree with the code, the code wins.
- There is no `gq`/`gitquarry` CLI subcommand for federation (grep of `crates/gitquarry-cli/src` finds none; `docs/cli.md` and `docs/api.md` do not mention it). The only operator CLI surface is `gitquarry config check`, `gitquarry rotate internal-token`, `gitquarry fsck --archived-credentials`, and the two binaries' own flags. CLI cases are limited to those.

## Contents

1. Scope, topology and prerequisites
2. Catalogue (groups A to U)
3. Security section (authz matrix, SSRF, leakage, injection, DoS, downgrade)
4. Resilience and failure-injection cases
5. Browser checklist (Brave extension)
6. Coverage table and the top 15 missing automated tests
7. Runbook: bring up and tear down the lab
8. Ranked list of suspected weaknesses

---

## 1. Scope, topology and prerequisites

### 1.1 What federation is in this codebase

Two processes per instance, talking only over loopback HTTP, authenticated by a shared `internal_token` (header `x-internal-token`, plus the wire version header, `WIRE_PROTOCOL_VERSION = 3`):

| Process | Binary | Listens on | Config |
|---|---|---|---|
| Core | `gitquarry` | public web port (also the only public door for federation), ssh port, `[federation].internal_bind` (loopback, serves `/_internal/*`) | `gitquarry.toml` with optional `[federation]` |
| Federation | `gitquarry-federation` | `listen` (loopback only in practice, serves everything federation) | `gitquarry-federation.toml` |

Other instances reach federation through core's public router, which proxies `/_api/*` and `/_federation/*` byte for byte (`webui::federation_proxy::proxy_public`, 2 MiB body cap) to federation's `listen`. Session pages (`/_peers`, `/_account/tokens`, `/_remote_pulls/comment`) are gated in core (session, CSRF, admin or `is_federation_moderator`) and forwarded with `X-Gitquarry-User`, `-Uid`, `-Csrf`. `/_remote/{peer}/{*repo}` is served by core itself (peer lookup via `GET /_internal-out/peer/{name}`, then a real `git fetch` into `mirrors_root/_remote/<peer>/<repo>`).

Federation owns `.conf/peers`, `.conf/tokens`, `.conf/peer-tokens/<uid>` in the same bucket as core (same passphrase).

### 1.2 Function inventory (what the catalogue covers)

| # | Function | Where |
|---|---|---|
| 1 | Config validation and startup refusals | `gitquarry-federation/src/config.rs`, `main.rs`; core `config/mod.rs` (`FederationSection`) |
| 2 | Loopback IPC auth and wire version | `gitquarry-wire/src/ipc.rs`, `web/mod.rs`, core `internal_api.rs` |
| 3 | Peer transport policy, SSRF guard, redirects, pinning | `validate.rs`, `instance_client.rs::peer_request`, core `peer_guard.rs` |
| 4 | Peer link: add, delete, list, verify | `domain/peer.rs`, `web/peers.rs`, `access/peers.rs` |
| 5 | Moderation: access level, ban, unban, public ban list, `total_bans_issued` | `domain/peer.rs`, `web/api.rs` |
| 6 | Gossip (beacon announce/join), seeds, tick | `gossip.rs`, `web/gossip.rs`, `main.rs` |
| 7 | Auto-link by corroboration | `gossip.rs::run_auto_link_tick` |
| 8 | Sister instances: handshake, verify, ban events, reconcile | `sister.rs`, `web/sister.rs` |
| 9 | Public API: `/_api/instance`, `/_api/repos[/name]`, `/_api/banned-peers` | `web/api.rs` |
| 10 | Fine-grained tokens: issue, list, revoke, expiry, resolve | `domain/token.rs`, `access/tokens.rs`, `web/tokens.rs` |
| 11 | Peer credentials (user to peer secrets) | `access/peer_tokens.rs`, `domain/peer_credential.rs` |
| 12 | PR proxy: `/_api/pulls*` (inbound), `/_remote_pulls/comment`, `/_remote_pulls/create` (outbound), remote PR tab | `web/api_pulls.rs`, `web/remote_pulls.rs`, core `remote_pulls` |
| 13 | Token as git credential (git smart HTTP) and token cleanup on user delete | `web/internal_out.rs` (`tokens/resolve`, `tokens/revoke-owner`), core `git/http/`, `auth/federation_token.rs` |
| 14 | Remote browse (tree, blob, log, blame, commit, refs, summary) | core `webui/remote_repo.rs`, `git::fetch_remote_url` |
| 15 | Cross-instance fork | `domain/fork.rs`, `web/internal_out.rs::handler_fork_post`, core `domain/remote_fork.rs` |
| 16 | Federated index, search by peer metadata, search of synced mirrors, peer repo cache | `web/internal_out.rs::handler_peer_repos`, `state.rs::PeerReposCache`, webui `search/web` |
| 17 | Rate limiting, body limits, response caps | `rate_limit.rs`, `web/rate_limit_middleware.rs`, `instance_client::MAX_PEER_RESPONSE_BYTES` |
| 18 | Shutdown drain, readiness | `wire/shutdown.rs`, `main.rs`, core `readiness.rs` |
| 19 | Secrets in config, logs, argv, bucket | `gitquarry-config`, `rotate.rs`, `fsck --archived-credentials` |
| 20 | Web UI pages and user flags | `/_peers`, `/_account/tokens`, `/_remote/*`, `/` federated section, `/_search`, `is_federation_moderator` toggle |

### 1.3 Safe-data rule (mandatory)

- Never use a real bucket, never real credentials, never the repo-root `gitquarry*.toml`, never a user-global `~/.config/gitquarry*`. Do not read or copy them.
- The lab lives under one scratch directory `$LAB` inside the worktree (`<worktree>/target/lab/fed`, ignored by git), with `driver = "local"` buckets inside it, test passphrases and ports in the 18000 to 38999 range on `127.0.0.1` only (the 38000 block is inside Linux's default ephemeral range, so check it is free).
- Nothing the lab writes leaves the worktree: pass `--mirrors-dir` to every core (the default is `~/.cache/gitquarry/mirrors/`), and set `XDG_CACHE_HOME`, `XDG_DATA_HOME` (s3db's default spool lives there) and `TMPDIR` under the worktree.
- Set `GITQUARRY_CONFIG` and `GITQUARRY_FEDERATION_CONFIG` explicitly for every process so the cwd and git-root fallbacks (which would find the repo-root files) are never used. Run the processes from `$LAB`, not from the repo.
- Never delete bucket data outside `$LAB`. Teardown prints `$LAB` and leaves it for the owner.
- Build from the worktree root into its own `target/` (no `CARGO_TARGET_DIR` elsewhere): `CARGO_BUILD_JOBS=3 CARGO_INCREMENTAL=0 nice -n 10 cargo build -p gitquarry -p gitquarry-federation`. The core package is `gitquarry` (directory `crates/gitquarry-server`).

### 1.4 Topology

Three instances, each = core + federation + its own local bucket:

| | A | B | C |
|---|---|---|---|
| core web (`--web-bind`) | 127.0.0.1:18081 | 127.0.0.1:28081 | 127.0.0.1:38081 |
| core ssh (`--ssh-bind`) | 127.0.0.1:18022 | 127.0.0.1:28022 | 127.0.0.1:38022 |
| core `[federation].internal_bind` | 127.0.0.1:18091 | 127.0.0.1:28091 | 127.0.0.1:38091 |
| federation `listen` | 127.0.0.1:18181 | 127.0.0.1:28181 | 127.0.0.1:38181 |
| `internal_token` | `toka-internal-test` | `tokb-internal-test` | `tokc-internal-test` |
| bucket passphrase | `passa-test-only` | `passb-test-only` | `passc-test-only` |

Different passphrases and tokens per instance are deliberate: instances share nothing. Two-instance cases use A and B. Gossip, auto-link (needs 3 linked sources, so a fourth and fifth lab node or the scripted fake peers `FP`, see 1.6), and sister cases use all three.

Because the lab runs on loopback over `http://`, every federation and core config sets `allow_insecure_peers = true`. This switches OFF the SSRF guard and the https rule, so the SSRF and https cases in group C must be run in a second pass with the flag false (see 1.7, "strict pass").

### 1.5 Exact configs (template, per instance; substitute N)

In these templates `L` is the instance letter (`a`, `b`, `c`) and `P` its port digit (1, 2, 3).

`$LAB/L/gitquarry.toml`:

```toml
shutdown_grace_secs = 10

[buckets.fed-L]
driver = "local"
bucket = "<LAB>/L/bucket"                     # absolute path inside $LAB
passphrase = "passL-test-only"

[federation]
internal_bind = "127.0.0.1:P8091"
internal_token = "tokL-internal-test"
federation_url = "http://127.0.0.1:P8181"
allow_insecure_peers = true                   # lab only; false in the strict pass
```

`$LAB/L/gitquarry-federation.toml`:

```toml
driver = "local"
bucket = "<LAB>/L/bucket"                     # the SAME path core uses
passphrase = "passL-test-only"                # must equal core's
instance_name = "L"                           # mandatory; the other instances link this one under exactly this name
listen = "127.0.0.1:P8181"
core_internal_url = "http://127.0.0.1:P8091/_internal"   # the /_internal path is required
internal_token = "tokL-internal-test"
own_web_base_url = "http://127.0.0.1:P8081"
own_git_base_url = "http://127.0.0.1:P8081"   # git smart HTTP is served by core on the web port
seed_peers = []                               # b and c: ["http://127.0.0.1:18081"] for the gossip cases
gossip_interval_secs = 5
auto_link_min_sources = 3
auto_link_min_age_secs = 10                   # short in the lab; 86400 is the default
rate_limit_public_max = 60
rate_limit_public_window_secs = 60
rate_limit_token_max = 120
sister_reconcile_interval_secs = 5
shutdown_grace_secs = 10
allow_insecure_peers = true
```

Start order for a normal run: `gitquarry config check`, then core, then federation (readiness `module:federation` is 503 until federation answers). Commands:

```
GITQUARRY_CONFIG=$LAB/a/gitquarry.toml gitquarry --web-bind 127.0.0.1:18081 --ssh-bind 127.0.0.1:18022 --mirrors-dir $LAB/a/mirrors
GITQUARRY_FEDERATION_CONFIG=$LAB/a/gitquarry-federation.toml gitquarry-federation
```

First run of core starts the setup wizard (`setup.rs`, logs the path of a file with its one-time link). Create an admin user per instance there. UNVERIFIED: the exact non-interactive way to seed users; use the wizard, then create ordinary users `alice`, `bob`, `mod` from the admin UI.

### 1.6 Fixtures

Users per instance (created in the UI): `admin` (is_admin), `mod` (`is_federation_moderator` only, toggled by admin on the user page), `alice` (owns repos), `bob` (plain user), anonymous (no session).

Repos on B (the "remote" for A): `alice/pub` public with 3 commits, a tag and branches `main`, `dev`; `alice/priv` private; `alice/lim` limited; `alice/unl` unlisted; `team/sub/deep` public nested. One repo has a hostile description (`<script>alert(1)</script>`, `"><img src=x onerror=alert(1)>`, 10 KiB of text, RTL override U+202E, NUL-free control characters) and one has hostile file names and a README with script markup and `javascript:` links.

`FP` (fake peer): a small scripted HTTP server (python3, run with `python3 -I`) that you write under `$LAB/bin/fakepeer.py` (not part of the repo). It answers `/_api/instance`, `/_api/repos`, `/_federation/gossip/*`, `/_federation/sister/*` and git smart HTTP according to a mode flag so one process plays every hostile peer in the catalogue: `ok`, `slow-headers`, `slow-body`, `huge-body`, `endless-body`, `bad-json`, `wrong-type`, `redirect-307:<url>`, `redirect-302:<url>`, `close-mid-body`, `status:<n>`, `dup-names`, `many-candidates:<n>`, `evil-names`, `rebind` (answers a public name that you flip between a public and a loopback address through `/etc/hosts` style resolver override, see C-12), `lie-name` (answers `/_api/instance` with another instance's name), `private-flip` (serves a repo then 404s it). Each case that says "FP mode X" means this.

### 1.7 Passes

1. Lab pass: `allow_insecure_peers = true` everywhere, loopback ports above. Covers functional behaviour.
2. Strict pass: flag false on federation and core. Only reachable with real `https://` peers on public addresses; since the lab has none, the strict pass runs the refusal cases only (everything must be refused before any dial) and is mostly automated by the existing `peer_outbound.rs`, `peer_transport.rs` and core `peer_guard.rs` tests.

### 1.8 Conventions

- ID `FED-<group>-NNN`. Type column: `AE` automated-existing (test cited), `AM` automated-missing (should be an automated test; crate/file suggested in section 6), `MB` manual-browser, `MC` manual-cli, `SEC` security, `RES` resilience. A case may be executed by hand even when it is `AE`; the type says where the durable check lives.
- "Result" is what must happen. "Hardening" is what the code must refuse or bound; a case passes only if both hold.
- Status codes quoted are what the code returns today; a different safe refusal is acceptable only where the case says so.
- Negative variants named in the brief appear as dedicated cases and are tagged `[bad token]`, `[revoked]`, `[peer down]`, `[slow]`, `[tampered]`, `[replay]`, `[version]`, `[skew]`, `[huge]`, `[ssrf]`, `[redirect]`.

---

## 2. Catalogue

### A. Config validation and startup refusals

| ID | Type | Case | Steps | Expected / hardening | Existing |
|---|---|---|---|---|---|
| FED-A-001 | AE | Federation refuses config without passphrase | Remove `passphrase` from `gitquarry-federation.toml`, start | Exit non-zero, message names the file and the missing key; process never binds | `gitquarry-federation/tests/service/config.rs::rejects_a_config_missing_the_passphrase` |
| FED-A-002 | AM | Blank or whitespace `passphrase` refused | `passphrase = "   "` | Same refusal as A-001 (code trims) | none |
| FED-A-003 | AE | Blank `internal_token` refused | `internal_token = " "` | Refused at load (empty token would equal an empty header) | none (core side: A-010) |
| FED-A-004 | AM | Blank `internal_token_previous` refused | `internal_token_previous = ""` | Refused with the "remove the key" message | none |
| FED-A-005 | AE | `allow_insecure_peers` defaults to false | Load minimal config | `peer_transport()` is `SecureOnly` | `config.rs::insecure_peers_are_off_unless_opted_in` |
| FED-A-006 | AE | http seed refused without the opt-in | `seed_peers=["http://x"]` | Load fails naming `seed_peers` | `config.rs::an_http_seed_peer_fails_the_load_without_the_opt_in` |
| FED-A-007 | AM | Seed with whitespace, control chars, 513+ chars, empty host, `file://`, `git://`, `ssh://` | One bad entry at a time | Each load fails (web URLs accept only `http(s)`) | partly `validate.rs::rejects_empty_bad_scheme_and_whitespace` (function level only) |
| FED-A-008 | AE | `shutdown_grace_secs` default and range | 0, 3601, 120, absent | 0 and 3601 refused, absent is 120 | `config.rs::shutdown_grace_secs_defaults_to_120_and_must_be_in_range` |
| FED-A-009 | AM | `gitquarry-federation --config` / `--set KEY=VALUE` flags and `GITQUARRY_FEDERATION_CONFIG` precedence | Env var vs cwd file vs flag | env > cwd > git root > user global; `--set` overrides; bad usage exits 2 and prints usage to stderr | none |
| FED-A-010 | AE | Core refuses `[federation]` with blank token | blank `internal_token` or `_previous` | Core exits at load | `gitquarry-core/tests/service/config.rs::rejects_a_federation_section_with_a_blank_internal_token` |
| FED-A-011 | AE | Core refuses non-loopback `internal_bind` | `internal_bind = "0.0.0.0:8091"` and a LAN address | Refused with no opt-in (core's `[federation]` has no `allow_non_loopback`) | `config.rs::rejects_a_module_internal_bind_that_is_not_loopback` |
| FED-A-012 | AE | Federation `listen` or `core_internal_url` off loopback | `listen = "0.0.0.0:8181"`, `core_internal_url` on a LAN address | Refused at load unless `allow_non_loopback = true`, which logs a warning | `config.rs::a_listen_address_off_loopback_needs_the_opt_in`, `core_is_reached_over_loopback_unless_opted_in` |
| FED-A-013 | AM | Passphrase mismatch with core | Federation passphrase differs from the bucket's | Fails once at startup (cipher bootstrap), not later per request; no partial serving | none (core analogue: `config_check.rs::a_wrong_passphrase_fails_once_without_naming_either`) |
| FED-A-014 | AM | Federation and core pointed at different buckets | Different `bucket` | Federation starts (separate storage) but `/_internal/authorize` data mismatch; document. UNVERIFIED whether anything detects it | none |
| FED-A-015 | AM | `own_web_base_url` set, `own_git_base_url` missing and vice versa | One missing, `seed_peers` set | Warning "answers gossip but never initiates"; `/_federation/sister/handshake` answers 503 | none |
| FED-A-016 | AE | `own_*_base_url` invalid or private under SecureOnly | `own_web_base_url="http://127.0.0.1"` with flag false | Refused at load, naming the key | `config.rs::own_urls_other_instances_would_refuse_stop_the_load` |
| FED-A-017 | MC | `gitquarry config check` covers the pair | Run with and without the module toml reachable, with equal and unequal tokens, with `_previous` equal to current | One `ok/warn/fail` line per check; unrotated `_previous` warns; a module config its binary would refuse fails while the module is enabled; secret sources by kind only, never values | `gitquarry-server/tests/serve/config_check.rs::a_good_config_reports_every_check_ok`, `a_previous_token_is_reported_and_one_equal_to_the_current_warns` |
| FED-A-018 | AE | A TOML syntax error never echoes the secret line | Put a literal secret on a broken line | Reported by line only | `config_check.rs::a_toml_error_does_not_echo_the_line` |
| FED-A-019 | AM | Config file mode | `chmod 664` the federation toml holding literal secrets | `config check` fails (group-writable) for core; UNVERIFIED that `gitquarry-federation` itself checks modes | `config_check.rs::a_group_writable_secret_file_fails` (core side) |
| FED-A-020 | AM | `env:` and `file:` secret sources | `internal_token = "env:X"` unset, empty, and `file:` missing | Startup stops (missing or empty source) | none for federation |
| FED-A-021 | AM | Insecure opt-in logs a warning once | Start with `allow_insecure_peers=true` | One `warn` naming the risk; none when false | none |
| FED-A-022 | AM | Stored insecure peers named at startup | Store a peer with `http://`, restart with flag false | One warn per refused stored peer; never fatal; banned peers skipped | none (page marker: `peer_transport.rs::the_peers_page_marks_a_stored_http_peer_as_refused`) |
| FED-A-023 | AM | Bucket unreachable at startup | Make the bucket dir unreadable | Exit 1 with `fatal` log; no listener | none |
| FED-A-024 | AM | Federation bind already in use | Start twice | Second exits 1 with "binding ... listener" | none |
| FED-A-025 | AM | Core without `[federation]` | Remove the section, restart core | No crash; every federation route answers 503 "federation is not configured"; no federated index section; `/_remote/*` 404 | `webui_federation_proxy.rs::every_federation_route_is_unavailable_without_federation` |

### B. Loopback IPC between core and federation

| ID | Type | Case | Steps | Expected / hardening | Existing |
|---|---|---|---|---|---|
| FED-B-001 | AE | Token compare exact, constant time | Wrong, empty, prefix, longer token | Only the exact token (or `_previous`) matches | `gitquarry-wire/tests/protocol/ipc.rs::token_matches_only_the_exact_secret`, `during_a_rotation_both_tokens_match_and_nothing_else` |
| FED-B-002 | AM | Federation router rejects missing token with 401 on EVERY route | `curl` each route of `public_routes` and `other_routes` without the header | 401 JSON `missing or invalid internal token` before any handler runs, including `/_internal/health` | none (`web.rs::internal_health_answers_a_plain_ok` is happy path only) |
| FED-B-003 | AM | Wire version mismatch gives 409 | Send the token with `x-gitquarry-wire-version: 1` and with it absent (see `WIRE_VERSION_HEADER`) | 409 with the redeploy message; after the token check, so a wrong token still gets 401 | `ipc.rs::wire_version_matches_requires_the_exact_current_version` (function only) |
| FED-B-004 | AE | Core readiness reflects federation | Stop federation, then give core a wrong token | `/_readyz` 503 `module:federation` in both cases | `gitquarry-core/tests/service/readiness.rs::a_configured_module_that_is_down_is_not_ready`, `a_module_at_another_wire_version_is_not_ready` |
| FED-B-005 | AE | Rotation of `internal_token` | Phases A, B, C of `docs/secret-rotation.md` | Processes restart one at a time without a 401 window | `gitquarry-core/tests/service/internal_token_rotation.rs` (tracker listener only) , federation pair AM |
| FED-B-006 | SEC | Spoofed `X-Gitquarry-User` without the token | `curl 127.0.0.1:18181/_peers -H 'x-gitquarry-user: admin'` | 401 (token missing) | covered by B-002 once written |
| FED-B-007 | SEC | Spoofed `X-Gitquarry-User` WITH the token | A process holding the token sends `x-gitquarry-user: x` to `/_peers` POST `ban_peer` | Accepted: federation trusts core entirely. This is the documented trust boundary. Hardening expectation: the token is the single point of failure, so it must be long and never logged or in argv (R group) | `web_peers.rs::is_refused_without_the_user_core_forwards` |
| FED-B-008 | SEC | `X-Forwarded-For` set by an external client | Via core: `curl -H 'x-forwarded-for: 1.2.3.4' http://A/_api/instance` 100 times | Core forwards only `authorization` and `content-type` and writes the client address itself (`api::limits::client`): the socket address, IPv6 cut to its /64, or, with `trust_forwarded_for = true` in `gitquarry.toml`, the last `X-Forwarded-For` entry, which is the one the trusted proxy appended. Without that option a spoofed header must never change the key | `webui_federation_proxy.rs::a_public_api_call_forwards_its_bearer_token_and_nothing_session_related`, `federation_is_told_the_client_core_s_own_limits_count` |
| FED-B-009 | SEC | Bypass core and hit federation directly with `X-Forwarded-For` | Holder of the token sends many requests with rotating `x-forwarded-for` | Not a boundary crossing (token holder is trusted) but proves the limiter is bypassable by whoever holds the token; note only | none |
| FED-B-010 | RES | Federation down while core serves | Kill federation | Core public pages keep working; `/_api/*` and `/_peers` answer 502 "couldn't reach federation"; index federated section empty; git clone with a federation token fails closed (503, not counted as a failed login) | `webui_federation_proxy.rs::an_unreachable_federation_is_a_bad_gateway`, `gitquarry-core/tests/git/git_http.rs::a_token_federation_cannot_check_is_not_called_a_wrong_one` |
| FED-B-011 | RES | Core down while federation serves | Kill core | `/_api/repos` answers 502 "repo listing unavailable"; PR and token routes return 502, never 401/403 | `web_api_pulls.rs::an_unreachable_core_is_a_bad_gateway_not_an_access_verdict`, `web_api.rs::the_repo_listing_says_so_when_core_is_down_instead_of_listing_nothing` |
| FED-B-012 | AE | Core client request timeout | Core accepts and never answers | Fails within `LOOPBACK_REQUEST_TIMEOUT` (15 s) | `core_client.rs::a_core_that_never_answers_fails_within_the_request_timeout` |
| FED-B-013 | AE | Core client encodes names | Repo name with `/`, `&`, `..`, `%` | Percent-encoded, dot segments refused, no second query parameter | `core_client.rs::query_values_cannot_add_a_second_parameter`, `repo_name_in_a_path_is_percent_encoded`, `repo_name_with_a_dot_segment_is_refused_before_any_request` |
| FED-B-014 | AE | Core proxy path-escape | `/_api/..%2f_peers`, backslash, `;` forms | Never reaches federation outside `_api`/`_federation` | `webui_federation_proxy.rs::a_path_that_climbs_out_of_the_api_surface_never_reaches_federation` and the two siblings |
| FED-B-015 | AM | Core response from federation is relayed with headers stripped | Federation sets `set-cookie`, `location`, `content-security-policy` | RISK: only hop-by-hop headers are stripped (`is_hop_by_hop`), so any header federation sets (including `Set-Cookie`) reaches the browser on the core origin. Expect: federation never sets any; assert that | `webui_federation_proxy.rs::federation_s_response_is_relayed_without_its_hop_by_hop_headers` |
| FED-B-016 | AE | Federation pages render inside core's page | `/_peers`, `/_account/tokens` | Federation answers a fragment and core wraps it in its own layout (stylesheet, menus, theme), keeping status and `Cache-Control`; the markup has no inline style or handler, which the CSP drops | `webui_federation_proxy.rs::federation_s_pages_are_shown_inside_this_site_s_own`; `web_peers.rs::the_page_needs_no_inline_style_or_handler` |
| FED-B-017 | AM | Concurrency: core proxy to a slow federation | 200 parallel `/_api/repos` while federation sleeps | Bounded by 15 s timeout per request; core stays responsive for non-federation routes (separate tasks) | none |

### C. Peer transport policy, SSRF, redirects, pinning

These must be run in the strict pass unless noted. In the lab pass the guard is off by design.

| ID | Type | Case | Steps | Expected / hardening | Existing |
|---|---|---|---|---|---|
| FED-C-001 | AE | http peer refused by default | Add peer `http://...` | Refused before any dial | `peer_transport.rs::adding_an_http_peer_is_refused_by_default_before_it_is_dialed` |
| FED-C-002 | AE | http peer accepted with opt-in | Flag on | Accepted | `peer_transport.rs::adding_an_http_peer_goes_ahead_with_the_opt_in` |
| FED-C-003 | AE | `https://` peer passes validation | n/a | Passes the scheme rule (dial then fails: no host) | `peer_transport.rs::adding_an_https_peer_passes_validation_by_default` |
| FED-C-004 | AE | Loopback is not exempt from the http rule | `http://127.0.0.1:...` | Refused | `validate.rs::rejects_http_by_default_even_on_loopback` |
| FED-C-005 | AE | Internal address never dialed | Add peers resolving to 127.0.0.1, 10.x, 172.16.x, 192.168.x, 169.254.169.254, 100.64.x, `[::1]`, `fc00::`, `fe80::` | Refused before connect; counting listener sees 0 hits | `peer_outbound.rs::an_internal_peer_address_is_never_dialed_by_default` (one address); full range list AM |
| FED-C-006 | AM | Every `AddressClass` is refused | Table-driven over `V4_RANGES`/`V6_RANGES` plus IPv4-mapped IPv6 (`::ffff:127.0.0.1`), IPv6 with zone, decimal/octal/hex IP forms (`http://2130706433`, `http://0177.0.0.1`, `http://0x7f.1`) | All refused; reqwest/`Url` normalises numeric hosts, assert after parsing | none (`gitquarry-wire` has `classify`; test file for the list is UNVERIFIED) |
| FED-C-007 | AE | Gossiped internal candidate is not probed | Announce a candidate pointing to loopback | Dropped silently, 0 dials | `peer_outbound.rs::a_gossiped_internal_candidate_is_not_probed` |
| FED-C-008 | AE | Redirect to http is not followed | Peer answers 301 to `http://...` with the opt-in on | Not followed, error | `peer_transport.rs::a_redirect_to_http_is_not_followed_even_with_the_opt_in` |
| FED-C-009 | AM | Redirect to internal address, every code | FP `redirect-301/302/303/307/308:http://127.0.0.1:PORT/` on `/_api/instance`, `/_api/repos`, gossip announce, sister handshake | Policy `custom -> error`, never followed; the internal listener sees 0 hits; the sister secret is never re-sent | partly (C-008); the 307/308 body-resend scenario has no test |
| FED-C-010 | AE | Core `git fetch` ignores redirects | Peer git URL redirects | `http.followRedirects=false` | `gitquarry-webui/tests/webui_remote_pulls.rs::the_pr_tab_does_not_follow_a_peer_redirect`; `gitquarry-core/tests/peer_guard.rs::a_remote_mirror_fetch_does_not_follow_a_peer_redirect` |
| FED-C-011 | AE | Core refuses internal peer for fetch | Peer git URL on loopback | Never fetched | `peer_guard.rs::a_remote_mirror_never_fetches_from_an_internal_peer_by_default`, `a_peer_on_an_internal_address_is_never_contacted_by_default` (webui) |
| FED-C-012 | SEC | DNS rebinding on the federation side | A hostname whose A record is public at check time and loopback at connect time (use a local resolver that alternates, TTL 0) | Federation resolves once and pins with `resolve_to_addrs`; the connect goes to the checked address; the internal listener sees 0 hits | none; AM with an injectable resolver is hard: manual with `dnsmasq`/`unbound` on 127.0.0.2 UNVERIFIED |
| FED-C-013 | SEC | DNS rebinding on core's `git fetch` over `https://` | Same | `http.curloptResolve` pins the checked IPs (git >= 2.37; older git ignores the key, record `git --version`) | none |
| FED-C-014 | SEC | `ssh://` peer rebinding | `ssh://rebind.example/repo` | Core resolves the name, refuses any internal address, rewrites the URL to the first checked address and runs ssh with `HostKeyAlias` and `BatchMode=yes`, so a changed DNS answer is never used. See `federation-concept.md` for what this stops inheriting from `~/.ssh/config`. Check that the fetch with an unknown host key fails instead of prompting | `peer_guard.rs::an_ssh_peer_is_pinned_to_the_checked_address` |
| FED-C-015 | SEC | `git_base_url` is not probed with `/_api/instance` | Add, then gossip, a candidate with a good web URL and `git_base_url` on an internal host, then on a different public host | Internal: refused at link time, before the peer is dialed, and again by core at fetch time. Different public host: a gossiped or auto-linked candidate is dropped (git URL must be on the web URL's host); a manual link accepts it (the admin's choice) | `peer_git_url.rs::an_internal_git_url_is_refused_before_the_peer_is_dialed`, `a_gossiped_peer_keeps_its_git_url_on_its_own_host` |
| FED-C-016 | AE | ssh option injection | `git_base_url = ssh://-oProxyCommand=touch$IFS/tmp/pwn/x` (no spaces so it passes `validate_url`), and user part `ssh://user@-oProxyCommand=...` | Refused by federation at link time and by core at fetch time, also with `allow_insecure_peers`: host and ssh user are letters, digits, `.`, `-`, `_` and never start with `-`. `/tmp/pwn/x` is not created | `validate.rs::rejects_an_ssh_host_or_user_that_reads_as_an_option`, `peer_git_url.rs::a_dash_leading_ssh_host_is_never_stored`, `peer_guard.rs::an_ssh_host_or_user_that_reads_as_an_option_is_refused_even_in_a_lab` |
| FED-C-017 | SEC | Other git transports | `git_base_url = ext::sh -c ...` , `file:///`, `fd::`, `git://` , `HTTP://` case variants, `ssh://` with `?`/`#` | Scheme allow-list: `https`, `ssh`, and `http` only with opt-in; `protocol.allow=never` plus the one scheme; `git://` refused | `validate.rs::rejects_the_dropped_git_daemon_scheme`; `peer_guard.rs::a_peer_url_with_another_git_transport_is_refused_even_in_a_lab` |
| FED-C-018 | SEC | URL userinfo and odd authority | `https://good.example@evil.example/`, `https://evil.example\@good.example`, `https://[::1]:80@x`, `https://host:99999`, `https://host:0`, trailing dots, uppercase scheme, percent-encoded host | A password, or a username on a non-ssh URL, is refused without echoing the URL; the host must be a plain name or an IPv6 literal. The rate limiter takes hosts from a real URL parser. Run the odd-authority list and confirm the dialed host is the checked one | `validate.rs::rejects_credentials_in_a_peer_url_without_echoing_them`, `peer_guard.rs::a_peer_url_with_credentials_is_refused` |
| FED-C-019 | SEC | Name resolves to a mix of public and internal addresses | FP with a name returning both | Refused if ANY resolved address is internal, in federation and in core | none for federation; core: UNVERIFIED |
| FED-C-020 | SEC | IPv6 literal and `url_host` | Peer `https://[2001:db8::1]:8443` | Dial uses brackets correctly; a per-peer rate limit set on an IPv6 peer applies to its whole /64 | `web_rate_limit_middleware.rs::an_ipv6_peer_gets_its_override_for_its_whole_64` |
| FED-C-021 | AM | 5xx, 4xx and non-JSON from a peer on verify | FP `status:500`, `status:404`, `bad-json`, `wrong-type` (`name` as number) | Add fails with a clear message and stores nothing | `domain_peer.rs::add_rejects_a_peer_thats_unreachable` (unreachable only) |
| FED-C-022 | AM | Peer that is not gitquarry (any server returning `{"name":"x","version":"y"}`) | FP answers valid JSON on `/_api/instance` | RISK: `verify_instance` checks only that the JSON parses as `InstanceInfo`; any server qualifies as a "real gitquarry". Hardening expectation: documented limit, no identity binding (see C-023) | none |
| FED-C-023 | SEC | Identity is not bound to the name | Link peer `partner` at URL U1; FP at U1 later answers `/_api/instance` with another name or version; or admin re-adds `partner` at U2 | The instance `name` and version are not compared on later calls, and no key identifies an instance, so a changed identity behind the same URL goes unnoticed. What is bound: a stored credential or sister secret belongs to one link (`link_id` and web URL), so re-adding the name elsewhere receives none (D-007) | none |

### D. Peer link management (`/_peers`, `domain::peer`)

| ID | Type | Case | Steps | Expected / hardening | Existing |
|---|---|---|---|---|---|
| FED-D-001 | MB | Add a peer end to end | A `/_peers` as admin: name `b`, web `http://127.0.0.1:28081`, git `http://127.0.0.1:28081` | Row appears with access level "full", linked time, no warning; `.conf/peers/b.json` exists in A's bucket (sealed) | `domain_peer.rs` (function level only) |
| FED-D-002 | AE | Add rejects unreachable, invalid name | Dead URL; empty, `/`, `\`, control chars, `.`, `..`, 129 chars | Refused, nothing stored | `domain_peer.rs::add_rejects_a_peer_thats_unreachable`, `add_rejects_an_invalid_name`; `access_peers.rs::validate_peer_name_rejects_*` |
| FED-D-003 | AE | Peer name abuse | `%2e%2e`, `a?b`, `a#b`, `a@b`, markup, RTL override U+202E, zero-width joiners, homoglyph of an existing peer (`bаd` with Cyrillic a), leading `-` or `.` | A new name (added by an admin, gossiped, or brought by a sister's ban) is ASCII letters, digits, spaces, `.`, `_`, `-`, `:`, starting with a letter or digit. A peer stored under an older name still loads, and can be managed and unlinked. | `access_peers.rs::a_new_peer_name_is_plain_ascii_and_safe_in_a_url`; `web_peers.rs::a_peer_is_not_linked_under_a_name_that_misleads`, `a_peer_stored_under_an_older_name_still_loads_and_is_unlinked`; `sister_bans.rs::a_sister_ban_makes_no_stub_under_a_misleading_name_but_still_reaches_a_linked_one` |
| FED-D-004 | AE | Duplicate add | Add the same name twice | Second says "already exists", first row untouched | `domain_peer.rs` covers `Cas::Conflict` indirectly; UI message AM |
| FED-D-005 | AM | Add race | Two admins add the same name concurrently with different URLs | Exactly one wins (create-only CAS), no overwritten record | none |
| FED-D-006 | AE | Delete peer | Click delete | Row gone; unknown name is a no-op. A banned peer is refused (D-010). Every user's credential for it, its sister secret and the bans it brought go with it | `domain_peer.rs` (indirect), `peer_identity.rs::deleting_a_peer_purges_every_users_credential_and_its_sister_secret` |
| FED-D-007 | AE | Delete purges credentials | Users hold credentials for peer `b`; admin deletes `b`; a different admin (or gossip auto-link) later adds `b` at another URL | Credentials and sister secret are deleted with the peer, and a credential is only sent to the link and address it was pasted for, so a new peer named `b` receives nothing. `_remote/b/*` mirrors stay on disk until GC but are not searched while `b` is unlinked, nor for a repo the new `b` does not list | `peer_identity.rs::deleting_a_peer_purges_every_users_credential_and_its_sister_secret`, `a_peer_linked_again_under_the_same_name_never_receives_the_old_credential` |
| FED-D-008 | AE | Re-point (delete and re-add same name, other host) | As D-007 | As D-007: nothing from the old link is sent to the new host, including a peer record repointed in the bucket | `peer_identity.rs::a_peer_record_repointed_at_another_host_never_receives_the_credential` |
| FED-D-009 | AE | Re-add over a banned peer | Ban `b`, then add `b` again | Error "was previously banned ... unban it first" | `domain_peer.rs::add_refuses_to_re_add_a_banned_peer_without_an_explicit_unban` |
| FED-D-010 | AE | Delete a banned peer | Ban `b`, delete `b` | Refused: unban first (for a banned sister, end the sister status first). The ban, the public list entry and `total_bans_issued` stay | `domain_peer.rs::delete_refuses_a_banned_peer_so_the_ban_survives` |
| FED-D-011 | MB | Authorization of `/_peers` | Anonymous, `bob`, `mod`, `admin`, admin without `is_federation_moderator`, a fresh instance with no bootstrap grant | Anonymous redirect to login; `bob` refused; `mod` and `admin` allowed | `webui_federation_proxy.rs::peers_is_gated_before_anything_is_forwarded`, `a_federation_moderator_reaches_peers_without_being_admin`, `a_fresh_instance_keeps_peers_closed_without_the_bootstrap_grant` |
| FED-D-012 | SEC | CSRF on every `/_peers` mutation | POST each action without, with a stale, with another session's `csrf` | Rejected by core, never forwarded | `webui_federation_proxy.rs::a_peers_mutation_is_forwarded_only_with_this_session_s_csrf_token` |
| FED-D-013 | AE | XSS in peer name on the page | Peer named `<script>` (set directly in the bucket or via sister stub) | Escaped everywhere on the page | `web_peers.rs::escapes_a_hostile_peer_name`; other fields (urls, ban reason, access-level selects, hidden inputs) AM |
| FED-D-014 | AM | Page renders hostile ban reason, URLs, `linked_at` | Stub with reason `"><script>`, 5 MB reason from a sister | Escaped; a sister's reason is cut to 500 characters before it is stored | none |
| FED-D-015 | AM | `/_peers` with 5000 peers | Seed many peer objects | Page renders; `list_all_peers` does N sequential S3 GETs per render. Public requests no longer pay that each time (P-007, O-015). Measure and bound the page | none |
| FED-D-016 | AM | Unknown action, empty action, oversized form | POST `action=zzz`, 3 MB body | "unknown action" banner; 413 at core past 2 MiB | `webui_federation_proxy.rs::an_oversized_public_api_body_is_refused_before_reaching_federation` (public only) |
| FED-D-017 | AM | Set access level to an invalid value or unknown peer | `access_level=root` and unknown name | Banner "invalid access level"; unknown name a silent no-op (banner would be better) | none |
| FED-D-018 | AE | A linked peer can be given its own rate limit | On `/_peers` set "public requests per window", then clear it | Applies to the next request from the address of its web or git URL; empty returns to the instance limit; a non-number shows "invalid rate limit" | `web_peers.rs::a_moderator_sets_and_clears_a_peers_rate_limit` |
| FED-D-019 | AM | Stored insecure peer under strict policy | See A-022 | Page marks it; no dial; credential lookup 403 | `peer_transport.rs::the_peers_page_marks_a_stored_http_peer_as_refused` |
| FED-D-020 | MB | Page chrome | Light/dark, narrow viewport | See section 5 | none |

### E. Moderation: access levels, ban, unban, public transparency

| ID | Type | Case | Steps | Expected / hardening | Existing |
|---|---|---|---|---|---|
| FED-E-001 | AE | Ban needs a reason | Empty, whitespace, 501 characters, two lines | Refused: a reason is required, one line, at most 500 characters | `domain_peer.rs::ban_rejects_an_empty_reason`, `sister_bans.rs::a_local_ban_reason_is_held_to_what_a_sister_accepts` |
| FED-E-002 | AE | Ban unknown peer | n/a | Reports false, nothing created | `domain_peer.rs::ban_is_a_no_op_success_for_an_unknown_peer` |
| FED-E-003 | AE | Ban then unban resets to browse-only | Ban a `full` peer, unban | Level is `browse_only`, reason and actor cleared | `domain_peer.rs::ban_then_unban_roundtrips_and_unban_resets_to_browse_only` |
| FED-E-004 | AE | Unban of a peer not banned | n/a | false | `domain_peer.rs::unban_is_a_no_op_for_a_peer_thats_not_banned` |
| FED-E-005 | MB | Banned peer is cut from browse | Ban `b` on A, open `A/_remote/b/alice/pub` | 404 "not found" page; no `git fetch` issued (check B's access log) | none (core handler check `peer.banned` has no test) AM |
| FED-E-006 | AE | Banned peer cannot be forked from | Fork request for a banned peer even at `full` | Error "is banned" | `domain_fork.rs::request_fork_rejects_a_banned_peer_even_at_full_access_level` |
| FED-E-007 | AM | Banned peer cannot receive PR-proxy comments | POST `/_remote_pulls/comment` | 403 "peer is banned" | `web_remote_pulls.rs` has only level and credential cases; banned AM |
| FED-E-008 | AM | Banned peer excluded from the index and search | Ban, load `/` and `/_search?q=` | Not listed (`peers_list`, `peer_repos` filter `banned`) | none |
| FED-E-009 | AE | Ban cuts search over its synced mirrors | Browse `b/alice/pub` once, ban `b`, search a string only in that repo's files | `/_search` reads a mirror only while its peer is linked, not banned and lists the repo as public; with federation down no peer mirror is searched. The files stay on disk until GC | `search_web.rs::a_mirror_is_searched_only_while_its_peer_links_and_lists_it` |
| FED-E-010 | AE | Credential lookup for a banned peer | `GET /_internal-out/credential/b` for a banned peer | 403 for a banned peer and for any level below `full` | `credential_lookup.rs::a_banned_peer_never_gets_the_credential_even_at_full` |
| FED-E-011 | AE | `BrowseOnly` peer and the PR tab | Peer at `browse_only`; open `/_remote/b/alice/pub?view=merges` while logged in with a linked credential | The tab loads without the credential (federation refuses the lookup below `full`); an anonymous visitor is sent to the login page and the peer is not called | `credential_lookup.rs::a_peer_below_full_never_gets_the_credential`, `webui_remote_pulls.rs::a_visitor_cannot_make_the_server_call_the_peer_for_merge_requests` |
| FED-E-012 | AM | Level matrix | For each of browse_only, browse_and_fork, full: browse, fork, comment | browse ok all; fork needs >= browse_and_fork; comment needs full | `domain_fork.rs::request_fork_rejects_a_browse_only_peer`; `web_remote_pulls.rs::rejects_a_peer_thats_not_full_access_level` |
| FED-E-013 | AE | Public ban list | `GET /_api/banned-peers` anonymous | Lists only banned peers with name, git URL, reason, banned_at, banned_by | `web_api.rs::banned_peers_lists_only_banned_ones_with_reason_and_actor` |
| FED-E-014 | AE | `total_bans_issued` is live | Ban, unban | Count follows; sister-synced bans excluded | `web_api.rs::instance_get_reports_a_live_count_of_currently_banned_peers` |
| FED-E-015 | SEC | Ban list leaks | Read `/_api/banned-peers` as anonymous | Exposes the ban reason and who banned (by design, public). The reason is one line of at most 500 characters. Hardening expectation: operators warned in the UI that it is public (check the form hint says so) | none |
| FED-E-016 | AM | Ban then concurrent ban | Two moderators ban the same peer concurrently with different reasons | One wins by CAS, the other is told to try again; no lost field mix; `banned_by` matches `ban_reason` | none |
| FED-E-017 | AM | Ban while a fork or browse is in flight | Start a fork of a big repo, ban mid-flight | RISK: checks happen before the fetch; the in-flight operation completes; document | none |
| FED-E-018 | MB | `is_federation_moderator` toggle | Admin toggles on `bob`; `bob` opens `/_peers`; toggle off | Access granted then revoked immediately (session re-evaluated per request); a non-admin cannot toggle | `webui_federation_proxy.rs::a_federation_moderator_reaches_peers_without_being_admin` |
| FED-E-019 | SEC | Moderator privilege confusion | `mod` (not admin) tries admin pages (`/_users`, `/_settings`) and `mod` tries to toggle their own flag | Refused; the flag grants only `/_peers` | none |
| FED-E-020 | AE | Ban of an instance linked twice | Two links to one address, ban one | Both cut off from browse, fork, comments, credentials, index, rate limit override and sister sync; `/_peers` and `peer list` show the ban on both | `ban_all_links.rs::a_ban_of_one_link_cuts_the_other_off_everywhere`, `ban_all_links.rs::a_sisters_ban_and_its_lifting_reach_every_link` |
| FED-E-021 | AE | Unban of an instance linked twice | Unban from either link, with one or two bans standing | All lifted, both links at `browse_only` | `ban_all_links.rs::lifting_the_ban_from_either_link_opens_both_at_the_lowest_level`, `ban_all_links.rs::one_unban_lifts_the_bans_of_both_links` |
| FED-E-022 | AE | Unban overtaken by another change | Change one of the links during the unban | Error naming what was lifted and what wasn't; the instance stays banned; a retry lifts the rest | `ban_all_links.rs::an_unban_that_lifts_only_some_bans_says_so_and_can_be_repeated`, `ban_all_links.rs::a_link_changed_during_an_unban_keeps_the_ban_and_its_change` |
| FED-E-023 | AE | Cost of a ban check | Many peers linked; ask about one that is open and one that another link's ban covers; ban during a check; damage the entry | At most two reads tell whether the instance is banned (`.conf/index/instance-bans/`), whatever the number of peers; no ban is missed; a damaged entry refuses the peer | `ban_reads.rs` |

### F. Gossip (beacon announce, discovery, join)

| ID | Type | Case | Steps | Expected / hardening | Existing |
|---|---|---|---|---|---|
| FED-F-001 | AE | Transitive discovery | A seeds B, B seeds C | A learns C without auto-link | `gossip_integration.rs::gossip_propagates_transitively_without_crossing_the_auto_link_threshold` |
| FED-F-002 | AE | Table upsert, reporters, empty names | Report same name from several sources, empty name or url | Accumulates distinct reporters; empties ignored | `gossip.rs::report_upserts_and_accumulates_distinct_reporters`, `report_ignores_an_empty_name_or_url` |
| FED-F-003 | AE | Re-announce with other URLs resets corroboration | Same name, new URLs | `first_seen` and `reported_by` reset | `gossip.rs::reannouncing_a_corroborated_name_with_other_urls_starts_corroboration_over` |
| FED-F-004 | AE | Announce body validation | Not JSON, `known_peers` not an array, 3 MB body, missing `instance`, `name` of 1 MB, null bytes | 400 for bad JSON; 413 at core past 2 MiB; a candidate whose name is not a valid new peer name (at most 128 bytes) or whose URL exceeds 512 bytes is never stored | `gossip.rs::report_refuses_an_oversized_or_malformed_url`, `report_refuses_a_name_no_peer_could_be_linked_under` |
| FED-F-005 | AE | `known_peers` fan-out cap | Announce with 64, 65, 1000 candidates, each pointing at the counting listener | At most 64 candidates per announce (the announcer included), one dial per instance (host and port); counter shows <= 64 dials | `gossip_ingest.rs::what_is_relayed_to_another_instance_is_bounded`, `gossip_expiry.rs::one_announce_dials_a_target_once` |
| FED-F-006 | SEC | Announce as a probe amplifier | Unauthenticated caller sends 60 announces/minute x 64 candidates | Per announce at most 64 dials; a target that fails is left alone 5 minutes, doubling to an hour. RISK (open): no cap on concurrent probes across announces, only the per-client rate limit | none |
| FED-F-007 | AE | Name squatting and hijack of a table entry | Announce candidate named `b` (an existing legitimate entry) with your own verified URLs | The entry keeps the URLs first reported under its name: other URLs are ignored until nobody has reported it for 24 h (a linked peer's report may replace an entry no linked peer vouches for). A name is only accepted if the instance at that URL confirms it, and a linked or banned name gossips as that peer or not at all | `gossip.rs::another_instance_announcing_a_known_name_never_takes_its_entry_over`, `gossip_names.rs::a_name_is_not_taken_by_an_instance_that_goes_by_another` |
| FED-F-008 | AE | Table flooding / eviction | Announce 600 distinct verified names from one controlled server | Cap 500; entries no linked peer vouches for are evicted first, and one linked peer vouches for at most 64 | `gossip.rs::an_anonymous_flood_never_evicts_a_corroborated_candidate`, `one_linked_peer_vouches_for_a_bounded_number_of_candidates` |
| FED-F-009 | AE | Announce names are validated before they are stored | Announce `name = "../x"`, newline, `<script>`, 10 KB | Never stored nor echoed: the new-peer name rule applies at report time | `gossip.rs::report_refuses_a_name_no_peer_could_be_linked_under` |
| FED-F-010 | AM | Self announce loops | Announce about itself, and a candidate whose name equals this instance's own | Never stored as its own peer: the own name is dropped from a seed's answer and auto-link skips the own instance | `gossip_sybil.rs::an_instance_never_auto_links_itself` |
| FED-F-011 | AE | Unverified candidate | Announce a candidate whose `/_federation/gossip/peers?confirm=` returns 500, times out, redirects, returns HTML or says no | Not stored. Unreachable targets are backed off (5 minutes, doubling to an hour). An instance on an earlier version, or without `own_*_base_url`, cannot confirm and is never gossiped | `gossip_names.rs::an_instance_that_cannot_confirm_its_name_is_not_kept`, `gossip_expiry.rs::a_target_that_failed_is_not_dialed_again_until_its_wait_is_over` |
| FED-F-012 | AE | Hostile seed returns thousands of candidates | FP `many-candidates:5000` as a seed | Only the first 64 entries are checked, 16 at a time, and one announce takes at most 30 s | `gossip_bounds.rs::a_seed_answer_is_verified_only_up_to_the_relay_cap`, `candidates_that_never_answer_cost_one_timeout_not_one_each` |
| FED-F-013 | AE | Hostile or slow seed blocks startup | `seed_peers` with FP `slow-headers` | The listener binds first and seeds are contacted in the background; SIGTERM drops that round | `gossip_bounds.rs::a_seed_that_never_answers_does_not_hold_the_listener_back`, `a_drain_does_not_wait_for_a_seed_that_never_answers` |
| FED-F-014 | AE | http seed never announced to | Flag off | No dial | `peer_transport.rs::an_http_seed_is_never_announced_to_by_default` |
| FED-F-015 | AE | http candidate dropped by default | Announce candidate `http://` | Dropped without dial | `peer_transport.rs::a_gossiped_http_candidate_is_dropped_by_default_without_being_dialed`, `..._is_verified_with_the_opt_in` |
| FED-F-016 | AE | Tick dialing and budgets | Table with 8 slow candidates | The tick announces to its sampled peers at once (30 s each); corroboration makes at most 32 dials at once, 4 per peer's list, in at most 30 s; a candidate several peers list is checked once; shutdown drops the tick | `gossip_corroboration_bounds.rs::corroboration_takes_at_most_its_budget`, `gossip_drain.rs::a_drain_drops_the_announces_in_flight` |
| FED-F-017 | AM | Seed list with unreachable and reachable mix | `seed_peers = [dead, B]` | One dead seed never stops the others or startup | none |
| FED-F-018 | AM | Replay of an announce | Capture and replay the same announce 1000 times | Idempotent upsert; `last_seen` refresh only; per-IP limit applies | none |
| FED-F-019 | AM | Announce with no `own_*` configured on the receiver | Receiver without own URLs | Still answers announce; it confirms no name, so others never gossip about it | `gossip_names.rs::an_instance_that_cannot_confirm_its_name_is_not_kept` |
| FED-F-020 | AE | `GET /_federation/gossip/peers` data exposure | Anonymous call | Returns only linked, non-banned peers (a random 64 at most), marked `vouched`; unverified announcements are not listed. Public by design; document as accepted | `gossip_ingest.rs::the_peer_list_holds_linked_peers_only` |
| FED-F-021 | AM | Announce vs ban | Announce a candidate whose name matches a banned peer | Stored in the table (table never consults bans) but never auto-linked (banned skipped) | `gossip_integration.rs::auto_link_tick_ignores_banned_peers_as_sources` (sources only); candidate-side AM |
| FED-F-022 | AE | Many names, same URLs | 500 names for one URL | Names announced for one instance take one entry, and an instance vouched for under many names is linked once | `gossip_sybil.rs::an_instance_announced_under_many_names_takes_one_entry`, `an_instance_vouched_for_under_many_names_is_linked_once` |

### G. Auto-link by corroboration

| ID | Type | Case | Steps | Expected / hardening | Existing |
|---|---|---|---|---|---|
| FED-G-001 | AE | Needs both sources and age | 3 sources and young; 1 source and old | Neither promoted. Sources are manually linked, non-banned peers, counted by the host and port of their web URL | `gossip.rs::auto_link_requires_both_enough_linked_sources_and_enough_age` |
| FED-G-002 | AE | Promotes once corroborated | 3 manually linked peers list `x` in their `/_federation/gossip/peers`, age passed, `own_*` URLs set | `x` linked as `browse_only`, `auto_linked=true` | `gossip_integration.rs::auto_link_tick_promotes_a_candidate_once_corroborated_by_enough_linked_sources` |
| FED-G-003 | AE | Announce naming linked peers corroborates nothing | Anonymous announce claims `reporter = linked peer` | Not credited | `gossip_integration.rs::an_announce_naming_linked_peers_corroborates_nothing` |
| FED-G-004 | AE | Reporters must be currently linked | Source unlinked after reporting | Not counted | `gossip.rs::auto_link_ignores_reporters_that_arent_currently_linked` |
| FED-G-005 | AE | Banned peers are not sources | Ban a source | Not asked, not counted | `gossip_integration.rs::auto_link_tick_ignores_banned_peers_as_sources` |
| FED-G-006 | AE | Already-linked is not re-offered | n/a | skipped | `gossip.rs::auto_link_never_reoffers_an_already_linked_name` |
| FED-G-007 | SEC | Sybil with three admin-linked puppets | Attacker runs three instances that the admin linked by hand, all list candidate `evil` | Promoted to `browse_only` with `auto_linked = true`; that is the documented relaxation. Auto-linked peers never count as sources. Lab must show the threshold, the log line "auto-linked after gossip corroboration", and that nothing above `browse_only` is granted | `gossip_sybil.rs::an_auto_linked_peer_is_not_a_source` |
| FED-G-008 | AE | Age from anonymous announce | Attacker announces `evil` once, waits `auto_link_min_age` | An anonymous announce never counts as a source. Age (`first_seen`) may still come from it, so an old anonymous entry qualifies as soon as three manually linked peers list it (by design) | `gossip_sybil.rs::one_anonymous_announce_never_comes_back_as_corroboration` |
| FED-G-009 | AE | Auto-link points git URL at a different host | Candidate web URL honest, `git_base_url` elsewhere | Refused: a gossiped candidate whose git URL is not on the web URL's host is dropped before it is dialed | `peer_git_url.rs::a_gossiped_peer_keeps_its_git_url_on_its_own_host` |
| FED-G-010 | SEC | Promoted peer name is attacker-chosen | Candidate named `github` or `Admin` or lookalike | Plain-ASCII lookalikes such as `github` or `Admin` are still valid names: whoever runs an instance picks its `instance_name`. RISK (spoofing), limited to the charset in D-003 | none |
| FED-G-011 | AM | Promotion race with admin add | Admin adds `x` at the same moment as the tick | One create-only write wins, the other logs "collision" | none |
| FED-G-012 | AM | Promotion failure is non-fatal | Candidate goes down between corroboration and add | Logged, tick continues | none |
| FED-G-013 | AM | Auto-linked peer cannot be sister | Request sister for an auto-linked peer | Refused in `request` and `receive_handshake`, UI shows "n/a (auto-linked)" | `sister.rs::request_rejects_an_auto_linked_peer` |
| FED-G-014 | AM | Moderator raises an auto-linked peer to full | Set level `full` | Allowed (manual override); `auto_linked` stays true | none |
| FED-G-015 | AE | `auto_link_min_sources = 0` | Misconfiguration | Refused at load: 0 sources would promote every verified candidate | `config.rs::auto_link_needs_at_least_one_source` |
| FED-G-016 | AM | Corroborate fetch from a linked peer that lies or is huge | Linked peer FP returns 8 MiB of candidates | Truncated to 64 per peer and tick, one dial per instance; others ignored | `gossip_corroboration_bounds.rs::corroboration_dials_a_bounded_number_of_candidates_at_once` |

### H. Sister instances (mutual handshake and ban sync)

| ID | Type | Case | Steps | Expected / hardening | Existing |
|---|---|---|---|---|---|
| FED-H-001 | AE | Handshake confirms on both sides only when both requested | A requests B, then B requests A | A and B `sister_confirmed`, secret equal both sides | `web_sister.rs::a_handshake_confirms_on_both_sides_once_each_side_requested` |
| FED-H-002 | AE | One-sided request never confirms | A requests only | A shows "requested, awaiting other side" | `sister.rs::receive_handshake_requires_a_matching_local_request_first` |
| FED-H-003 | AE | Forged handshake is refused (dial-back) | Attacker POSTs handshake naming `b` with a made-up secret | B's registered URL does not vouch, `ok:false` | `web_sister.rs::a_forged_handshake_is_refused_because_the_real_peer_wont_vouch_for_it` |
| FED-H-004 | AE | Staged secret authenticates nothing | Staged but unconfirmed | `sister_by_secret` ignores it | `sister.rs::a_staged_request_secret_is_vouched_for_but_authenticates_nothing` |
| FED-H-005 | AE | Confirmed secret cannot be overwritten | Handshake again with another secret | Rejected, same secret replays OK | `web_sister.rs::receive_handshake_rejects_a_different_secret_once_already_confirmed` |
| FED-H-006 | AE | Ban-event and bans need the secret | No, wrong, unconfirmed secrets | 401 | `web_sister.rs::ban_event_and_bans_get_require_a_valid_sister_secret` |
| FED-H-007 | AE | Ban event applies and lists | Ban at A, event at B | B lists the ban with provenance | `web_sister.rs::ban_event_applies_and_bans_get_reflects_it` |
| FED-H-008 | AE | Stub peer for unknown name | Ban of an unlinked name | Stub `Peer` with `banned=true`, browse-only, `synced_from_sister` set | `sister.rs::apply_ban_event_creates_a_stub_peer_for_an_unknown_name` |
| FED-H-009 | AE | Invalid name or git URL in an event | Name `../x`; then a valid unknown name with git URL `javascript:` | Invalid name: refused, nothing stored. Invalid git URL: the ban still lands, on a stub stored without the URL, with a warning in the log | `sister.rs::apply_ban_event_refuses_an_invalid_name`, `sister_bans.rs::a_sister_ban_for_an_unknown_name_with_a_bad_url_lands_as_a_stub_without_it` |
| FED-H-010 | AE | Sister unban lifts only its own bans | A bans, B (sister) unbans | Local bans and those of other sisters remain | `sister.rs::a_sister_unban_never_lifts_a_ban_it_did_not_put_here` |
| FED-H-011 | AE | Echo of a local ban stays local | A bans, B echoes back | Stays this instance's (counts in `total_bans_issued`). A local ban of a peer a sister had banned also becomes this instance's own | `sister.rs::a_local_ban_echoed_back_by_a_sister_stays_this_instances_own`, `sister_bans.rs::a_local_ban_of_a_peer_a_sister_banned_becomes_this_instances_own` |
| FED-H-012 | AE | http sister gets nothing | Stored `http://` sister, flag off | No event, no secret leaves | `peer_transport.rs::a_stored_http_sister_is_sent_no_ban_event_or_secret` |
| FED-H-013 | AM | Reconcile converges after a lost push | Drop the push (FP or firewall), wait a tick | Both lists converge to the same set; unban also converges | none (`sister_reconcile_interval_secs=5` makes it fast) |
| FED-H-014 | AM | Reconcile with an empty list from a hostile sister | Sister returns `[]` | All bans synced from it are lifted (by design). It can lift only bans it brought | none |
| FED-H-015 | AE | Compromised sister mass-bans | Sister sends 10,000 ban events for every linked peer name and for random names | At most 500 of one sister's bans stand here and a reconciliation takes at most 50 new ones; a sister here cannot be banned by another; new names follow the peer name rule. It can still ban up to 500 linked peers (by design) | `sister_bans.rs::a_sister_brings_a_bounded_number_of_bans_per_round_and_in_total`, `a_sister_cannot_ban_a_sister_or_itself` |
| FED-H-016 | AE | Long or hostile `reason`, `banned_by`, `banned_at` from a sister | 2 MiB reason, HTML and control chars, spoofed `banned_by = "admin"` | Reason cut to 500 characters and `banned_by` to 64, control characters replaced, a `banned_at` that is not a timestamp replaced. `banned_by` is still whatever the sister says | `sister_bans.rs::a_sister_ban_carries_bounded_text` |
| FED-H-017 | AE | A local unban of a sister's ban sticks | Unban locally a ban inherited from a sister, wait a reconcile | Stays unbanned; `/_peers` says sisters' bans for that peer are ignored until it is linked anew | `sister_bans.rs::a_local_unban_outlives_the_sister_that_still_lists_the_ban`, `relinking_a_peer_drops_the_local_override` |
| FED-H-018 | SEC | Handshake DoS and dial-back abuse | Anonymous flood of `/_federation/sister/handshake` for linked names | Each call triggers one outbound dial-back to the REGISTERED URL (not attacker chosen) only if `sister_requested`; otherwise returns false early. Per-IP limit applies | none |
| FED-H-019 | SEC | Verify oracle | `/_federation/sister/verify` with guesses | Answers only yes/no, requires the exact secret (constant time); rate-limited by IP only; staged secrets are 160 bit | none |
| FED-H-020 | SEC | Sister secret in transit | Capture traffic in the lab | Secret is sent in a JSON body (handshake) and as bearer (events) over `http://` in the lab; in strict mode https only | `peer_transport.rs` family |
| FED-H-021 | AM | Sister request when `own_*` unset | Request in UI | "sister requested locally ... set both" message; no half state shown as confirmed | none |
| FED-H-022 | AE | Sister ended or deleted | On `/_peers` end the sister status (or withdraw a pending request); separately, delete a confirmed sister and re-add it | Secret deleted and the bans it brought lifted, without deleting the peer in the first case; a re-added peer starts with no secret. A banned sister can be cut loose without being unbanned | `sister_end.rs::a_banned_sister_can_be_cut_loose_and_deleted_without_the_sync_resuming`, `a_pending_sister_request_can_be_withdrawn`, `bans_of_a_sister_that_is_gone_are_lifted`; the other side ends it too, told with the shared secret: `sister_end_notice.rs` |
| FED-H-023 | AM | Replays | Replay a captured ban-event | Idempotent: an identical replay changes nothing; a replay with older content from the same sister overwrites its own ban's reason and time | none |
| FED-H-024 | AE | `sister_by_secret` cost | Unauthenticated requests with random bearer | At most three bucket reads per call, plus one for a sister confirmed by an earlier version and one if another link's ban covers it; one for a secret nobody holds (`.conf/index/sister-secret/`) | `sister_index.rs` |

### I. Public API (`/_api/instance`, `/_api/repos`, `/_api/banned-peers`)

| ID | Type | Case | Steps | Expected / hardening | Existing |
|---|---|---|---|---|---|
| FED-I-001 | AE | Instance name does not leak storage | Local and S3 bucket | Name is the announced host or `gitquarry`, never the bucket path or name | `web_api.rs::instance_get_does_not_expose_a_local_bucket_path`, `..._an_s3_bucket_name`, `..._names_the_instance_by_its_announced_host` |
| FED-I-002 | AM | Version disclosure | `curl /_api/instance` | Returns `version` (exact crate version). RISK (low): exact version fingerprinting; accepted for the version-skew handling (see U group) | none |
| FED-I-003 | MC | Anonymous list is public-only | `curl A/_api/repos` | Only `public` repos; never `private`, `limited`, `unlisted` | `gitquarry-core/tests/api/internal_api.rs::public_repos_lists_only_visible_public_repos` (core side) |
| FED-I-004 | AM | Fields exposed per repo | Inspect JSON | `name`, `description`, `topics`, counts, `default_branch`? Only `RepoSummary` fields; no owner emails, no uids, no sizes | none |
| FED-I-005 | MC | `/_api/repos/<name>` | Public, private, nested `team/sub/deep`, encoded `%2F`, `..`, trailing slash, very long | Public found; others 404 "no such repo, or no access"; same body for private and nonexistent | none (HTTP level) |
| FED-I-006 | SEC | Token listing adds only scoped repos | Token for `alice/priv` on B, `Authorization: Bearer` | Public plus that repo, only while owner still has `reporter`; revoked access removes it | `gitquarry-core/tests/api/internal_api.rs::authorize_and_summarize_returns_a_private_repos_summary_only_to_someone_entitled` (core side) ; HTTP-level AM |
| FED-I-007 | SEC | Invalid, expired, revoked, malformed Authorization | `Bearer`, `bearer x`, `Basic`, `Bearer a b`, 100 KB value, non-ASCII | Treated as anonymous (never an error); never a 500 | `web_rate_limit_middleware.rs::a_bearer_that_resolves_to_no_token_is_still_held_to_the_public_ceiling` |
| FED-I-008 | SEC | Private repo name via a different case or Unicode normalisation | `/_api/repos/ALICE/PRIV` | Same answer as nonexistent | none |
| FED-I-009 | SEC | Response timing and size reveal private repos | Compare size and latency of `/_api/repos` anonymous vs with token for a repo not in token | Equal | none |
| FED-I-010 | SEC | CORS and caching headers | `OPTIONS`, `Origin: https://evil` | No permissive CORS. UNVERIFIED: no CORS layer is in `public_routes`; browsers cannot read cross-origin without it (good). Caching: I-011 | none |
| FED-I-011 | AE | Tokened answer cached by an intermediate proxy | Same URL with and without `Authorization` through a caching proxy | `Vary: Authorization` on every `/_api/*` and `/_federation/*` answer, `Cache-Control: no-store` when the request carried an `Authorization` header | `web_api.rs::an_answer_to_a_token_is_never_cached_nor_shared_with_anonymous_callers` |
| FED-I-012 | AE | Core failure is an error | Stop core, `curl /_api/repos` | 502 "repo listing unavailable", never `200 []` | `web_api.rs::the_repo_listing_says_so_when_core_is_down_instead_of_listing_nothing` |
| FED-I-013 | AM | `banned-peers` with a hostile stored reason | See H-016 | JSON-encoded, content type `application/json` | `web_api.rs::banned_peers_lists_only_banned_ones_with_reason_and_actor` |
| FED-I-014 | AM | Method and content-type handling | POST to GET routes, `HEAD`, `TRACE` | 405; HEAD handled; nothing stateful on GET | none |
| FED-I-015 | AM | Large listings | 20,000 public repos | Response size, memory and latency bounded. RISK (open): `/_api/repos` has no pagination; callers refuse an answer over 8 MiB, so a very large instance lists nothing on its peers | none |

### J. Fine-grained tokens

| ID | Type | Case | Steps | Expected / hardening | Existing |
|---|---|---|---|---|---|
| FED-J-001 | AE | Create returns the secret once | `/_account/tokens` create with label, repo, write on/off, expiry | Secret shown once, only hash stored (`token_<40 hex>`), resolves to owner | `web_tokens.rs::a_created_token_is_shown_once_and_resolves_to_its_owner` |
| FED-J-002 | AE | Empty repo list refused | no repos | refused | `domain_token.rs::create_rejects_an_empty_repo_set` |
| FED-J-003 | AE | Unknown repo or bad label creates nothing | n/a | refused | `web_tokens.rs::creating_a_token_for_an_unknown_repo_or_with_a_bad_label_creates_nothing`; `access_tokens.rs::validate_token_label_*` |
| FED-J-004 | AE | Existence oracle for private repo names | Logged-in `bob` creates a token for `alice/priv` | Same message, "repo doesn't exist", for a repo that does not exist and one the user has no `reporter` on | `web_tokens.rs::a_repo_the_user_cannot_use_reads_like_one_that_does_not_exist` |
| FED-J-005 | AE | Token lifetime is bounded | Create with `expires_days` blank, `abc`, `-1`, `0`, `1.5`, `366`, `99999999999` | Blank means 90 days; the maximum is 365; anything else is refused and creates no token | `web_tokens.rs::a_bad_lifetime_creates_no_token_instead_of_one_that_never_expires`, `a_token_without_a_lifetime_gets_the_default_and_never_lasts_forever` |
| FED-J-006 | AM | Expiry boundary | Token with 1 day; set the clock past it (change `expires_at` in a test bucket) | Refused at or after the instant (`<=` comparison on fixed-width strings) | none (`resolve_by_token` covered only via web test above) |
| FED-J-007 | SEC | Clock skew | Move host clock backwards and forwards by 25 h while using an expiring token | Token validity follows the verifying host's clock only; `format_unix_secs` lexical compare: year 10000 and negative edge UNVERIFIED | none |
| FED-J-008 | AE | Revoke is owner scoped and reports | Revoke as owner, as other user, unknown uid | true / false / false | `domain_token.rs::create_then_revoke_roundtrips_and_revoke_is_owner_scoped`, `web_tokens.rs::revoking_reports_whether_a_token_was_actually_revoked` |
| FED-J-009 | AE | Revoke forgets sealed copies | After revoke | No archived hash copy left | `domain_token.rs::revoking_a_token_leaves_no_copy_of_its_hash`, `..._purges_the_copy_an_earlier_revocation_left`, `revoking_a_token_archives_nothing_of_its_owner_index`; `fsck_archived_credentials.rs`, `fsck_revoked_token_copies.rs` |
| FED-J-010 | SEC | Revoked token is dead everywhere at once | Use the token on `/_api/repos`, `/_api/pulls`, git clone over HTTP, immediately after revoke | All refuse; no cache keeps it (federation has no token cache; core `git_http` resolves per request) | none (git and API combined AM) |
| FED-J-011 | SEC | IDOR on revoke and on list | POST `action=revoke&uid=<other user's token uid>` as `bob` | "no such token", the other token intact; page lists only own tokens | `domain_token.rs::..._revoke_is_owner_scoped` |
| FED-J-012 | SEC | Token owner renamed or deleted | Delete user `alice`, recreate `alice` (new person) | Tokens revoked on deletion (core refuses deletion unless federation confirms) and again before the name is taken, so the new `alice` inherits nothing | `gitquarry-core/tests/auth/auth_domain_user_delete.rs::deleting_a_user_revokes_their_federation_tokens`, `a_user_is_kept_when_their_federation_tokens_cannot_be_revoked`, `auth_domain_user_tokens.rs`; with the revocation failed, `gitquarry-core/tests/api/federation_token_owner.rs` |
| FED-J-013 | AM | User rename | Rename a user that owns tokens (there is no rename) | Tokens must follow or die; a token names its owner by username and account uid, and both must match | none |
| FED-J-014 | SEC | Token scope = owner's live permission | Owner loses access to the repo after token creation | Token stops listing and authorising (live `authorize` per request); `write=false` cannot merge | `web_api_pulls.rs::a_reporter_opens_a_same_repo_merge_request` partial; merge by read-only token AM |
| FED-J-015 | SEC | Privilege confusion: federation token on core's own API and vice versa | `Bearer token_...` on `/_api/v1/...`, a `gqpat_` PAT on `/_api/repos` and `/_api/pulls` | Each token type refused by the other API (`api/auth.rs` says federation tokens are federation's API) | none |
| FED-J-016 | SEC | Session cookie on federation API | `/_api/pulls` with only a session cookie | Not accepted (bearer only), so no CSRF surface | none |
| FED-J-017 | SEC | Token brute force | 100k guesses | Each guess is a SHA-256 lookup; 160-bit secret; the public bucket limits per IP; nothing locks the owner. Expectation: no timing oracle between "unknown" and "wrong owner" | none |
| FED-J-018 | AM | Token table growth and `last_used_at` write amplification | 1000 requests/s with one token | RISK: `touch_token_last_used` writes the token object on each authorised request (S3 PUT per request, CAS conflicts under concurrency) | none |
| FED-J-019 | AM | Token index and object divergence | Delete the object but leave the index, and the inverse | `resolve_by_token` re-verifies `token_hash`; a stale index fails closed | none |
| FED-J-020 | AM | Two tokens, same label; label with HTML | `<img onerror>` label | Escaped in the page (`escape_html`) | `web_tokens.rs::read_only_and_read_write_tokens_render_distinct_scope_labels` (labels only) |
| FED-J-021 | AM | Page forms without `csrf` | POST create without csrf | Core refuses | `webui_federation_proxy.rs::a_peers_mutation_...` pattern for `/_account/tokens` AM |
| FED-J-022 | AE | Empty forwarded uid refused | `x-gitquarry-user-uid:` empty | 401 so nobody reads `.conf/peer-tokens//` | `web_tokens.rs::an_empty_forwarded_uid_is_refused_so_it_never_reaches_the_instance_credentials` |
| FED-J-023 | AE | Hash and secret generators | n/a | prefix, uniqueness, deterministic hash | `access_tokens.rs::generate_secret_is_prefixed_and_unique`, `hash_token_is_deterministic_and_sensitive_to_input` |

### K. Peer credentials (the user's secret for another instance)

| ID | Type | Case | Steps | Expected / hardening | Existing |
|---|---|---|---|---|---|
| FED-K-001 | AE | Link requires a linked peer | Link for a name that is not linked | Refused | `domain_peer_credential.rs::set_rejects_a_peer_name_that_isnt_actually_linked` |
| FED-K-002 | AE | Overwrite and list | Link twice | Overwrites, lists sorted | `domain_peer_credential.rs::set_then_get_roundtrips_and_a_second_set_overwrites`, `list_and_delete_roundtrip` |
| FED-K-003 | AE | Unlink purges sealed copies | After unlink | no history copy | `domain_peer_credential.rs::deleting_a_credential_leaves_no_copy_of_its_secret`, `..._purges_the_copy_an_earlier_deletion_left` |
| FED-K-004 | AE | Validation | empty, 513 chars, control chars, long label | Refused | `access_peer_tokens.rs::validate_peer_credential_rejects_*` |
| FED-K-005 | AE | Credential is bound to one link of a peer | See D-007, D-008 | Bound to the link id and web URL it was pasted for: a re-pointed or re-created peer receives nothing and the user pastes it again | `peer_identity.rs::a_peer_record_repointed_at_another_host_never_receives_the_credential` |
| FED-K-006 | SEC | Credential is shown back? | Open `/_account/tokens` after linking | The page lists peer, label, time only; never the secret | `web_tokens.rs` page tests (partial) |
| FED-K-007 | SEC | Credential lookup is only for the caller's own uid | `GET /_internal-out/credential/b` with another user's uid header | Only the internal-token holder can ask; the header decides whose secret: trust boundary is core. Verify core always passes the session's own uid (`remote_repo` uses `u.uid`) | `peer_transport.rs::core_is_not_handed_a_credential_for_a_stored_http_peer` |
| FED-K-008 | SEC | Credential sent to the peer on the merges tab | Open merges tab with a linked credential | Sent only for a `full`, non-banned peer, to the `web_base_url` returned with the secret, through the SSRF guard, no redirects | `webui_remote_pulls.rs::the_credential_only_goes_to_the_address_federation_bound_it_to`, `credential_lookup.rs` |
| FED-K-009 | SEC | Sister secrets share storage with user credentials | `.conf/peer-tokens//<peer>` (empty uid) | A user whose uid is empty (pre-uid record) must never be accepted | `web_tokens.rs::an_empty_forwarded_uid_is_refused...` |
| FED-K-010 | AE | Credentials go when the peer is deleted | Delete peer, open `/_account/tokens` | No row left for it | `peer_identity.rs::deleting_a_peer_purges_every_users_credential_and_its_sister_secret` |

### L. PR proxy (inbound `/_api/pulls*`, outbound comment, PR tab)

| ID | Type | Case | Steps | Expected / hardening | Existing |
|---|---|---|---|---|---|
| FED-L-001 | AE | Unknown token is 401 | n/a | 401 | `web_api_pulls.rs::an_unknown_token_is_still_unauthorized` |
| FED-L-002 | AE | Core failure is not a verdict | Core down | 502, never 401/403/404 | `web_api_pulls.rs::an_unreachable_core_is_a_bad_gateway_not_an_access_verdict` |
| FED-L-003 | AE | Reporter opens a same-repo MR | read+write token with reporter; a read-only one | Created; 403 | `web_api_pulls.rs::a_reporter_opens_a_same_repo_merge_request` |
| FED-L-004 | AE | Cross-repo source needs read on the source | Token owner cannot read the source private fork | Refused | `web_api_pulls.rs::a_merge_request_from_a_private_fork_the_token_owner_cannot_read_is_refused` |
| FED-L-005 | AE | Merge needs `write` token AND developer | read-only token merge; write token for a reporter owner | 403 both | `web_api_pulls.rs::a_read_only_token_neither_opens_a_merge_request_nor_comments` |
| FED-L-006 | SEC | IDOR across repos | Token for repo X posts to repo Y (name), by uid trick `uid_for_name` | 403 "lacks sufficient access"; repo not in token | none |
| FED-L-007 | AE | Repo existence oracle | Token holder asks for a nonexistent repo vs an existing private repo not in the token | The same 403 for both | `web_api_pulls.rs::a_missing_repo_and_a_forbidden_one_answer_alike` |
| FED-L-008 | SEC | Public repo reads need no token | `GET /_api/pulls?repo=public`, `/detail` | Allowed for anonymous; private requires token; writes always require token | none (HTTP level) |
| FED-L-009 | AE | Error text leakage | Make core return an error (bad repo name, storage down) on `list`, `detail`, `create`, `comment`, `merge` | No core text or internal address: a dependency failure is 502 "... failed, try again later"; what core refuses as a client error keeps its status and reason (bad branch 422, unknown merge request 404) | `web_api_pulls.rs::a_core_failure_does_not_reach_the_caller_as_core_text`, `what_core_refuses_is_a_client_error_with_its_reason` |
| FED-L-010 | SEC | Injection through MR fields | Titles, branches (`--upload-pack=`, `../`, `refs/heads/x y`), description 5 MB, comment body with markup | Validated by core; stored as text; rendered escaped; branch args after `--end-of-options` | none (core domain tests UNVERIFIED) |
| FED-L-011 | SEC | Comment spoofing | Token owner posts comments; `author` is the token owner's username on the receiving instance | A user of A commenting on B appears as B's owner of the token, not as A's user; check the UI shows the credential label origin. UNVERIFIED | none |
| FED-L-012 | AE | Outbound comment gates | no uid, not full, no credential | 401 / 403 / 403 | `web_remote_pulls.rs::rejects_without_the_forwarded_uid_header`, `rejects_a_peer_thats_not_full_access_level`, `rejects_without_a_linked_credential` |
| FED-L-013 | AE | http peer never receives the comment | Stored `http://` peer | Never leaves | `peer_transport.rs::a_remote_comment_to_a_stored_http_peer_never_leaves_this_instance` |
| FED-L-014 | AE | Peer error body reflected | Peer FP returns 500 with HTML or 8 MB | The viewer sees the peer's status code only, not its body, URL or address; the detail goes to the log | `error_text.rs::a_peer_that_refuses_a_comment_is_reported_without_its_text_or_address` |
| FED-L-015 | MB | PR tab renders hostile peer data | FP serving PR titles/comments with markup | Everything escaped, links not clickable `javascript:` | `webui_remote_pulls.rs` (guard only) |
| FED-L-016 | AM | Replay of a comment POST | Resubmit the same form | Duplicate comment is created (no idempotency key); document as accepted or add dedupe | none |
| FED-L-017 | SEC | Token carried on the wrong route | `Bearer` token on `/_federation/sister/*` | Ignored/401 | none |
| FED-L-018 | AE | Merge requests of a repo the peer doesn't list | Open `?view=merges` and `?view=merge&number=` of an unlisted, limited or private repo with a credential the peer accepts, one it rejects, none, and as a visitor; with a peer that redirects, fails or sends garbage | Only the accepted credential opens them, with no mirror made; every other case, and every other view, is the 404 of a missing repo; the credential goes only to the address it is bound to | `webui_remote_unlisted.rs`, `headless/federation.rs::the_merge_requests_of_a_repo_a_node_does_not_list_open_with_its_token_alone` |

### M. Remote browse (tree, blob, log, blame, commit, refs, summary)

| ID | Type | Case | Steps | Expected / hardening | Existing |
|---|---|---|---|---|---|
| FED-M-001 | MB | Summary, tree, blob, log, blame, commit | A: `/_remote/b/alice/pub`, `?view=tree&path=`, `?view=blob&path=README`, `?view=log`, `?view=blame&path=...`, `?view=commit&sha=` | Pages render with `remote` badge, links stay under `/_remote/b/alice/pub`, refs table lists branches/tags | none (UI) |
| FED-M-002 | AE | Anonymous visitor cannot trigger a fetch | Anonymous GET of `/_remote/b/<any existing public repo>` | Sees only what is already mirrored and otherwise is sent to the login page; a repo the peer does not list as public is 404 for everyone (its merge requests aside, FED-L-018). A logged-in view fetches at most once a minute per mirror, with at most 4 peer fetches at once (503 after 30 s of waiting) | `webui_remote_repo.rs::an_anonymous_visit_never_makes_this_server_fetch`, `a_repo_the_peer_does_not_list_is_never_fetched_even_logged_in` |
| FED-M-003 | AE | Arbitrary repo names create mirror directories | `/_remote/b/aaaa1 ... aaaaN` for nonexistent repos | Unlisted names are refused before anything is created; a peer gets at most 256 mirrors; a failed first fetch leaves none behind | `webui_remote_repo.rs`, `peer_fetch.rs` |
| FED-M-004 | SEC | Path traversal in the repo and peer segments | `/_remote/b/..%2f..%2f`, `/_remote/..%2fx/y`, `%00`, backslash, very long, `.git` suffix, encoded slashes | `sanitize_path` and `mirror_path` (only normal components, inside `mirrors_root`) refuse; peer name resolved as one literal segment | `webui_federation_proxy.rs::a_remote_peer_name_cannot_leave_the_peer_lookup_route`, `a_remote_peer_name_is_looked_up_as_one_segment` (peer side); repo side AM |
| FED-M-005 | SEC | Private on the peer after caching | Browse `b/alice/pub`, make it private on B, browse again | 404 once core's peer list no longer has it (the list is refreshed about every 60 s, and may be shown up to 5 minutes old while a slow peer is asked again). The old mirror stays on disk until GC and is not searched | none |
| FED-M-006 | SEC | Peer repo deleted or force-pushed | Delete and rewrite history on B | `--prune` and `+refs/*:refs/*` follow; mirror reflects; no stale refs; HEAD symref updated only if the target ref exists | none |
| FED-M-007 | SEC | Hostile git repo contents | Peer repo with: 1M refs, a 5 GiB pack, a deep tree of 100k directories, a file named `-p`, a `.git` directory inside a tree, symlink to `/etc/passwd` and `../../`, a path 4096 chars, case-colliding names, invalid UTF-8, a submodule URL, `.gitattributes` with filters, huge blame | Each git run against a peer is killed after 10 minutes or once the pack received passes 1 GiB. RISK (open): ref count, tree size and blame cost are not bounded | none |
| FED-M-008 | AE | Slow peer git service | FP git smart HTTP that trickles bytes | http(s) transfers under 1000 B/s for 60 s are aborted, and any git run is killed after 10 minutes; at most 4 run at once. The per-repo lock is still held during the fetch | `gitquarry-core/tests/peer_fetch.rs` |
| FED-M-009 | SEC | Markup in README and file names | Hostile README (`<script>`, `javascript:` links, SVG with script, huge image), file names with HTML | Rendered with the same sanitising as local repos; SVG and HTML blobs served with nosniff and `Content-Disposition` or as text | none |
| FED-M-010 | SEC | Peer-provided names in links | Branch `x"><script>`, tag with `'`, ref with unicode RTL | Escaped in tables and hrefs (percent-encoded) | none |
| FED-M-011 | AM | Empty repo and repo without HEAD | Empty repo on B | "Empty repo" message, no 500 | none |
| FED-M-012 | AM | SHA-256 object-format repos | Peer repo with sha256 | `remote_object_format` creates a matching mirror; unsupported formats fail clearly | none |
| FED-M-013 | AM | Concurrent browse of the same repo | 50 parallel requests | One fetch at a time (lock), the rest wait; no corruption | none |
| FED-M-014 | AM | Peer unreachable during browse | B down | Error page (400/502), no stale-as-fresh; the old mirror untouched | none |
| FED-M-015 | AM | Remote browse as anonymous vs logged in | Both | Same view; fork form only when logged in | none |
| FED-M-016 | AM | `ref=` and `path=` parameter validation | `ref=--upload-pack=x`, `path=../..`, 10 KB, NUL | `validate_rev`, `validate_tree_path` refuse | none |
| FED-M-017 | SEC | Mirror isolation between peers | Peer `b` and peer `c` both serve `alice/pub` | Separate `_remote/b/alice/pub` and `_remote/c/alice/pub`; a repo name cannot spill into another peer's namespace via `/` in the name | none |
| FED-M-018 | SEC | Clone via `_remote` | `git clone A/_remote/b/alice/pub` | Not a git route; 404 or HTML | none |

### N. Cross-instance fork

| ID | Type | Case | Steps | Expected / hardening | Existing |
|---|---|---|---|---|---|
| FED-N-001 | MB | Fork happy path | Logged in as `alice@A`, summary of `b/alice/pub`, fork to own namespace | New repo `alice/pub` on A, public, same refs/HEAD, `forked_from_peer = {peer b, repo}`, audit record `repo.fork`; B untouched | `internal_api.rs` covers rejection only; happy path AM |
| FED-N-002 | AE | Unlinked, browse-only, banned peers | Also: a repo the peer does not list as public | Refused with reasons; only a repo the peer lists as public can be forked | `domain_fork.rs::request_fork_rejects_a_peer_that_isnt_linked`, `..._a_browse_only_peer`, `..._a_banned_peer_even_at_full_access_level`, `a_repo_the_peer_does_not_list_is_never_forked` |
| FED-N-003 | AE | Namespace control re-verified in core | Acting user does not control the destination | `ok:false` | `internal_api.rs::fork_from_remote_rejects_a_namespace_the_acting_user_doesnt_control` |
| FED-N-004 | SEC | Privilege confusion: fork into another user's or group's namespace | `namespace=bob` as `alice`; group `team` without owner; `dest_owner_uid` of another user | Refused (`acting_user_controls_namespace`: own uid, admin, or group owner) | same test; group variant AM |
| FED-N-005 | SEC | Direct call to `/_internal-out/fork` with forged `acting_username` | Holder of the token claims admin | Accepted (trust boundary, see B-007); core still rechecks namespace for the claimed user, and refuses a name without the uid of its account | `gitquarry-core/tests/peer_fork.rs::a_fork_is_refused_without_the_account_its_name_stands_for` |
| FED-N-006 | SEC | Fork of a name that exists | Destination exists | `ok:false` "already exists"; no overwrite | none |
| FED-N-007 | SEC | Race: two forks to the same destination | Concurrent | The first wins; one asked for while it runs is refused before fetching anything, no half-written repo | `gitquarry-core/tests/peer_fork.rs::a_retry_does_not_repeat_a_fork_still_being_fetched` |
| FED-N-008 | RES | Peer dies mid-fork | Kill B during the fetch | Error; no repo record left half-created. The mirror is fetched before the destination is created, but a failure while packing or uploading still leaves an empty destination (`seed_from_remote` calls `create_repo` first and has no cleanup). RISK (open) | none |
| FED-N-009 | SEC | Disk and quota | Fork a 5 GiB repo | The source fetch is capped (1 GiB pack, 10 minutes). Refused before the fetch if the owner has no quota left, and before storing anything if the pack doesn't fit | `gitquarry-core/tests/peer_fork.rs::a_fork_larger_than_what_is_left_of_the_quota_is_refused`, `an_owner_with_no_quota_left_is_refused_before_the_peer_is_asked` |
| FED-N-010 | SEC | Description and metadata from the peer | Peer description 1 MB, markup | Description cut to 500 characters when federation reads the listing, then shown escaped | none |
| FED-N-011 | SEC | Forked repo visibility | Peer repo public; fork | Always `Public` on A even if A's default is private. By design; make sure the UI says so | none |
| FED-N-012 | SEC | Repo name rules for destination | `name` with `..`, `/`, 300 chars, reserved names | `new_repo_name` rules apply | none |
| FED-N-013 | AM | Fork provenance spoof | Peer label `b` is only a label | `forked_from_peer` records the peer name, not the URL: a later re-point of `b` changes what the badge claims. RISK minor | none |
| FED-N-014 | SEC | LFS, hooks, submodules | Peer repo with LFS pointers, `.gitmodules`, hooks dir | Only objects and refs are copied; no hooks executed; LFS pointers stay pointers | none |
| FED-N-015 | SEC | CSRF on the fork form | POST `/_fork/...` without token | Refused | none (UI test UNVERIFIED) |
| FED-N-016 | AM | Source repo not public on the peer | `source_repo_name` of a private repo | Refused before any fetch: the peer's public list does not hold it, and the message does not say whether it exists | none |
| FED-N-017 | SEC | The username passes to another account during a fork into a group | Delete the account mid-fetch, create another of that name that manages the group | Refused, nothing stays | `gitquarry-core/tests/peer_fork.rs::a_fork_into_a_group_does_not_go_on_as_another_account_of_the_same_name` |

### O. Federated index, search, caches

| ID | Type | Case | Steps | Expected / hardening | Existing |
|---|---|---|---|---|---|
| FED-O-001 | MB | Index federated section | `/` on A with peer `b` | Section per peer with that peer's public repos, links to `/_remote/b/<repo>` | none |
| FED-O-002 | AE | Peer repo list cached for a minute | Reload repeatedly | One fetch per minute per peer | `peer_outbound.rs::peer_repos_are_fetched_once_for_repeated_views` |
| FED-O-003 | AE | Cache stampede | 200 simultaneous anonymous views at expiry | One view is built at a time for any number of requests and served again for 10 s; each peer's list is kept 60 s; at most 8 peers are asked at once, for at most 30 s | `peer_repos_cache.rs::a_burst_of_views_on_a_cold_cache_dials_each_peer_once`, `a_cold_cache_dials_a_few_peers_at_a_time` |
| FED-O-004 | AE | Failure shows an empty list, briefly | Peer down for 5 s | A failed fetch shows that peer without repos and is retried after 5 s, doubling up to 60 s | `peer_repos_cache.rs::a_peer_that_failed_once_is_back_soon_after_it_recovers`, `a_peer_that_keeps_failing_is_dialed_less_and_less` |
| FED-O-005 | AE | Hostile peer listing | FP returns repos named like local repos, with `name = ../x`, huge descriptions, 100,000 repos (8 MiB), duplicates | Entries are shown only under that peer's section; a repo whose name isn't a valid repo path is dropped, a description is cut to 500 characters and topics to 20 of 50; the count is bounded only by the 8 MiB answer cap | `peer_listing.rs` |
| FED-O-006 | SEC | XSS via peer metadata (index) | FP repos with name, description, topics `"><script>`, `javascript:`, SVG, 10 KB | Escaped by maud at core; topics rendered as text, not links with unescaped hrefs | none |
| FED-O-007 | SEC | XSS via peer metadata (search) | `/_search?q=` matching hostile peer metadata | Escaped | `search_web.rs::peer_metadata_hits_link_to_the_remote_browse_view` (links) |
| FED-O-008 | AE | Search never syncs a peer | Search with a peer repo not yet mirrored | No fetch, only metadata hits | `search_web.rs::a_peer_repo_is_searched_from_its_mirror_and_never_synced_by_search` |
| FED-O-009 | AE | Search skips banned or deleted peers' mirrors | See E-009 | See E-009: not searched | `search_web.rs::a_mirror_is_searched_only_while_its_peer_links_and_lists_it` |
| FED-O-010 | AE | Search leaks private repos | Peer repo that was public when mirrored, now private on B | Not searched once the peer's list no longer has it (after the list refreshes, see M-005) | `search_web.rs::a_mirror_is_searched_only_while_its_peer_links_and_lists_it` |
| FED-O-011 | SEC | Search cross-peer info disclosure | Search term matching peers' metadata | Only metadata of non-banned peers' public repos | none |
| FED-O-012 | AE | Local private and unlisted repos never searched | n/a | Excluded | `search_web.rs::a_private_repo_is_never_searched`, `an_unlisted_repo_is_never_searched` |
| FED-O-013 | RES | Federation down | Stop federation | Index loads, federated section absent, no error | none |
| FED-O-014 | SEC | Mirror GC vs lock | Evict a mirror while a browse holds it | GC must respect locks. UNVERIFIED | none |
| FED-O-015 | AE | `peer_repos` cost per anonymous view | 100 peers | Views do not each read the peers or dial them: one view per 10 s, lists kept 60 s, 8 dials at once; a peer never asked is waited for up to 3 s, then listed without repos, and a slow peer's last list (at most 5 minutes old) is shown while it is asked again | `peer_repos_cache.rs::repeated_views_do_not_read_the_peers_again`, `a_peer_that_hangs_holds_the_first_view_only_briefly`, `a_list_that_ran_out_is_served_while_a_slow_peer_is_asked_again` |

### P. Rate limiting, body limits, response caps

| ID | Type | Case | Steps | Expected / hardening | Existing |
|---|---|---|---|---|---|
| FED-P-001 | AE | Window logic | max then block, independent keys, expiry frees | | `rate_limit.rs::allows_up_to_max_then_blocks_within_the_window`, `keys_are_independent`, `public_and_token_buckets_are_independent`, `a_zero_max_blocks_immediately`, `evicting_idle_keys_never_resets_a_key_still_at_its_ceiling`, `an_expired_window_frees_up_the_allowance_again` |
| FED-P-002 | AE | 429 per caller only | One IP exceeds, another not | 429 only for the first; internal routes never limited | `web.rs::public_routes_429_past_the_configured_ceiling_but_only_for_that_caller`, `other_routes_are_never_rate_limited` |
| FED-P-003 | AE | Per-peer override and the toggle | Set a limit for a peer on `/_peers`; call from the address its web or git URL resolves to; then `rate_limit_peer_override_by_ip = false` | The override applies (matched by resolved address, IPv6 by /64, reloaded at most every 30 s and at once after a `/_peers` change); a banned peer or an internal resolution carries none; disabled falls back to the instance limit | `web_rate_limit_middleware.rs::peer_override_applies_by_default`, `peer_override_disabled_falls_back_to_the_instance_ceiling`, `a_peer_linked_by_dns_name_gets_its_override_at_the_address_it_resolves_to`, `a_banned_peer_loses_its_override` |
| FED-P-004 | AE | Garbage bearer cannot dodge the public ceiling | n/a | Held to public | `web_rate_limit_middleware.rs::a_bearer_that_resolves_to_no_token_is_still_held_to_the_public_ceiling` |
| FED-P-005 | SEC | Callers behind a reverse proxy | Put nginx in front of core; send from two clients, with `trust_forwarded_for` off, then on | Off (default): all share the proxy's address and one public limit. On: each client is keyed by the entry the proxy appended. Never enable it without a proxy that sets the header | `webui_federation_proxy.rs::federation_is_told_the_client_core_s_own_limits_count` |
| FED-P-006 | AE | IPv6 rotation | One host with a /64 | Core sends federation the /64 of an IPv6 client, so addresses in one /64 share a key | `webui_federation_proxy.rs::federation_is_told_the_client_core_s_own_limits_count` |
| FED-P-007 | AE | A refused caller costs no peer reads | Anonymous flood with `rate_limit_peer_override_by_ip = true` | Overrides are cached 30 s, so requests do not list the peers; made-up bearer tokens stop being looked up once a client passes the public limit | `rate_limit_reads.rs::a_caller_past_the_ceiling_costs_no_peer_reads`, `made_up_bearer_tokens_stop_being_looked_up_past_the_ceiling` |
| FED-P-008 | SEC | "unknown" key | Request without `x-forwarded-for` direct to federation | All share the key `unknown` | none |
| FED-P-009 | AM | Counter memory | 1M distinct keys | Swept once per window; memory bounded to keys of the last two windows | `rate_limit.rs::evicting_idle_keys...` |
| FED-P-010 | AM | Restart resets the counters | Restart federation | In-memory only: counters reset (documented tradeoff) | none |
| FED-P-011 | AE | Core body caps | Public API and sister bodies over 2 MiB | 413 at core, never reaches federation | `webui_federation_proxy.rs::an_oversized_public_api_body_is_refused_before_reaching_federation`, `an_oversized_sister_body_is_refused_before_reaching_federation` |
| FED-P-012 | AE | Peer response cap | Peer answers over 8 MiB (header or streaming) | Refused | `peer_outbound.rs::an_oversized_peer_answer_is_refused` |
| FED-P-013 | AM | Endless chunked body without length | FP `endless-body` | Refused after 8 MiB, within the 10 s request timeout | none (`read_capped` handles it; test covers header only: UNVERIFIED which) |
| FED-P-014 | AM | Slowloris from a peer | FP `slow-headers`, `slow-body` (1 byte/s) | Total request timeout 10 s (`reqwest::timeout`) ends it; 100 parallel slow peers do not exhaust the process (tasks, memory) | none |
| FED-P-015 | SEC | Slowloris against federation's own listener | Open 10,000 idle connections to core's public port and to federation `listen` | Core behaviour: UNVERIFIED (axum default has no header read timeout); federation is reachable only by core/token holders | none |
| FED-P-016 | AE | Connection exhaustion by many linked peers | 500 linked peers each slow | The repo listing asks at most 8 peers at once within 30 s; corroboration makes at most 32 dials at once within 30 s | `peer_repos_cache.rs::a_cold_cache_dials_a_few_peers_at_a_time`, `gossip_corroboration_bounds.rs` |
| FED-P-017 | AM | JSON bombs | Deeply nested JSON (10,000 levels), huge numbers, duplicate keys, 5 MB strings | `serde_json` recursion limit (128) returns an error; no panic | none |
| FED-P-018 | AM | Unknown fields and wrong types | `RepoSummary` with `star_count: "x"` | The whole list fails to parse: one bad entry hides all of that peer's repos. Document | none |

### Q. Shutdown, readiness, restart ordering

| ID | Type | Case | Steps | Expected / hardening | Existing |
|---|---|---|---|---|---|
| FED-Q-001 | AE | In-flight finishes and exit 0 | SIGTERM with a request open | Request completes; exit 0 | `graceful_shutdown.rs::a_request_in_flight_finishes_and_the_process_exits_cleanly` |
| FED-Q-002 | AE | Past the grace is cut | Request longer than the grace | Cut; exit | `graceful_shutdown.rs::a_request_past_the_grace_is_cut_and_the_process_exits` |
| FED-Q-003 | AE | Second signal exits at once | | exit 1 | `graceful_shutdown.rs::a_second_signal_exits_at_once` |
| FED-Q-004 | RES | Ticks stop | SIGTERM mid-gossip tick and mid sister reconcile | A gossip tick (announces, corroboration, an auto-link not yet being written) is dropped at once; an auto-link being written finishes. No new sister reconcile pass starts, but one in flight is not interrupted: it runs until done or until the grace cuts it | `gossip_drain.rs::a_drain_drops_the_announces_in_flight`, `a_drain_drops_the_corroboration_in_flight`, `the_process_exits_at_once_in_the_middle_of_a_tick` (sister reconcile: none) |
| FED-Q-005 | RES | Ordering: federation before core | Start federation first | Federation starts (core not needed at start); `/_internal/*` calls fail until core is up; no crash loop | none |
| FED-Q-006 | RES | Ordering: core before federation | Start core only | Core serves; `module:federation` not ready until federation starts | `readiness.rs::a_configured_module_that_is_down_is_not_ready` |
| FED-Q-007 | RES | Stop order | Stop core first then federation (docs say stop modules after core) | Federation drains cleanly; no write loss | none |
| FED-Q-008 | RES | Restart during a sister handshake | Kill B between handshake and confirm | Initiator shows "requested"; retry converges; replay is idempotent | none |
| FED-Q-009 | RES | SIGKILL in the middle of a peer write | Kill during ban | CAS object either old or new | none |
| FED-Q-010 | AM | Unready phase | Federation has no unready phase | Listener stops at once, new connections (including health) are refused | none |

### R. Secrets in logs, argv, bucket, memory

| ID | Type | Case | Steps | Expected / hardening | Existing |
|---|---|---|---|---|---|
| FED-R-001 | SEC | No secret in argv | `ps -eo args` while running | `gitquarry-federation` and `gitquarry` carry no passphrase, token or secret in argv (flags carry only paths and binds; `--set KEY=VALUE` would: do NOT use it for secrets, and check the usage text says so) | none |
| FED-R-002 | SEC | No secret in the environment of child processes | `git fetch` children and hooks | `HOOK_ENV` passes only listed vars; the `internal_token` never in a child environment | none |
| FED-R-003 | SEC | Logs with `RUST_LOG=trace` | Run every case with trace logging and grep the logs for: `internal_token`, passphrase, `token_`, peer credential secrets, sister secrets, `Authorization` | None appear. A peer URL with userinfo is refused at link time, so none can reach logs or `/_peers` from a new link (a record stored before that rule keeps its URL until re-added) | none |
| FED-R-004 | SEC | Error strings with URLs | Dial errors (`couldn't reach {url}`) | Errors shown to users carry no URL, address, bucket path or git command; the detail goes to the log | `error_text.rs` |
| FED-R-005 | SEC | `Debug` of secrets | `AcceptedTokens` has no `Debug`; `Secret` type | Not printable | `ipc.rs` unit only |
| FED-R-006 | SEC | Secret at rest | Inspect the local bucket directory for plaintext (`grep -r token_ $LAB/a/bucket`) | Nothing readable: everything sealed (XChaCha20Poly1305); object names are not sealed (peer and token uids visible) | none |
| FED-R-007 | SEC | Archived copies after delete | Revoke, unlink, delete user, then `gitquarry fsck --archived-credentials` | Zero left; `--apply` forgets | `fsck_archived_credentials.rs` family, `domain_token.rs`, `domain_peer_credential.rs` |
| FED-R-008 | SEC | Config file modes | `config check` | Warns/fails group-writable secret files | `config_check.rs::a_group_writable_secret_file_fails` |
| FED-R-009 | SEC | Crash dumps and panic messages | Induce a panic path (malformed input) | No secret in panic text; `Secret` does not derive Debug with the value. UNVERIFIED for `PeerCredential` (derives `Debug` with the secret inside: RISK if ever logged with `{:?}`) | none |
| FED-R-010 | AE | The secret reaches the browser only once | Token creation page | Shown once; the token page is always sent with `Cache-Control: no-store` | `web_tokens.rs::token_pages_and_the_secret_they_show_are_never_cached` |
| FED-R-011 | SEC | Referer leak | Remote browse page links to external sites (peer-controlled README) | `Referrer-Policy: no-referrer` or same-origin on core pages so `/_account/tokens?...` is not leaked. UNVERIFIED | none |
| FED-R-012 | SEC | Authorization header to the peer after a downgrade | Redirect https to http on the same host | Never followed (no redirects) | `peer_transport.rs::a_redirect_to_http_is_not_followed_even_with_the_opt_in` |

### S. Web UI and CLI surfaces

| ID | Type | Case | Steps | Expected / hardening | Existing |
|---|---|---|---|---|---|
| FED-S-001 | MB | `/_peers` as admin, moderator, user, anonymous | See D-011 | | `webui_federation_proxy.rs` family |
| FED-S-002 | MB | `/_account/tokens` as a user and anonymous | Logged in: page; anonymous: login redirect | | `webui_federation_proxy.rs::account_tokens_asserts_the_session_s_own_uid` |
| FED-S-003 | MB | Account settings nav shows the tokens tab only when federation is configured | With and without `[federation]` | Link present / absent (`federation_ui_active`) | none |
| FED-S-004 | MB | Remote header and tabs | `/_remote/...` | tabs summary, log, tree, merges; badge "remote" | none |
| FED-S-005 | MB | Users admin page toggle "make federation moderator" | As admin | Button flips and badge shows | none |
| FED-S-006 | MC | `/_readyz` reasons | Break each module | See Q and B | `readiness.rs` |
| FED-S-007 | MC | `gitquarry rotate internal-token --out FILE` | Run, then phases | File 0600, never overwritten (exit 1), token never printed | none (rotate has its own tests UNVERIFIED) |
| FED-S-008 | MC | `gitquarry config check` | See A-017 | | `config_check.rs` |
| FED-S-009 | MC | `gitquarry fsck --archived-credentials` | See R-007 | exit codes 0/1 | `fsck_archived_credentials.rs` |
| FED-S-010 | MC | `gitquarry-federation --help`, `--version`, bad flag | Run | usage, version, exit 2 on error | none |
| FED-S-011 | MC | `gq` has no federation command | `gq --help` | Confirm none; any federation automation must use the HTTP API or UI. Record as a gap | none |
| FED-S-012 | MB | i18n and escaping | Switch locale on `/_peers`? Federation pages are English only (hard-coded strings) | Federation's page bodies are English only; core's frame follows the locale. Flag as a gap if the project expects localised pages | none |
| FED-S-013 | MB | Git over HTTP with a federation token | `git clone http://token:x@A/...` private repo in the token | Works for listed repos; read-only token cannot push; unknown token 401 | `git_http.rs::a_read_only_federation_token_can_fetch_but_not_push_and_an_unknown_one_is_unauthorized`, `a_write_federation_token_can_push` |
| FED-S-014 | SEC | Token as git password for a repo not in the token | n/a | `ok:false` (token must list the exact uid) | `internal_out.rs` logic; AM at HTTP level |
| FED-S-015 | SEC | Token over SSH | Use the token as ssh password | Not supported (SSH ignores it). Note the concept doc flags an ssh `upload-pack` inconsistency for guests; unrelated to tokens | none |

### T. Resilience and failure injection (summary table, details in section 4)

| ID | Type | Case | Expected |
|---|---|---|---|
| FED-T-001 | RES | Peer killed during add verification | Add fails, nothing stored |
| FED-T-002 | Peer killed mid-response of `/_api/repos` (FP `close-mid-body`) | Error; that peer listed without repos and retried after 5 s (O-004) | Error, list cached empty 60 s (O-004) |
| FED-T-003 | RES | Peer killed during `git fetch` for browse | Error page; mirror stays consistent for the next fetch; lock released |
| FED-T-004 | RES | Peer killed during fork | See N-008 |
| FED-T-005 | RES | Partial JSON (truncated after valid prefix) | Parse error, not partial data accepted |
| FED-T-006 | RES | S3/bucket error on federation reads (`chmod 000` the bucket dir) | `/_peers` and the internal peer routes answer 503, never "no linked instances"; `/_api/instance` and `/_api/banned-peers` answer 503; mutations fail with an error; the index has no federated section. `/_account/tokens` still renders empty lists (RISK, open) |
| FED-T-007 | RES | S3 error on writes (read-only bucket) | Ban, token create, link fail with a visible error; no partial state (token create is a single batch) |
| FED-T-008 | RES | CAS conflicts | Two actions on one peer: one fails with a clear message |
| FED-T-009 | RES | Core restarts while federation runs | Federation keeps serving; core calls resume; no connection pool poison |
| FED-T-010 | RES | Federation restarts while core runs | `/_peers` 502 meanwhile; gossip table is in memory so it is lost (rebuilt from seeds, auto-link corroboration age restarts: RISK for slow-moving trust) |
| FED-T-011 | RES | Clock jump | Gossip age and token expiry depend on the wall clock (`SystemTime`); a backward jump delays auto-link and extends tokens; a forward jump promotes early |
| FED-T-012 | RES | Disk full on core mirrors | Fetch fails, error shown, no corruption |
| FED-T-013 | RES | Disk full for federation | There are no files except logs; bucket local engine writes fail |
| FED-T-014 | RES | Network partition between A and B for 1 h | Index shows B empty after cache expiry; sister reconcile fails and logs each tick; bans converge after heal |

### U. Version skew and upgrade / downgrade

| ID | Type | Case | Steps | Expected / hardening | Existing |
|---|---|---|---|---|---|
| FED-U-001 | AE | Core and federation of different wire versions | Rebuild one with another `WIRE_PROTOCOL_VERSION` | 409 on every call; core `/_readyz` `module:federation` | `readiness.rs::a_module_at_another_wire_version_is_not_ready` |
| FED-U-002 | AM | Peer on an older version: missing fields | FP omits `total_bans_issued`, omits `topics`, adds unknown fields | `total_bans_issued` defaults 0; unknown fields ignored; missing required field fails the parse | none |
| FED-U-003 | AM | Peer on a newer version: new enum values | `access_level`-style or `action` values unknown (`"action":"mute"`) | 400 for ban-event; whole list rejected if a repo field changes type | none |
| FED-U-004 | AM | Unknown protocol version negotiation | There is none between instances (only core-federation loopback has a version header). Peer-to-peer has no version gate: RISK: any mismatch shows up as parse errors | none |
| FED-U-005 | AM | Stored data from an older release | `Peer` records without `access_level`, `banned`, `auto_linked`, `sister_*` | Deserialise with defaults: `Full`, not banned, manual | none (serde defaults only) |
| FED-U-006 | AM | Downgrade after new fields were written | Old binary reads a newer `Peer` | Unknown fields ignored; a ban made by the new binary: old binary has no `banned` field and ignores it, then writes the record back WITHOUT it when it rewrites the peer (CAS put of its own struct): the ban silently disappears. RISK | none |
| FED-U-007 | AM | Core upgraded alone, federation old | | 409 until redeploy; document order (both) | `ipc.rs` |
| FED-U-008 | AM | Rolling `internal_token` rotation under traffic | Phase A to C with a load loop | Zero 401 during phases | none |
| FED-U-009 | AM | Concept doc paths vs real routes | `/_profile/<user>/tokens`, `/_api/pulls*` | Only the routes in `web/mod.rs` exist; old paths 404 | none |
| FED-U-010 | AM | Old http peers after upgrade to the https rule | Stored `http://` peer | Kept, refused at call time, marked on `/_peers` | `peer_transport.rs` family |

---

## 3. Security section

### 3.1 Authorisation matrix

Legend: Y allowed, N refused (expected status), L limited to own data, T needs the right token/credential, `-` not applicable. "Peer token" is a fine-grained `token_...` bearer. "Sister" is the bearer secret of a confirmed sister. "Token holder" means a process holding `internal_token` (trusted by design).

| Endpoint (through core unless marked) | Anonymous | User session | Admin or federation moderator | Peer token | Sister secret | Internal token holder |
|---|---|---|---|---|---|---|
| `GET /_api/instance` | Y (rate limited) | Y | Y | Y | Y | Y |
| `GET /_api/repos`, `/_api/repos/{name}` | Y public only | Y public only (session ignored) | Y public only | Y public + scoped repos | public only | Y |
| `GET /_api/banned-peers` | Y | Y | Y | Y | Y | Y |
| `GET /_api/pulls`, `/detail` | public repo only | public repo only | public repo only | T (reporter on scoped repo) | N | Y |
| `POST /_api/pulls`, `/comment` | N 401 | N 401 (no cookie auth) | N 401 | T reporter | N | Y |
| `POST /_api/pulls/merge` | N | N | N | T needs `write` and developer | N | Y |
| `POST /_federation/gossip/announce`, `GET /_federation/gossip/peers` | Y (rate limited) | Y | Y | Y | Y | Y |
| `POST /_federation/sister/handshake`, `/verify` | Y but needs matching local request and dial-back / exact secret | Y | Y | Y | Y | Y |
| `POST /_federation/sister/ban-event`, `GET /_federation/sister/bans`, `POST /_federation/sister/end` | N 401 | N | N | N | Y | Y |
| `/_peers` GET/POST | N login | N 403 | Y | N | N | Y (X-Gitquarry-User trusted) |
| `/_account/tokens` | N login | L own | L own | N | N | Y (any uid) |
| `POST /_remote_pulls/comment`, `/_remote_pulls/create` | N login | Y (needs credential, peer full) | Y | N | N | Y |
| `/_remote/{peer}/{repo}` (core) | L listed public repos already mirrored; otherwise login | Y listed public repos; merge requests of others with a credential the peer accepts | Y | - | - | - |
| `/_fork/{repo}` peer branch (core) | N login | Y own namespaces | Y | - | - | - |
| `/_internal-out/*` (federation loopback) | unreachable via core's public router | same | same | - | - | Y |
| `/_internal/*` (core loopback) | unreachable | unreachable | unreachable | - | - | Y |
| git smart HTTP with token as password | - | - | - | T (scoped repo, read; write only if `write`) | - | - |

Execute the matrix: for each cell marked N, send the request and assert the status, and that no state changed. For each cell marked Y that returns data, assert the data does not exceed the row's scope. Cells to inspect twice (RISK): `/_remote/*` anonymous (M-002), `/_api/pulls` detail errors (L-009), existence oracle (J-004, L-007).

### 3.2 SSRF and outbound control

Covered by group C. Requirements to verify on every outbound path: (a) peer web calls in federation (`peer_request`): verify, repos, announce, gossip peers, comment, handshake, verify, ban event, bans; (b) core's `git fetch`/`ls-remote` (`peer_guard::check`); (c) core's PR tab HTTP calls. Each must: refuse non-https in strict mode, resolve once and pin, refuse every non-public class, refuse redirects, bound time (10 s federation; git: 10 minutes, and 60 s under 1000 B/s over http) and size (8 MiB federation; git: 1 GiB pack). Unique vectors to try: decimal/octal/hex IPs, IPv4-mapped IPv6, `0.0.0.0`, `localhost.`, `[::]`, userinfo tricks, a public name that returns A and AAAA mix, CNAME to internal, `*.nip.io`/`localtest.me`-style names that resolve to loopback, ports 22/25/6379/9200 on a public host (no port allow-list exists: RISK, scanning of open ports on public hosts is possible via timing and error text), IPv6 zone ids, DNS with TTL 0 rebinding (C-012, C-013, C-014), HTTP 30x to each of the above (C-009), git `ext::` and `file://`.

### 3.3 Token leakage

- In responses: token secret only in the create response, sent with `no-store` (R-010).
- In logs and argv: R-001 to R-004.
- In URLs: git clone with `token@host` puts the token in shell history and in the URL; peer URLs with userinfo are refused (R-003).
- In errors reflected to the browser: L-009, R-004.
- To the wrong host: K-005, D-007, E-011.
- Via referrer: R-011.
- Via caches: I-010, I-011.

### 3.4 Injection through peer-supplied data (stored and reflected XSS)

Every field a peer controls and where it renders:

| Data from the peer | Rendered at | Case |
|---|---|---|
| instance `name` | `/_api/instance` only, not rendered | C-022 |
| repo `name`, `description`, `topics`, counts | `/` federated section, `/_search` peer hits, fork description, `/_remote/<peer>/<name>` links | O-005, O-006, O-007, N-010 |
| gossip candidate `name`, URLs | `/_peers` after auto-link, index peer section label, `_remote/<name>` path, logs | F-009, G-010, D-003, D-013 |
| ban `reason`, `banned_by`, git URL (via sister) | `/_peers`, public `/_api/banned-peers` JSON | H-016, D-014, I-013 |
| git content (README, file names, branches, tags, commit messages, author names, emails, avatars via commit emails) | `/_remote` pages through core's renderers | M-009, M-010 |
| PR titles and comments (remote PR tab) | `/_remote/...?view=merges` | L-015 |
| error bodies | banner on `/_peers`, JSON errors | L-014 |

Payload set to use everywhere: `<script>alert(1)</script>`, `"><img src=x onerror=alert(1)>`, `' onmouseover='alert(1)`, `javascript:alert(1)`, `data:text/html,...`, `</textarea><svg onload=alert(1)>`, `{{7*7}}`, `${7*7}`, markdown link `[x](javascript:alert(1))`, markdown image with `onerror`, RTL override U+202E, zero-width chars, 100 KB repeated string, NUL byte, CRLF in a header-bound value (`name = "a\r\nSet-Cookie: x=1"`), emoji and astral characters. Expected: always escaped, never an executed script, check with the Brave console for CSP violations and `document.cookie` untouched. Core's CSP header (if any) must also be asserted: UNVERIFIED.

### 3.5 Denial of service limits (what bounds exist today)

| Resource | Bound today | Missing / RISK |
|---|---|---|
| Inbound body at core | 2 MiB | none |
| Outbound response from a peer | 8 MiB, 10 s total; repo descriptions and topics cut, impossible names dropped | repo count |
| Gossip table | 500 entries, names 128 bytes, URLs 512; unvouched entries evicted first, 64 per linked peer | none |
| Announce fan-out inbound | 64 dials per request, backoff for dead targets | no global concurrency across requests; per-IP limit only (F-006) |
| Gossip outbound answer verification | 64 entries, 16 at once, 30 s | none |
| Startup seed bootstrap | after the listener binds, in the background | none |
| `peer_repos` fan-out | one view per 10 s, lists kept 60 s, 8 dials at once, 30 s | none |
| Rate limit | per client address 60/min public (IPv6 by /64), per token owner 120/min | proxy collapse unless `trust_forwarded_for` (P-005) |
| `git fetch` | 10 minutes, 1 GiB pack, 4 at once, once a minute per mirror | ref count, tree size (M-007) |
| Mirrors on disk | listed public repos only, 256 per peer, GC by age | none |
| Sister events | 500 standing bans per sister, 50 new per reconciliation, bounded text | none |
| Token creation | lifetime at most 365 days | per-user count |
| Per-request S3 reads | overrides cached 30 s, sister secret at most 3 reads | `/_peers` and `/_api/banned-peers` list all peers |

### 3.6 Downgrade attacks

- https to http: stored http peers keep working only with the opt-in (U-010, C-001..C-004). A peer announcing an `http://` URL of itself cannot downgrade traffic (candidate dropped).
- Opt-in as a global switch: one flag disables BOTH the https rule and the SSRF address guard (documented). Hardening expectation: a lab flag must not be settable by anything remote; confirm it is only a file key (no UI, no env override except `--set`).
- Token downgrade: a `write` token never becomes broader than the owner's live permission (J-014); a `read-only` token cannot merge (L-005).
- Access level downgrade by unban (resets to `browse_only`): E-003.
- Version downgrade of the binaries: U-006.
- ssh vs https for git URLs: core pins both; an `ssh://` peer's host key must already be trusted under its name (C-014).
- Auto-link grants only `browse_only` (G-002, G-014).

### 3.7 Additional adversarial scenarios not tied to one function

| ID | Type | Scenario | Expected |
|---|---|---|---|
| FED-X-001 | SEC | Confused deputy: peer A makes B's core fetch from C's private network through A's candidate git URL | C-015, C-005: refused in strict mode |
| FED-X-002 | SEC | Two instances announce each other's URLs with swapped names (trust-on-first-use poisoning) | F-007: second announce overwrites; mitigation needed |
| FED-X-003 | SEC | Identity change of a linked peer (its host now serves another instance) | C-023: undetected |
| FED-X-004 | SEC | Replay of a signed request | There are no signed requests between instances, only bearer secrets over TLS; a captured sister bearer works until either side ends the sister status (no nonce, rotation or expiry). RISK |
| FED-X-005 | SEC | Clock skew between instances | Token expiry and gossip age use each instance's own clock. A sister's `banned_at` is only checked to look like a timestamp, so it can still be far in the future |
| FED-X-006 | SEC | Federation disabled mid-flight (remove `[federation]`, restart core) | Tokens used as git passwords no longer resolve (fail closed), federation tokens stay in the bucket |
| FED-X-007 | SEC | Cross-instance user confusion | Username `alice@A` and `alice@B` are different people; tokens and comments carry bare usernames. Check what the PR comment author shows on the remote side (L-011) |
| FED-X-008 | SEC | Private repo leaks through error messages | Fork or browse of a private repo on the peer: error must not echo the peer's response beyond status |
| FED-X-009 | SEC | Private repo leaks through search | Only metadata of PUBLIC repos is cached; mirrors fetched only for public repos; stale mirror after privatisation (O-010) |
| FED-X-010 | SEC | Federated listing includes unlisted/limited repos | I-003 |
| FED-X-011 | SEC | `Authorization` forwarded to the wrong place | Core forwards the bearer to federation only (loopback) |
| FED-X-012 | SEC | Mass assignment | Extra fields on forms (`banned=true`, `access_level` on add) | Add always creates `Full`; ignored extras |

---

## 4. Resilience and failure-injection cases

Method: use `FP` modes (1.6), `kill -STOP/-CONT <pid>` to freeze a process, `kill -9`, `chmod` on the bucket directory, `tc`-free tricks (a listener that accepts and never replies), and iptables-free closure by stopping the peer. Record, for each: the HTTP status the end user sees, the log line, whether state changed, and whether the process stays responsive.

| ID | Failure | Where injected | Expected |
|---|---|---|---|
| FED-RES-001 | Peer killed (SIGKILL) while A verifies it on `/_peers` add | A to B | add error naming the URL; no peer stored; the request returns within 10 s |
| FED-RES-002 | Peer frozen (SIGSTOP) during `/_api/repos` fetch from the index | A to B | request ends at 10 s; the index waits at most 3 s for a peer never asked before and otherwise shows the last list |
| FED-RES-003 | Peer frozen during `git fetch` for browse | A core to B | bounded: under 1000 B/s for 60 s aborts an http(s) fetch, any git run is killed after 10 minutes; the per-repo lock is held until then |
| FED-RES-004 | Peer closes the socket after sending half of a JSON body | FP `close-mid-body` | parse error, nothing stored, no partial entries |
| FED-RES-005 | Peer returns 200 with HTML | FP `wrong-type` | parse error; for gossip silently dropped |
| FED-RES-006 | Peer returns 3xx loop | FP redirect | error, no follow |
| FED-RES-007 | S3 read errors on federation | `chmod 000 $LAB/a/bucket` while running | page and API behaviour per T-006 |
| FED-RES-008 | S3 write errors during token create/ban/link | read-only bucket | error banners; no partial entities (token create is one batch; ban is one CAS put; sister events best effort) |
| FED-RES-009 | S3 error while auto-linking | same | logged, tick continues |
| FED-RES-010 | Restart ordering matrix | all 6 orders of (core, federation, peer) | converge without manual action; readiness correct |
| FED-RES-011 | Version skew: A new, B old (and the reverse) | build two releases | U-002 to U-006 |
| FED-RES-012 | Rapid link/unlink/ban/unban storm (1000 ops) with the tick running | concurrent | no panics; final state equals the last op; no lost sealed-history cleanup |
| FED-RES-013 | Sister push lost, then peer returns | block the sister port briefly | H-013 convergence |
| FED-RES-014 | Memory under hostile gossip (F-004, F-008, F-012) | FP | RSS stays bounded; record growth |
| FED-RES-015 | Thread/task leak under slow peers (P-014) | 500 parallel slowloris peers | no more than 8 repo-list dials and 32 corroboration dials at once; `ss -tn | wc -l` returns to baseline | wc -l` returns to baseline within 15 s |
| FED-RES-016 | Core slow (SIGSTOP) while federation answers a public request | core frozen | federation returns 502 within 15 s, not a hang |
| FED-RES-017 | Both processes SIGKILLed during a fork | A | N-008: no half repo visible |
| FED-RES-018 | Disk full on `mirrors_root` | tmpfs of 16 MiB | fetch error; no corrupted mirror reused later |

---

## 5. Browser checklist (Brave extension)

Use the Brave extension to drive these. For each page record: console errors, network failures, and whether the layout holds. Run light and dark themes (Appearance setting), densities, and a narrow viewport (about 375 px wide) as in the tracker checks; check touch targets of at least 44x44 CSS px, keyboard-only operation (tab order, visible focus), landmark and heading structure, form labels (`label for` / `aria-label`), contrast at least 4.5:1 for text and 3:1 for controls and borders, table headers with `scope`, flash messages announced (`role=status`/`alert`), and no horizontal scroll at 375 px.

| # | Page and state | What to look at |
|---|---|---|
| 1 | `A /_peers` empty ("no linked instances yet") | Heading, empty row spans the table, add form fields have labels, placeholder not used as the only label |
| 2 | `/_peers` with 3 peers: manual, auto-linked, banned, stored-http | Row states: level select with its "set" button, rate limit field, "banned: reason" text, "n/a (auto-linked)", "sisters" with "end sister status", "requested, awaiting other side" with "withdraw", refused-transport warning in bold; all usable by keyboard and without JS |
| 3 | `/_peers` ban form | Reason input is named by `aria-label` only; ban, delete and end-sister act on click with no confirmation (RISK); narrow viewport table scroll (9 columns, inline forms) |
| 4 | `/_peers` banners | The message is a `<p class="flash flash-warn">` with no `role`; screen readers do not announce; contrast of the muted text in dark theme |
| 5 | `/_peers` hostile peer name/URL/reason | Escaped, no script, layout not broken by 5 KB or RTL text; `<code>` URLs wrap |
| 6 | `/_account/tokens` empty and populated | Token table, scope labels (`read-only`/`read+write`), expiry date, create form labels, checkbox label, revoke buttons with accessible names (all say "revoke": ambiguous per row, add `aria-label` with the label) |
| 7 | Token creation result | One-time secret in `<code>`, selectable, copy affordance absent, `no-store` (go Back and check the secret does not reappear: R-010), referrer leak when clicking any link |
| 8 | Link a peer credential form | `secret` input is `type=password` with `autocomplete=off`; label association |
| 9 | `/` index with a federated section | Peer headings, repo rows, `remote` indication, links go to `/_remote/<peer>/<repo>`; hostile description from FP; empty peers; slow peer (page load time must not exceed ~10 s) |
| 10 | `/_search?q=` with peer metadata hits | Hits labelled "remote, metadata only" vs "remote, content" (design says it should); escaping; links |
| 11 | `/_remote/<peer>/<repo>` summary | Refs table, commit table, fork form (logged in only), `remote` badge, tabs `summary | log | tree | merges` as plain text separators (`|`): keyboard and screen reader read them as text; active tab only by CSS class (no `aria-current`) |
| 12 | Tree, blob, log, blame views of a hostile repo | Names with markup, huge files, binary files, images, long lines horizontal scroll, README rendering with markup |
| 13 | Merges tab without credential, with credential, peer down | Messages, no raw error text with internal URLs |
| 14 | Fork flow | Fork button states, success redirect to the new repo, failure message for existing name, banned peer, browse-only peer; CSRF failure message |
| 15 | Error pages | `/_remote/unknown/x` (404), banned peer (404), unlisted repo (404), federation down (502 text), `[federation]` absent (503 text, plain text pages not in the site layout) |
| 16 | Account settings nav | Tokens entry present only with federation; active state; dark mode contrast |
| 17 | Admin users page | "Make federation moderator" toggle, badge |
| 18 | Theme and density | Light, dark, system; text and borders on `/_peers` tables, `muted` class contrast, button focus rings |
| 19 | Zoom 200 % and 400 % | No clipping; tables scroll; forms usable |
| 20 | Network tab | Federation pages issue no third-party requests; cookies on `/_api/*` responses: none set (B-015); `Cache-Control` of token pages |

Console and Network checks for every page: no uncaught errors, no mixed content, no CSP violations (record what CSP, if any, is present), no `Set-Cookie` from `/_api/*`.

---

## 6. Coverage table and priorities

### 6.1 Function to existing automated tests to gaps

Paths are under `crates/`. `fed` = `gitquarry-federation/tests`.

| Function | Existing automated tests (file::fn) | Gaps |
|---|---|---|
| Config validation | `fed/config.rs`, `gitquarry-core/tests/service/config.rs::rejects_a_federation_section_with_a_blank_internal_token`, `::rejects_a_module_internal_bind_that_is_not_loopback`, `gitquarry-server/tests/serve/config_check.rs` | blank token and previous in federation toml, secret sources, env precedence |
| Loopback IPC | `gitquarry-wire/tests/protocol/ipc.rs` (3), `gitquarry-core/tests/service/readiness.rs` (module cases), `gitquarry-core/tests/service/internal_token_rotation.rs` (tracker only), `webui_federation_proxy.rs` (many) | 401/409 on every federation route (B-002, B-003), federation-pair rotation, `Set-Cookie` relay, origin and headers of proxied HTML |
| Transport / SSRF | `fed/validate.rs` (8), `fed/peer_outbound.rs` (2 of 4), `fed/peer_transport.rs` (14), `gitquarry-core/tests/peer_guard.rs` (5), `webui_remote_pulls.rs` (2) | full address-class table over HTTP, numeric host forms, mixed A/AAAA, redirect codes 301/302/303/307/308 incl. body resend, rebinding |
| Peer link | `fed/peer_identity.rs`, `fed/peer_git_url.rs`, `fed/domain_peer.rs` (7), `fed/access_peers.rs` (2), `fed/web_peers.rs` (5) | add race, authz at HTTP level for each action, CSRF on `/_peers` for every action beyond the existing one |
| Moderation | `fed/domain_peer.rs` (ban/unban), `fed/domain_fork.rs` (3), `fed/web_api.rs` (6), `webui_federation_proxy.rs` (moderator) | ban effect on browse and index, concurrency |
| Gossip | `fed/gossip_bounds.rs`, `gossip_corroboration_bounds.rs`, `gossip_drain.rs`, `gossip_expiry.rs`, `gossip_ingest.rs`, `gossip_names.rs`, `gossip_sybil.rs`, `fed/gossip.rs` (6), `fed/gossip_integration.rs` (4), `fed/peer_transport.rs` (3 gossip) | announce body validation over HTTP, global probe concurrency across announces |
| Auto-link | `fed/gossip.rs`, `fed/gossip_integration.rs` | promotion race |
| Sister | `fed/sister_bans.rs`, `sister_end.rs`, `sister_index.rs`, `fed/sister.rs` (12), `fed/web_sister.rs` (6), `webui_federation_proxy.rs` (2) | reconcile convergence, hostile empty list, replay, secret rotation |
| Public API | `fed/web_api.rs`, `gitquarry-core/tests/api/internal_api.rs` | HTTP-level visibility matrix, pagination and size |
| Tokens | `fed/access_tokens.rs`, `fed/domain_token.rs`, `fed/web_tokens.rs`, `gitquarry-core/tests/git/git_http.rs` (token cases), `auth_domain_user_delete.rs` (2) | expiry boundary, scope on every route, revocation vs git |
| Peer credentials | `fed/domain_peer_credential.rs`, `fed/access_peer_tokens.rs`, `fed/peer_transport.rs` | none known beyond K-007 |
| PR proxy | `fed/web_api_pulls.rs` (4), `fed/web_remote_pulls.rs` (3), `fed/peer_transport.rs` (1) | merge ceilings, scope across repos, replay |
| Remote browse | `gitquarry-webui/tests/webui_remote_repo.rs`, `gitquarry-core/tests/peer_fetch.rs`, `webui_federation_proxy.rs` (peer segment) | banned peer, traversal in repo, hostile repo content |
| Fork | `fed/domain_fork.rs` (3), `gitquarry-core/tests/api/internal_api.rs::fork_from_remote_rejects_a_namespace_the_acting_user_doesnt_control` | happy path through core, race, mid-failure cleanup, quota, group namespace |
| Index, search, cache | `fed/peer_repos_cache.rs`, `fed/peer_listing.rs`, `fed/peer_outbound.rs::peer_repos_are_fetched_once_for_repeated_views`, `gitquarry-webui/tests/pages/search_web.rs` (peer cases) | hostile metadata rendering |
| Rate limit, bodies | `fed/rate_limit.rs` (6), `fed/web.rs` (3), `fed/web_rate_limit_middleware.rs` (4), `webui_federation_proxy.rs` (2 body caps), `fed/peer_outbound.rs::an_oversized_peer_answer_is_refused` | endless body, slow body timeout, `unknown` key |
| Shutdown | `fed/graceful_shutdown.rs` (3), `gitquarry-wire/tests/protocol/shutdown.rs` | sister reconcile pass in flight during drain |
| Secrets | `fsck_archived_credentials.rs`, `domain_token.rs`, `domain_peer_credential.rs`, `config_check.rs` | log scan with trace, argv scan |
| Web UI pages | `fed/web_peers.rs`, `fed/web_tokens.rs`, `webui_page_chrome.rs` (UNVERIFIED relevance) | accessibility (labels, roles), hostile data on every page |
| CLI | `config_check.rs`, `fsck_archived_credentials.rs` | no federation CLI exists |

### 6.2 Top 15 missing automated tests (prioritised)

Tests live only in a crate's `tests/` and use the public API (real sockets and temp dirs, no mocks, no visibility widening).

| # | Test to write | File (crate) | Covers | Status |
|---|---|---|---|---|
| 1 | Hostile seed: answer with thousands of candidates must not stall bootstrap or the tick (cap and total budget) and startup must bind before seeding finishes | `crates/gitquarry-federation/tests/gossip/gossip_bounds.rs` | F-012, F-013 | done (`gossip_bounds.rs`) |
| 2 | Deleting a peer purges its user credentials and its sister secret; re-adding the same name starts with none | `crates/gitquarry-federation/tests/access/domain_peer_credential.rs` (extend) or `peer_delete.rs` | D-007, D-008, K-005 | done (`peer_identity.rs`) |
| 3 | A synced mirror of a banned or deleted peer never appears in `/_search` | `crates/gitquarry-webui/tests/pages/search_web.rs` (extend) | E-009, O-009, O-010 | done (`search_web.rs`) |
| 4 | Invalid or negative `expires_days` on token create is rejected, not "never"; plus an expiry cap | `crates/gitquarry-federation/tests/web/web_tokens.rs` (extend) | J-005 | done (`web_tokens.rs`) |
| 5 | Anonymous `/_remote/<peer>/<repo>` trigger: bounded (rate limit or only peer-listed repos), no unbounded mirror dirs, fetch has a timeout | `crates/gitquarry-webui/tests/webui_remote_repo.rs` | M-002, M-003, M-008 | done (`webui_remote_repo.rs`, `gitquarry-core/tests/peer_fetch.rs`) |
| 6 | PR-proxy handlers never return core's internal error text (`list`, `detail`, `create`, `comment`, `merge`) | `crates/gitquarry-federation/tests/web/web_api_pulls.rs` (extend) | L-009 | done (`web_api_pulls.rs`) |
| 7 | Existence oracle: token holder gets the same answer for a missing repo and a repo outside the token | `crates/gitquarry-federation/tests/web/web_api_pulls.rs` (extend) | L-007, J-004 | done (`web_api_pulls.rs`, `web_tokens.rs`) |
| 8 | Gossip: announcing an existing name with other URLs must not displace a verified entry; name charset and length validated at report time; table flooding does not evict corroborated entries | `crates/gitquarry-federation/tests/gossip/gossip.rs` (extend) | F-004, F-007, F-008, F-009 | done (`gossip.rs`) |
| 9 | Sister hardening: reason and `banned_by` length caps, per-sister stub cap, local unban survives reconcile (or documented), hostile empty list | `crates/gitquarry-federation/tests/sister/sister.rs` (extend) and `web_sister.rs` | H-014..H-017 | done (`sister_bans.rs`); hostile empty list still open |
| 10 | Rate limiter: key behind a reverse proxy, peer-override lookup not performed per blocked request, `unknown` key | `crates/gitquarry-federation/tests/web/web_rate_limit_middleware.rs` (extend) | P-005, P-007, P-008 | lookups done (`rate_limit_reads.rs`); proxy key covered by `webui_federation_proxy.rs`; `unknown` key open |
| 11 | Every federation route answers 401 without the token and 409 with a wrong wire version | `crates/gitquarry-federation/tests/web/web_auth.rs` | B-002, B-003 | open |
| 12 | `/_api/repos` returns 502 (not `200 []`) when core is down; tokened answers carry `Cache-Control: private, no-store` | `crates/gitquarry-federation/tests/web/web_api.rs` (extend) | I-011, I-012 | done (`web_api.rs`) |
| 13 | Banned peer: browse page 404 and no fetch, no credential lookup, no PR tab; `browse_only` peer cannot use the PR tab with a credential | `crates/gitquarry-webui/tests/webui_remote_repo.rs` and `crates/gitquarry-federation/tests/web/web_remote_pulls.rs` | E-005, E-007, E-010, E-011 | credential and PR tab done (`credential_lookup.rs`, `webui_remote_pulls.rs`); banned-peer browse page open |
| 14 | Git URL host binding for added and gossiped peers (and dash-leading ssh host refused), plus URL userinfo refused | `crates/gitquarry-federation/tests/service/validate.rs` (extend) and `peer_outbound.rs` | C-015, C-016, C-018, R-003 | done (`peer_git_url.rs`, `validate.rs`) |
| 15 | Full outbound policy table: every address class and numeric host form refused before any dial; every redirect code not followed, incl. 307/308 with a body | `crates/gitquarry-federation/tests/peers/peer_outbound.rs` (extend) | C-005, C-006, C-009 | open |

Honourable mentions still open: reconcile convergence after a lost push (H-013), fork happy path and failure cleanup (N-001, N-008), downgrade drops a ban (U-006).

### 6.3 Count of cases by type

Counted from the `Type` column of groups A to U and section 3.7, plus the 18 `FED-RES` cases of section 4 (all `RES`, no type column):

| Type | Cases |
|---|---|
| automated-existing (`AE`) | 145 |
| automated-missing (`AM`) | 83 |
| manual-browser (`MB`) | 16 (plus the 20-row browser checklist of section 5) |
| manual-cli (`MC`) | 9 |
| security (`SEC`) | 94 (12 of them `FED-X`) |
| resilience (`RES`) | 42 (24 in groups B, Q and T, 18 in section 4) |
| Total | 389 |

`RISK` marks what still looks weak; section 8 ranks the original 22 weaknesses with their current status.

---

## 7. Runbook: bring up and tear down the 2-instance lab

Outline of `$LAB/bin/lab.sh` (write it under `$LAB`, run it from anywhere inside the worktree). It starts only what it starts, records pids, and kills only those pids.

```bash
#!/usr/bin/env bash
set -euo pipefail

WT="$(git rev-parse --show-toplevel)"
BIN_DIR="$WT/target/debug"
LAB="$WT/target/lab/fed"
PIDS="$LAB/pids"                                         # one "name pid" line per process we started

export TMPDIR="$WT/target/tmp" XDG_CACHE_HOME="$LAB/cache" XDG_DATA_HOME="$LAB/data"
mkdir -p "$TMPDIR" "$LAB"
unset GITQUARRY_CONFIG GITQUARRY_FEDERATION_CONFIG       # never inherit a real config

write_conf() {   # $1 = letter, $2 = port prefix (1 or 2), $3 = passphrase
  local n=$1 p=$2
  mkdir -p "$LAB/$n/bucket"
  cat >"$LAB/$n/gitquarry.toml" <<EOF
shutdown_grace_secs = 10
[buckets.fed-$n]
driver = "local"
bucket = "$LAB/$n/bucket"
passphrase = "$3"
[federation]
internal_bind = "127.0.0.1:${p}8091"
internal_token = "tok${n}-internal-test"
federation_url = "http://127.0.0.1:${p}8181"
allow_insecure_peers = true
EOF
  cat >"$LAB/$n/gitquarry-federation.toml" <<EOF
driver = "local"
bucket = "$LAB/$n/bucket"
passphrase = "$3"
instance_name = "$n"
listen = "127.0.0.1:${p}8181"
core_internal_url = "http://127.0.0.1:${p}8091/_internal"
internal_token = "tok${n}-internal-test"
own_web_base_url = "http://127.0.0.1:${p}8081"
own_git_base_url = "http://127.0.0.1:${p}8081"
gossip_interval_secs = 5
auto_link_min_age_secs = 10
sister_reconcile_interval_secs = 5
shutdown_grace_secs = 10
allow_insecure_peers = true
EOF
  chmod 600 "$LAB/$n/"*.toml
}

start() {        # $1 = name, rest = env assignments then command
  local name=$1; shift
  ( cd "$LAB" && exec env "$@" ) >"$LAB/$name.log" 2>&1 &
  echo "$name $!" >>"$PIDS"
}

wait_http() {    # $1 = url, up to 60 s
  for _ in $(seq 60); do curl -fsS -o /dev/null "$1" && return 0; sleep 1; done
  echo "timeout waiting for $1"; return 1
}

up() {
  : >"$PIDS"
  write_conf a 1 passa-test-only
  write_conf b 2 passb-test-only
  for n in a b; do
    GITQUARRY_CONFIG="$LAB/$n/gitquarry.toml" "$BIN_DIR/gitquarry" config check || true
  done
  # first run: complete the setup wizard per instance ($LAB/core-L.log names the file with its link), create admin, mod, alice, bob
  start core-a GITQUARRY_CONFIG="$LAB/a/gitquarry.toml" nice -n 10 "$BIN_DIR/gitquarry" --web-bind 127.0.0.1:18081 --ssh-bind 127.0.0.1:18022 --mirrors-dir "$LAB/a/mirrors"
  start core-b GITQUARRY_CONFIG="$LAB/b/gitquarry.toml" nice -n 10 "$BIN_DIR/gitquarry" --web-bind 127.0.0.1:28081 --ssh-bind 127.0.0.1:28022 --mirrors-dir "$LAB/b/mirrors"
  start fed-a  GITQUARRY_FEDERATION_CONFIG="$LAB/a/gitquarry-federation.toml" nice -n 10 "$BIN_DIR/gitquarry-federation"
  start fed-b  GITQUARRY_FEDERATION_CONFIG="$LAB/b/gitquarry-federation.toml" nice -n 10 "$BIN_DIR/gitquarry-federation"
  wait_http http://127.0.0.1:18081/_readyz
  wait_http http://127.0.0.1:28081/_readyz
  curl -fsS http://127.0.0.1:18081/_api/instance && echo   # proves the proxy chain core -> federation
}

smoke() {        # minimal checks; extend with the catalogue
  curl -fsS http://127.0.0.1:18081/_api/instance
  curl -fsS http://127.0.0.1:28081/_api/banned-peers
  test "$(curl -s -o /dev/null -w '%{http_code}' http://127.0.0.1:18181/_api/instance)" = 401   # B-002
}

down() {         # stop only what up() started, by pid, federation before core is NOT required; core first per docs
  [[ -f "$PIDS" ]] || exit 0
  for want in core-a core-b fed-a fed-b; do
    while read -r name pid; do
      [[ "$name" == "$want" ]] || continue
      kill -0 "$pid" 2>/dev/null && kill -TERM "$pid" || true
    done <"$PIDS"
  done
  for _ in $(seq 20); do
    alive=0
    while read -r _ pid; do kill -0 "$pid" 2>/dev/null && alive=1; done <"$PIDS"
    [[ $alive = 0 ]] && break; sleep 1
  done
  while read -r _ pid; do kill -0 "$pid" 2>/dev/null && kill -KILL "$pid" || true; done <"$PIDS"
  echo "stopped; scratch data left at $LAB"
}

case "${1:-}" in up) up;; smoke) smoke;; down) down;; *) echo "usage: $0 up|smoke|down"; exit 2;; esac
```

Notes:

- Teardown prints the scratch path and does not delete it: the owner removes it after looking. It goes with the worktree.
- Add `c` as a third `write_conf c 3 passc-test-only` pair for gossip and sister cases; set `seed_peers` for `b` and `c` to `a`'s web URL before starting. Gossip confirms a name against `instance_name`, and a sister handshake looks the caller up by it, so link each instance under exactly that name.
- `FP` runs the same way (`start fp python3 -I "$LAB/bin/fakepeer.py" --port 19999 --mode ...`) and is stopped by pid by `down`.
- Reset between cases: stop federation, delete only `$LAB/a/bucket/.conf/peers` style objects you created (inside `$LAB`), or recreate the lab. Never touch anything outside `$LAB`.
- Log scan after a run: `grep -R -n -E 'tok[abc]-internal|pass[abc]-test|token_[0-9a-f]{40}|gqpat_' "$LAB"/*.log` must print nothing (R-003).
- Build before the first run as in 1.3; the binaries are `target/debug/gitquarry` and `target/debug/gitquarry-federation`.

---

## 8. Ranked list of suspected weaknesses (found by reading the code)

Severity is a first estimate to start the fixing from. Each item names the cases that prove or disprove it. The ranks are the original ones; the status column says what the code does at `c07c2b96`. Nothing here was verified by running the lab.

| Rank | Weakness | Why (code) | Cases | Status |
|---|---|---|---|---|
| 1 | Credentials and sister secrets are bound to a peer NAME, not to its URL or identity, and are not purged when a peer is deleted | `domain::peer::delete` removes only the peer object; `.conf/peer-tokens/<uid>/<name>.json` stays; a re-added or auto-linked peer with the same name receives users' secrets in `post_comment`; no identity (key, instance id) is pinned in `verify_instance` | D-007, D-008, K-005, C-023, H-022 | Fixed (purge and link binding). Open: no identity is pinned (C-023) |
| 2 | Hostile or slow gossip seed can stall federation startup and the tick, and force unbounded outbound probing | `bootstrap_seeds` runs before `run_server` binds; `announce_once` verifies every returned candidate sequentially with no count cap (the inbound path caps at 64); 10 s per dial | F-012, F-013, F-006, F-016 | Fixed. Open: no global cap on announce probes (F-006) |
| 3 | Candidate `git_base_url` is never probed, and is used by core for `git fetch` and fork; auto-link or sister stubs accept it with scheme-only validation; ssh hosts are not pinned and a dash-leading host is not rejected by this code | `verify_instance` dials only the web URL; `validate_url` checks prefix and whitespace; `peer_guard` pins only non-ssh | C-014, C-015, C-016, G-009 | Fixed |
| 4 | Anonymous `/_remote/<peer>/<repo>` triggers outbound `git fetch` (no auth, no rate limit, no timeout or size cap visible) and creates mirror directories, holding a per-repo lock that search also takes | `handler_remote_repo` has no login gate; `open_remote_mirror_at` fetches on every call; `fetch_remote_url` passes only guard args | M-002, M-003, M-007, M-008, N-009 | Fixed. Open: fork quota, ref and tree bounds |
| 5 | Data of banned, deleted or privatised peer repos stays searchable | `list_synced_peer_repos` walks `_remote/*` on disk without consulting peer status; mirrors only age out via GC | E-009, O-009, O-010, M-005 | Fixed for search; files stay on disk until GC |
| 6 | Token `expires_days` that does not parse silently creates a never-expiring token; no lifetime cap | `.parse::<u32>().ok()` then `.flatten()` in `create_token` | J-005 | Fixed |
| 7 | Compromised or malicious sister can ban every linked peer, create unbounded stub peers, push unbounded reason text, and its bans cannot be overridden locally (reconcile re-applies) | `apply_ban_event` validates name and git URL only; reason, `banned_by`, count unbounded; reconcile re-bans | H-014, H-015, H-016, H-017 | Fixed (caps, sticky unban) |
| 8 | Gossip table entries can be hijacked by name and flooded to evict corroborated candidates; names are not validated at report time and are unbounded in length | `GossipTable::report` overwrites URLs for an existing name; 500 cap evicts by `last_seen`; only emptiness checked | F-004, F-007, F-008, F-009, G-010 | Fixed |
| 9 | Error text from core leaks to anonymous or token callers in the PR API; repo existence oracles | `json_error(BAD_GATEWAY, &e.to_string())` in list, detail, create, comment, merge; `authorize` resolves the name before checking the token scope; `uid-for-name` ignores visibility and is used by token creation | L-009, L-007, J-004 | Fixed |
| 10 | Rate limiter: one shared bucket behind a reverse proxy, per-request O(peers) S3 reads before counting, IPv6 rotation, `unknown` key; `rate_limit_override` has no setter | `client_ip` takes the proxy-forwarded address from core's `addr.ip()` only; `peer_override_for_ip` runs `list_all_peers` first | P-005, P-006, P-007, P-008, D-018 | Fixed; behind a proxy it needs `trust_forwarded_for` |
| 11 | A BrowseOnly peer's PR tab still sends the user's credential; credential lookup ignores `banned` and `access_level` | core `merges` branch checks neither; `handler_credential_lookup` checks transport only | E-010, E-011 | Fixed |
| 12 | Delete of a banned peer erases the ban (and the public ban list entry), then re-add is allowed | `domain::peer::delete` is unconditional | D-010 | Fixed |
| 13 | `/_api/repos` reports `200 []` when core is down; failures cached as empty for 60 s; list parse failure hides all of a peer's repos | `unwrap_or_default()` in `visible_repos` and `fetch_repos` callers; `PeerReposCache::put` stores failures | I-012, O-004, P-018 | Core-down and retry fixed. Open: one malformed entry still hides a peer's whole list (P-018) |
| 14 | Federation `listen` and `own_*_base_url` unvalidated: the whole router is guarded only by one shared token over plain HTTP, and a non-loopback bind is accepted | `Config::load_from` validates only seeds; core has `require_loopback` for its side | A-012, A-016 | Fixed |
| 15 | No cache headers: tokened `/_api/repos` answers lack `Cache-Control: private, no-store`/`Vary`; the one-time token page lacks `no-store`; secrets input is a plain text field | `json_response` sets only content type; `render_page` is a bare fragment | I-010, I-011, R-010, section 5 row 8 | Fixed |
| 16 | Peer data volume and shape not bounded or validated (repo count, name charset, description length), fed into the index, search, fork description | `fetch_repos` caps bytes only | O-005, N-010 | Names, descriptions and topics bounded. Open: repo count |
| 17 | Downgrade drops fields written by a newer binary (bans disappear when an old binary rewrites a peer) | CAS put of the old struct without `banned` | U-006 | Open |
| 18 | No signing or nonce on instance-to-instance bearer secrets; sister secrets never expire or rotate; peer-to-peer has no version negotiation | design | X-004, U-004 | Open (sister status can now be ended) |
| 19 | Peer URLs may carry userinfo, which would then appear in logs, banners and the page | `validate_url` accepts `https://user:pass@host`; errors embed the URL | R-003, R-004, C-018 | Fixed |
| 20 | Fork leaves an empty repo if seeding fails; no size or quota limit on forks | `seed_from_remote` creates the destination before copying | N-008, N-009 | Open |
| 21 | Token `last_used_at` is a bucket write per authorised request | `touch_token_last_used` | J-018 | Open |
| 22 | Federation HTML pages and relayed headers: unclear wrapping by core's layout and security headers; any header federation sets passes through core | proxy strips only hop-by-hop headers | B-015, B-016 | Pages are now framed by core. Header relay unchanged (B-015) |

### How to start executing

1. Build (see 1.3), bring the lab up (section 7), run `smoke`.
2. Run the ranked weaknesses that are still open first, in order, each as: reproduce by hand with the listed cases, then write an automated test, then fix, then rerun the case. Then confirm the fixed ones by hand.
3. Then run groups C, E, F, H, I, L and P in the strict pass where possible, then the remaining groups, then the browser checklist.
4. Record each result next to its ID (pass, fail with evidence, `UNVERIFIED` resolved to a fact) so this file becomes the execution log.
