# GitQuarry

A self-hosted git forge whose only storage is an object bucket. One binary serves `ssh://`, git smart-HTTP and a web UI over the same S3-compatible bucket, with no database, and everything it uploads is encrypted.

[![ci](https://github.com/yerasuu/GitQuarry/actions/workflows/ci.yml/badge.svg)](https://github.com/yerasuu/GitQuarry/actions/workflows/ci.yml)
[![release](https://img.shields.io/github/v/release/yerasuu/GitQuarry)](https://github.com/yerasuu/GitQuarry/releases)
[![Docker Hub pulls](https://img.shields.io/docker/pulls/yerasuu/gitquarry)](https://hub.docker.com/r/yerasuu/gitquarry)
[![Docker Hub tag](https://img.shields.io/docker/v/yerasuu/gitquarry?sort=semver&label=docker)](https://hub.docker.com/r/yerasuu/gitquarry/tags)
[![licence](https://img.shields.io/badge/licence-AGPL--3.0--or--later-blue)](LICENSE)

> **Pre-1.0, use with care.** Formats and flags can change between `0.y` releases (see [CHANGELOG.md](CHANGELOG.md)). Encryption and backups exist, but nothing is promised to stay stable until 1.0.

## What it is

- **Git on object storage.** Repos live under the bucket's `repos/` prefix on S3, Cloudflare R2 or a local directory. Real `git upload-pack` and `receive-pack` serve clones and pushes; concurrent pushes are resolved with compare-and-swap on the refs object.
- **Encrypted at rest, no opt-out.** The storage provider sees object names and nothing else.
- **A forge, not just a remote.** Web UI, merge requests with reviews, groups and permissions, passkeys and TOTP, external mirrors, webhooks, releases, Git LFS.
- **Built for automation.** A versioned HTTP API with an OpenAPI document, scoped tokens, dry runs and idempotent writes, plus the `gq` command-line client.
- **Optional modules** (tracker, package registry, federation) run as separate processes, only when configured.

The complete list is in [docs/features.md](docs/features.md).

## Screenshots

![Repository page: description, rendered README, languages and community panel](docs/img/repo-summary.jpg)

![Merge request: branches, merge strategy, commit list and syntax-highlighted unified diff](docs/img/merge-request.jpg)

![Merge request discussion: reviews and comments under the diff](docs/img/merge-request-discussion.jpg)

## Quick start

### Docker

The image is `yerasuu/gitquarry` on Docker Hub. Run it with the compose file in `deploy/`.

```bash
# 1. gitquarry.toml at the project root (the minimal config is below)
# 2. the config must be readable by the image's uid 10001, and only by it
sudo chown 10001:10001 gitquarry.toml && sudo chmod 600 gitquarry.toml
# 3. the release to run: required, there is no implicit "latest"
echo GITQUARRY_VERSION=0.7.0 > deploy/.env
docker compose -f deploy/docker-compose.yml up -d gitquarry
```

A minimal `gitquarry.toml` (every key is in [docs/configuration.md](docs/configuration.md)):

```toml
allow_push_create = true   # let an ssh push create an unknown repo, private

[buckets.myrepo]
driver = "s3"              # s3 | r2 | local
bucket = "myrepo"
region = "eu-west-1"
endpoint_url = "https://s3.example.com"
access_key_id = "..."
secret_access_key = "..."
path_style = true
passphrase = "..."         # mandatory: encrypts everything uploaded
```

- Ports: `8080` is the web UI and smart-HTTP (the compose file publishes it on `127.0.0.1` only, for a reverse proxy), `2222` is SSH.
- Config files are mounted read-only from `GITQUARRY_CONFIG_DIR` (the project root by default; the file stays on the host, never in the image). The image runs as uid/gid 10001, never root; the named volumes (`gitquarry-spool`, `gitquarry-mirrors`) are created with that owner. Volumes written as root by an image before 0.7.0 need a one-shot `chown`, described in [docs/docker.md](docs/docker.md).
- Never `docker compose down -v` a real deployment: the spool volume holds writes not yet in S3.
- Federation is opt-in: set `COMPOSE_PROFILES=federation` in `deploy/.env` and add `gitquarry-federation.toml`. The tracker and the registry start with a plain `up -d` once their config files exist.
- Behind HTTPS, sign in through the HTTPS address. Over plain `http://<ip>:8080` the login fails with "invalid or expired CSRF token", because every cookie carries `Secure`.

More: volumes, shutdown timing, modules and blue/green in [docs/docker.md](docs/docker.md); Raspberry Pi in [docs/deploy-raspberry-pi.md](docs/deploy-raspberry-pi.md).

### From source

Needs Rust 1.98+, network access to crates.io (or a release's vendor archive, see [rebuilding a release](docs/release-signing.md#rebuilding-a-release)), and `git`, `ssh-keygen` and `gpg` on `PATH` at runtime. The server and its modules build and run on Linux only; the `gq` client also builds on macOS and Windows.

```bash
cargo build --release -p gitquarry && ./target/release/gitquarry --bucket mybucket
```

With no config file anywhere in the resolution order, the first run serves a setup wizard at `/_setup`, reachable only through a one-time link that changes at every start. The server writes it to a file only its own user can read, and the log says where; see [First run](docs/operations.md#first-run-setup-wizard). Keep that first boot off the public network.

The web UI is optional. To serve only git, the API and the optional modules, write the config yourself with `[web] enabled = false`, then:

```bash
gitquarry init                  # creates the bucket's data key
gitquarry admin create alice --pubkey-file ~/.ssh/id_ed25519.pub   # asks for the password
gitquarry token create --user alice --label setup --permission admin_users:write --out setup.token   # an API token, in a 0600 file
```

What stays on, what goes and how to create the first repo is in [docs/operations.md](docs/operations.md#running-without-the-web-ui).

### Clone and push

```bash
git clone ssh://git@host:2222/team/project
git clone https://host/team/project
git push origin main        # over ssh and with allow_push_create, an unknown repo is created
```

SSH keys of the post-quantum hybrid type of OpenSSH 10.6 (`ssh-keygen -t mldsa44-ed25519`) work too. The server has a host key of that type next to its Ed25519 one: see [docs/post-quantum.md](docs/post-quantum.md#ssh-1).

## Architecture

```mermaid
flowchart LR
    git["git client"] -->|"ssh :2222"| core
    git -->|"smart-HTTP :8080"| core
    browser["browser"] -->|"web UI :8080"| core
    agent["gq / scripts / agents"] -->|"/_api/v1"| core
    subgraph server["gitquarry"]
        core["core: ssh, smart-HTTP, API, web UI"]
    end
    core -->|"loopback"| mods["optional modules: tracker, artifacts, federation"]
    core -->|"sealed objects"| bucket[("S3, R2 or local bucket")]
    core -.->|"mirrors"| forge["GitHub, GitLab, Codeberg"]
```

Every object is sealed with XChaCha20Poly1305 before it is uploaded, with the object's S3 key as associated data, so an object moved to another key fails to open. The key comes from the mandatory `passphrase` through Argon2id with a random per-bucket salt. A wrong passphrase fails once at startup, and a decrypt failure is a hard error, never a fallback to plaintext. Storage is [`s3db`](https://git.yerasuu.com/yerasuu/s3db), a separate project published on crates.io; git packs, LFS objects and release files are stored directly rather than through `s3db`, and refs are updated with compare-and-swap. Details in [docs/architecture.md](docs/architecture.md) and [docs/post-quantum.md](docs/post-quantum.md).

## Capabilities and limits

| Does | Deliberately does not |
|---|---|
| Serves `ssh://` (public key) and git smart-HTTP (token), with one per-repo permission model | Serve `git://`, or ship a remote helper that talks to the bucket directly |
| Stores everything in one bucket: S3, R2 or a local directory | Use a database or any state outside the bucket and its local write spool |
| Seals every object before upload; encryption is mandatory | Offer an unencrypted mode, or fall back to plaintext on a failed decrypt |
| Serves one bucket per server process (several can be declared and picked with `--bucket`); blue/green deploys are in [docs/deploy-bluegreen.md](docs/deploy-bluegreen.md) | Share one mirrors directory between servers: it is locked, and a second server pointed at it refuses to start |
| Hosts SHA-1 and SHA-256 repos | Push or fetch between a SHA-1 and a SHA-256 repo, or mirror a SHA-256 repo to a host that only accepts SHA-1 |
| Mirrors to, from, or both ways with GitHub, GitLab and Gitea or Forgejo (Codeberg), including merge requests and releases ([docs/mirror-releases.md](docs/mirror-releases.md)) | Copy release files to or from GitLab, whose releases hold links |
| Federates with other instances over `https://` (optional module) | Talk to `http://` peers |
| Offers `unlisted` repos, left out of index, search, profiles and federation | Treat `unlisted` as a secret: anyone with the URL can read and clone it |
| Serves a server-rendered UI in English and Spanish | Require JavaScript: it is progressive enhancement only |

What it is not: a CI/CD system (parked on `feature/cicd`), a hosted service, or a multi-tenant SaaS.

## For AI agents and automation

- HTTP API at `/_api/v1`, addressed by repo `uid`; `GET /_api/v1` lists every route and `GET /_api/v1/openapi.json` is the OpenAPI 3.1 document, with the scope and repo permission each operation needs.
- API tokens carry permissions per resource (`contents:read`, `merge:write`, `issues:write` and so on) over chosen repositories, groups or your personal space; mint them at `/_account/pat`.
- Every write takes `?dry_run=true`, an `Idempotency-Key` header (the first answer is replayed) and, where it applies, `If-Match` for optimistic concurrency. Batch reads fetch several resources in one request.
- Errors carry one of 24 stable codes, a fixed HTTP status and a hint; lists are paged and rate limits are advertised in `RateLimit-*` headers.
- `gq` is the command-line client: `--json` on every command, no prompts unless stdin is a terminal, stable exit codes. Build it with `cargo build --release -p gitquarry-cli`; it is not in the server image.
- `gq mcp` is an MCP server over stdio with tools for code, merge requests and issues, for AI clients, read-only unless `--allow-write`; see [docs/cli.md](docs/cli.md#mcp-server-gq-mcp).
- Reference: [docs/api.md](docs/api.md), [docs/cli.md](docs/cli.md), [docs/webhooks.md](docs/webhooks.md).

## Optional modules

Each module is its own binary, in the same image, talking to core over loopback. It runs only if you start it and configure its section.

| Module | Binary | Enabled by | Does |
|---|---|---|---|
| Tracker | `gitquarry-tracker` | `[tracker]` | Issues, boards and milestones behind the repo pages. See [docs/tracker-concept.md](docs/tracker-concept.md) |
| Artifacts | `gitquarry-artifacts` | `[artifacts]` | Raw files and an npm registry at `/_packages/<namespace>/...`, per-owner quotas. See [docs/artifacts-concept.md](docs/artifacts-concept.md) |
| Federation | `gitquarry-federation` | `[federation]` | Peer discovery, browsing and forking across instances. See [docs/federation-concept.md](docs/federation-concept.md) |

Core, tracker and artifacts must run the same release.

## Operations

- Running, flags, health endpoints (`/_healthz`, `/_readyz`, `/_metrics`): [docs/operations.md](docs/operations.md).
- Upgrades and compatibility: [docs/operations.md](docs/operations.md#upgrades-and-compatibility) and [docs/release-compat.md](docs/release-compat.md). Read the Breaking section of [CHANGELOG.md](CHANGELOG.md) before every upgrade; 0.7.0 needs a stop-the-world upgrade from 0.6.1.
- Backups: a scheduled bucket replica plus config snapshots, and the `gitquarry backup` command; see [docs/configuration.md](docs/configuration.md) and [docs/operations.md](docs/operations.md).
- Secret rotation: [docs/secret-rotation.md](docs/secret-rotation.md).
- Blue/green deploy without downtime: [docs/deploy-bluegreen.md](docs/deploy-bluegreen.md) and [docs/self-update-concept.md](docs/self-update-concept.md).

## Documentation

| File | Contents |
|---|---|
| [docs/features.md](docs/features.md) | The full feature list |
| [docs/configuration.md](docs/configuration.md) | Every `gitquarry.toml` key, external mirror and webhook settings |
| [docs/docker.md](docs/docker.md) | Docker: volumes, permissions, shutdown, modules, blue/green |
| [docs/operations.md](docs/operations.md) | Running, health endpoints, upgrades and compatibility, setup wizard |
| [docs/api.md](docs/api.md) | Tokens, `/_api/v1` resources, search, commits, batch, errors, rate limits |
| [docs/cli.md](docs/cli.md) | The `gq` client |
| [docs/webhooks.md](docs/webhooks.md) | Webhook settings and deliveries |
| [docs/object-format.md](docs/object-format.md) | SHA-1 and SHA-256 repos, TLS |
| [docs/architecture.md](docs/architecture.md) | Crates and branches |
| [docs/post-quantum.md](docs/post-quantum.md) | Post-quantum threat model |
| [docs/outbound-git-tls.md](docs/outbound-git-tls.md) | Outbound git and TLS key exchange |
| [docs/secret-rotation.md](docs/secret-rotation.md) | Rotating passphrase, tokens and keys |
| [docs/release-compat.md](docs/release-compat.md) | Rolling updates: expand and contract |
| [docs/release-signing.md](docs/release-signing.md) | Release signing and provenance |
| [docs/deploy-bluegreen.md](docs/deploy-bluegreen.md) | Blue/green deploy |
| [docs/deploy-runner.md](docs/deploy-runner.md) | The runner that starts a deploy: users, restricted key, secrets, rotation |
| [docs/self-update-concept.md](docs/self-update-concept.md) | Self-update without downtime |
| [docs/deploy-raspberry-pi.md](docs/deploy-raspberry-pi.md) | Running the Docker Hub image on a Raspberry Pi |
| [docs/tracker-concept.md](docs/tracker-concept.md), [docs/tracker-binary-split-concept.md](docs/tracker-binary-split-concept.md) | Tracker design |
| [docs/artifacts-concept.md](docs/artifacts-concept.md) | Package registry design |
| [docs/federation-concept.md](docs/federation-concept.md), [docs/federation-binary-split-concept.md](docs/federation-binary-split-concept.md) | Federation design (in Spanish) |
| [docs/mirror-releases.md](docs/mirror-releases.md), [docs/external-mirror-concept.md](docs/external-mirror-concept.md), [docs/publish-mirror-inbound-concept.md](docs/publish-mirror-inbound-concept.md) | External mirror design |
| [docs/webhooks-concept.md](docs/webhooks-concept.md) | Webhook design |
| [CHANGELOG.md](CHANGELOG.md), [tag-changelog/](tag-changelog/) | Release notes; the running version's are served at `/_changelog` |

## Roadmap

Planned, without dates: a tracker API and CLI, and repo management at scale. CI/CD is parked on the `feature/cicd` branch.

## Contributing

One Cargo workspace, one version for every crate. The main crates:

| Crate | Role |
|---|---|
| `gitquarry-server` | The shipped `gitquarry` binary: CLI, setup wizard, wiring |
| `gitquarry-core` | ssh, smart-HTTP, API, repo/user/group domain layer, git browsing, storage, crypto, auth |
| `gitquarry-domain` | Operator maintenance commands |
| `gitquarry-webui` | Browsing and management UI, login, settings, search |
| `gitquarry-wire` | Shared wire types |
| `gitquarry-mirror-external` | External mirror sync engine |
| `gitquarry-tracker`, `gitquarry-artifacts`, `gitquarry-federation` | The optional modules |
| `gitquarry-cli` | The `gq` client |

All 15 crates are listed in [docs/architecture.md](docs/architecture.md). Rules, in full in [CLAUDE.md](CLAUDE.md):

- Tests live in each crate's `tests/` and use the public API only: no inline `mod tests`, no visibility widened for a test.
- Commits are signed, one line, imperative, Conventional Commits, one logical change each. No body.
- Before pushing: `cargo fmt` (`max_width = 120`), `cargo clippy --workspace --all-targets --all-features -- -D warnings`, `scripts/check-practices.sh`.
- Versions follow SemVer as it reads below 1.0, derived from the commits; the rules, `tag-changelog/` and `CHANGELOG.md` flow are in CLAUDE.md.

## Security

Report vulnerabilities privately through GitHub (**Security** tab, **Report a vulnerability**), not in a public issue. The policy is in [SECURITY.md](SECURITY.md). Rotation procedures are in [docs/secret-rotation.md](docs/secret-rotation.md).

## Licence

[AGPL-3.0-or-later](LICENSE).
