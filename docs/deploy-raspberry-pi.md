# Deploying on a Raspberry Pi from Docker Hub

The release workflow (`.github/workflows/release.yml`) publishes a multi-arch
image (`linux/amd64`, `linux/arm64`) to the public Docker Hub repository
`yerasuu/gitquarry` for every `vX.Y.Z` tag. The GitHub release of the tag
carries the two small files a Pi needs besides the image
(`docker-compose.hub.yml`, `hub.env.example`), the
`gitquarry-X.Y.Z-<target>.tar.gz` server binaries, one SBOM per image platform
and `SHA256SUMS` over all of them. The `gq` client's files and their
`gq-SHA256SUMS` are added by another workflow (see [the client](cli.md)).

The image ships no configuration. You write `gitquarry.toml` (and the module
files, if you run the modules) and mount it, exactly as with
`deploy/docker-compose.yml`; nothing is configured through the compose file's
variables.

## One-time setup (owner)

1. Docker Hub: create the repository `yerasuu/gitquarry` as **Public** before
   the first release, and fill in its description. Free accounts allow
   unlimited public repositories.
2. Docker Hub, Account settings, Personal access tokens: create a token with
   **Read & Write** scope.
3. GitHub, repository Settings, Environments: create the environment
   `docker` and add to it the secrets `DOCKERHUB_USERNAME` (the Docker Hub
   user) and `DOCKERHUB_TOKEN` (the token), and the environment variable
   `DOCKERHUB_IMAGE` set to the lowercase `yerasuu/gitquarry`. Only the
   publishing jobs (`preflight`, `image`, `merge`, `latest`) declare
   `environment: docker`; every other job, and the whole of a dry run, declares
   none and cannot read those values.
4. Restrict who may publish: in the `docker` environment set "Deployment
   branches and tags" to the tag pattern `v*`, and add a tag ruleset so only
   you can push `v*` tags. Required reviewers on the environment work too, but
   each of the four publishing jobs then waits for its own approval.
5. Before the first tag, run the workflow by hand (Actions, release, "Run
   workflow"): that dry run builds both images, smoke-tests them and builds
   the binaries, with no login and no push. Do the same with gq-release.

## Requirements

- A 64-bit OS (`uname -m` prints `aarch64`; `armv7l` is a 32-bit userland and
  has no image). Raspberry Pi OS 64-bit (Debian bookworm or later).
- Docker Engine with the compose plugin (`docker compose version`).
- RAM: the server is light, but with 2 GB add swap; a first pack of a large
  repository is the peak.
- Put the Docker data root (or at least the `gitquarry-spool` and
  `gitquarry-mirrors` volumes) on an SSD, not the SD card: the spool and the
  mirrors are written on every push.
- Working time sync, see [Clock](#clock).

## First run

The image comes from Docker Hub; a public repository needs no login to pull.
Anonymous pulls are rate limited per source IP on Docker Hub; check Docker
Hub's current limits, and `docker login` with a free account on the Pi if you
hit them.

In an empty directory on the Pi, fetch the two files of the release you want,
either from the release page of the tag or from the repository at that tag:

```sh
V=0.7.0
curl -fsSLO "https://github.com/yerasuu/GitQuarry/releases/download/v$V/docker-compose.hub.yml"
curl -fsSLO "https://github.com/yerasuu/GitQuarry/releases/download/v$V/hub.env.example"
curl -fsSLO "https://github.com/yerasuu/GitQuarry/releases/download/v$V/SHA256SUMS"
sha256sum -c SHA256SUMS --ignore-missing
# or: curl -fsSLO "https://raw.githubusercontent.com/yerasuu/GitQuarry/v$V/deploy/docker-compose.hub.yml"
cp hub.env.example .env          # set GITQUARRY_VERSION=0.7.0 in it
```

Then write `gitquarry.toml` next to it (bucket, passphrase, ...;
`deploy/gitquarry.minio-test.toml.example` in the repository is a minimal
start), owned by the image's user:

```sh
sudo chown 10001:10001 gitquarry.toml && sudo chmod 0600 gitquarry.toml
docker compose -f docker-compose.hub.yml pull gitquarry
docker compose -f docker-compose.hub.yml up -d gitquarry
```

On a bucket with no user yet this opens the setup wizard, reachable only
through a one-time link kept in a file inside the container:

```sh
docker compose -f docker-compose.hub.yml exec gitquarry cat /var/cache/gitquarry/gitquarry/setup-link-8080
```

Port 8080 is published on the Pi's loopback only, so open it through a tunnel
(`ssh -L 8080:127.0.0.1:8080 <pi>`) with `localhost:8080` in place of
`0.0.0.0:8080`. More in [Docker](docker.md#first-run).

`GITQUARRY_VERSION` is required: there is no implicit `latest` for a server
that owns data. `GITQUARRY_VERSION=0.7.0@sha256:<digest>` pins the exact image
too (the digest from [Verify what you pulled](#verify-what-you-pulled)).
`GITQUARRY_IMAGE` defaults to `yerasuu/gitquarry`.

Plain `up -d` also starts the tracker and the artifacts registry, as
`docker-compose.yml` does: create `gitquarry-tracker.toml` and
`gitquarry-artifacts.toml` first, with the same ownership and mode (a missing
bind source becomes a directory). Volumes written as root by an image before
0.7.0 need `chown -R 10001:10001` once; a fresh named volume is already owned
by 10001. Web is published on `127.0.0.1:8080` only; put a reverse proxy on
the Pi in front of it. ssh is published on `2222`.

The compose file has an opt-in hardening block (no new privileges, no
capabilities, a pids limit) that changes nothing the server does; its
`read_only` part is marked "test before enabling", see the comments there.

## Verify what you pulled

The image digest is what the release attests, not the tag:

```sh
docker buildx imagetools inspect yerasuu/gitquarry:0.7.0   # Digest: sha256:<index>, then one per platform
gh attestation verify oci://docker.io/yerasuu/gitquarry@sha256:<index digest> --repo yerasuu/GitQuarry
sha256sum -c SHA256SUMS --ignore-missing                     # tarballs, SBOMs, compose and env files
gh attestation verify gitquarry-0.7.0-aarch64-unknown-linux-gnu.tar.gz --repo yerasuu/GitQuarry
```

The build provenance is attested against the multi-arch index digest. Each
platform image also has an SPDX SBOM, attested against that platform's digest
(the `linux/arm64` line of `imagetools inspect`) and attached to the release
as `gitquarry-0.7.0-linux-arm64.sbom.spdx.json`:

```sh
gh attestation verify oci://docker.io/yerasuu/gitquarry@sha256:<arm64 digest> --repo yerasuu/GitQuarry \
  --predicate-type https://spdx.dev/Document/v2.3
gh release download v0.7.0 --repo yerasuu/GitQuarry --pattern '*.sbom.spdx.json'
```

The attestations prove the artifact was built by this repo's workflow from the
tag. They are stored on GitHub, not in Docker Hub (`push-to-registry: false`);
the `oci://docker.io/...@sha256:...` form of `gh attestation verify` is the
documented shape but has not been run against this repository yet, and `gh`
must be logged in. They do not replace the signed tag: the blue/green flow
still checks the `vX.Y.Z` tag signature against `deploy/release-signers` (see
[release-signing.md](release-signing.md)). Check the signed tag, then trust the
digest the release records.

## Upgrade and rollback

Set the new `GITQUARRY_VERSION` in `.env`, then:

```sh
docker compose -f docker-compose.hub.yml pull
docker compose -f docker-compose.hub.yml up -d --force-recreate
```

Take the release's `docker-compose.hub.yml` too if it changed (its notes say
so). `--force-recreate` also restarts the modules, which stay attached to the
old core's network namespace otherwise. Read the release's `tag-changelog`
first: a `compat: stop-the-world` release means stopping the old version
before the new one runs (the compose `up -d` of a new version does exactly
that), and a data migration may not be reversible. Rollback is the same with
the previous version, unless the notes say the bucket was migrated past it.
`stop_grace_period` is 150 s: let a drain finish.

Blue/green (`scripts/deploy/deploy.sh`) installs a release from
`gitquarry-image.tar` in the verified release directory, loaded as
`gitquarry:X.Y.Z`. To feed it from Docker Hub, pull `yerasuu/gitquarry@sha256:<verified digest>`,
tag it `gitquarry:X.Y.Z` (`docker tag`) and
`docker save -o gitquarry-image.tar gitquarry:X.Y.Z` as the `FETCH` step; the tag signature check is unchanged.

## Boot order and credentials

`restart: unless-stopped` starts the container as soon as Docker is up. If
the storage credentials come from a provider that needs a local endpoint or a
mounted path (a container credentials endpoint, a `file:` secret on a mount),
that endpoint must be ready before gitquarry starts, or the passphrase/bucket
check fails at boot and the container loops. Start the credential provider as
a compose service and gate gitquarry on it:

```yaml
depends_on:
  creds:
    condition: service_healthy
```

Core's `/_readyz` stays 503 until the bucket opens, so a restart loop is
visible as `unhealthy` in `docker ps`. For a file on a mount, make the Docker
service wait for the mount (`RequiresMountsFor=` in a drop-in for
`docker.service`).

## Clock

API tokens and the HMAC window depend on the time. A Pi has no RTC and boots
with a stale clock until NTP syncs. Keep `systemd-timesyncd` (or chrony)
enabled, check `timedatectl` says `System clock synchronized: yes`, and
start Docker after `time-sync.target` (drop-in for `docker.service`:
`After=time-sync.target` and `Wants=time-sync.target`).

## Release pipeline

`.github/workflows/release.yml`, on a `vX.Y.Z` tag push. A `workflow_dispatch`
run is a dry run: it runs `verify`, `vendor`, `image-dry-run`, `binaries` and
`reproducible` only, with no environment, no secret and no push. It releases
the server; `gq` is [released apart](#the-gq-pipeline).

| Job | Runs on | What it protects |
|---|---|---|
| `verify` | amd64 | The tag equals `[workspace.package] version` and has `tag-changelog/vX.Y.Z.md`; a dispatch is never a publish, even on a tag. |
| `vendor` | amd64, in the `binaries` image | Writes every dependency source once (`scripts/vendor.sh`); all the builds below run offline from it, and the release publishes it. |
| `preflight` | amd64, env `docker` | Fails in seconds, naming what is missing, if a secret or `DOCKERHUB_IMAGE` is unset or malformed. |
| `image` / `image-dry-run` | native amd64 and arm64 | One build definition (`.github/actions/build-image`). Publish: login, push by digest, no tag. Dry run: no login, loaded locally, then `scripts/smoke-image.sh`. |
| `merge` | amd64, env `docker` | Creates `X.Y.Z` only, checks it holds exactly amd64 and arm64, attests build provenance for the index digest. |
| `smoke` | native amd64 and arm64 | Anonymous pull of that digest (proves the repository is public) and `scripts/smoke-image.sh`: platform, user 10001, entrypoint, HEALTHCHECK, all four binaries report the version, `healthcheck --help`, git (`%(signature:grade)` support), ssh-keygen and gpg run as 10001, no `gitquarry.toml` in the image, binaries hardened. No bucket or config needed. |
| `latest` | amd64, env `docker` | Moves `latest` (stable tags only) to the tested digest, only after both smoke jobs passed. |
| `sbom` | amd64 | SPDX SBOM per platform image (syft via `anchore/sbom-action`), attested on GitHub against the platform digest, attached to the release. |
| `scan` | amd64 | Grype (`anchore/scan-action`) over each SBOM, SARIF to the Security tab. Informational only: never fails and nothing waits for it. |
| `binaries` | native, in the Dockerfile's builder image | Tarballs linked against bookworm's glibc, hardened and checked. |
| `reproducible` | native, in the Dockerfile's builder image | Builds the Linux binaries again and fails on a sha256 different from the tarballs'. `latest` and the GitHub release wait for it. |
| `release` | amd64 | Waits for `smoke`, `sbom`, `binaries` and `reproducible`; `SHA256SUMS` over its assets, provenance attestation for each, then adds them to the GitHub release of the tag (`scripts/ensure-release.sh` creates it, with the CHANGELOG section as body, if it isn't there). |

A failed smoke test leaves `X.Y.Z` published on Docker Hub, but `latest` stays
where it was and the server's files don't reach the GitHub release (which may
exist with `gq`'s alone): fix forward with a new patch version,
and don't deploy that `X.Y.Z`. A failure after the smoke test (SBOM, release)
can be retried with "Re-run failed jobs"; the published digest doesn't change.

Every action is pinned by commit SHA with its version in a comment;
Dependabot (`.github/dependabot.yml`) proposes one grouped update a week for
the actions and one for the Dockerfile's base images, digest and tag together.
CI installs the `rust-version` of `Cargo.toml`, and the `vendor` jobs and the
Linux `binaries` and `reproducible` jobs run in the builder image `deploy/Dockerfile` pins, so
a Dependabot digest update needs nothing else. A Rust version bump also has to
move `rust-version` and the README: `scripts/check-toolchain.sh` fails CI and
the release until they agree. `ci.yml`
also runs `cargo audit` (accepted advisories in `.cargo/audit.toml`) on every
pull request and push.

### The `gq` pipeline

`.github/workflows/gq-release.yml` runs on the same tag and shares nothing with
the above at run time: a failure in either leaves the other publishing. Its
`workflow_dispatch` is a dry run without the `release` job.

| Job | Runs on | What it protects |
|---|---|---|
| `verify`, `vendor` | amd64 | As above (`scripts/release-version.sh`, `scripts/vendor.sh`); the vendor archive is not published by this workflow. |
| `binaries` | native for Linux (builder image), macOS and Windows, x86-64 and arm64 | `gq` alone, offline from the vendored sources, run once and packed as `gq-X.Y.Z-<target>.tar.gz`; the Linux ones are hardening-checked. |
| `reproducible` | the same runners | Builds each target again and fails on a sha256 different from the tarball's. |
| `release` | amd64 | `gq-SHA256SUMS`, provenance attestation per tarball, then adds them to the GitHub release. No Apple or Microsoft signature. |

The GitHub release is created empty by whichever workflow gets there first, so
for a while it lacks files. Each uploads only its own names. The macOS and
Windows compilers come with the runner image and aren't pinned: if the image
changes between `binaries` and `reproducible`, re-run all jobs.

`ci.yml` checks the server and `gq-ci.yml` checks `gq` (Linux, macOS, Windows
x86-64 and arm64); `gq-ci.yml` skips changes that only touch documentation, so
don't make it a required check.

### Hardened build

Both the image's builder stage and the `binaries` job link with
`-z relro -z now` (full RELRO, immediate binding) and `-z noexecstack`, keep
rustc's default PIE, and remap the source and cargo paths
(`--remap-path-prefix`) so no builder path ends up in a binary.
`SOURCE_DATE_EPOCH` is the tag commit's time. `[profile.release]` adds
`overflow-checks = true` (an integer overflow panics instead of wrapping),
thin LTO with one codegen unit, and `strip = "debuginfo"` (symbols stay, so a
panic backtrace still names its functions); `panic` stays `unwind`. aarch64
branch protection (`-Z branch-protection`) is nightly-only and is not
applied.

`scripts/check-hardening.sh` fails the `binaries` job and both smoke tests if
a binary is not a PIE, lacks GNU_RELRO or BIND_NOW, or has an executable
stack. To check a binary yourself:

```sh
scripts/check-hardening.sh gitquarry-0.7.0-aarch64-unknown-linux-gnu/gitquarry
readelf -hW gitquarry | grep Type          # DYN (Position-Independent Executable file)
readelf -lW gitquarry | grep -E 'GNU_RELRO|GNU_STACK'   # GNU_STACK flags RW, no E
readelf -dW gitquarry | grep -E 'BIND_NOW|FLAGS'        # BIND_NOW, FLAGS_1 NOW PIE
```

For the image's binaries, copy them out first:
`id=$(docker create yerasuu/gitquarry:0.7.0) && docker cp "$id:/usr/local/bin/gitquarry" . && docker rm "$id"`.

### Not done here

- Docker Hub description sync (`peter-evans/dockerhub-description`): it needs
  a token with a different scope than the push token; an optional follow-up.
- Pinning the Dockerfile's base images by digest; Dependabot watches their
  tags instead.
- `cargo auditable` (dependency list embedded in the binaries).

## Build notes and security

- Workflows use `pull_request` (never `pull_request_target`) and grant no
  token permission by default (`permissions: {}` in both release workflows); each job
  names what it needs: `id-token` and `attestations: write` on `merge`,
  `sbom` and `release`, `security-events: write` on `scan`, `contents: write`
  on `release` (in `gq-release.yml`, only `release` gets more than read). The Docker Hub token is Read & Write on your account: scope it
  to this purpose and rotate it if leaked.
