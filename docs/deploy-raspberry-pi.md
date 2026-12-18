# Deploying on a Raspberry Pi from GitHub

The release workflow (`.github/workflows/release.yml`) publishes a multi-arch
image (`linux/amd64`, `linux/arm64`) to a public Docker Hub repository,
`yerasuu/gitquarry` below, for every `vX.Y.Z` tag, plus
`gitquarry-X.Y.Z-<target>.tar.gz` binaries and `SHA256SUMS` on the GitHub
release.

## One-time setup (owner)

1. Docker Hub: create the repository `yerasuu/gitquarry` as **Public** before
   the first release, and fill in its description. Free accounts allow
   unlimited public repositories.
2. Docker Hub, Account settings, Personal access tokens: create a token with
   **Read & Write** scope.
3. GitHub, repository Settings, Environments: create the environment
   `docker` and add to it the secrets `DOCKERHUB_USERNAME` (the Docker Hub
   user) and `DOCKERHUB_TOKEN` (the token), and the environment variable
   `DOCKERHUB_IMAGE` set to the lowercase `yerasuu/gitquarry`. The release
   jobs that publish declare `environment: docker`, so they are the only ones
   that can read those values; a dry run (`workflow_dispatch`) builds under
   the throwaway environment `dry-run` and sees no secret.
4. Restrict who may publish: in the `docker` environment set "Deployment
   branches and tags" to the tag pattern `v*` (and, if you want a manual
   gate, add required reviewers). Only a tag push then reads those secrets,
   and the first step of the release fails early, naming what is missing, if
   any of the three is unset.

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

## Pull the image

```sh
docker pull yerasuu/gitquarry:0.7.0
```

A public repository needs no login to pull. Anonymous pulls are rate limited
per source IP on Docker Hub; check Docker Hub's current limits, and
`docker login` with a free account on the Pi if you hit them.

## First run

```sh
cp deploy/gitquarry.minio-test.toml.example gitquarry.toml   # edit: bucket, passphrase, ...
sudo chown 10001:10001 gitquarry.toml && chmod 0600 gitquarry.toml
# volumes written as root by an older image (README, "Running") need
# `chown -R 10001:10001` once; a fresh named volume is already owned by 10001.
export GITQUARRY_IMAGE=yerasuu/gitquarry GITQUARRY_VERSION=0.7.0
docker compose -f deploy/docker-compose.hub.yml up -d
```

The file starts core, the tracker and the artifacts registry, as
`docker-compose.yml` does: start only `gitquarry` (`up -d gitquarry`) if you
use no modules, otherwise create `gitquarry-tracker.toml` and
`gitquarry-artifacts.toml` first (a missing bind source becomes a directory).
Web is published on `127.0.0.1:8080` only; put a reverse proxy on the Pi in
front of it. ssh is published on `2222`.

## Verify what you pulled

The image digest is what the release attests, not the tag:

```sh
docker buildx imagetools inspect yerasuu/gitquarry:0.7.0   # Digest: sha256:...
gh attestation verify oci://docker.io/yerasuu/gitquarry@sha256:<digest> --repo OWNER/REPO
sha256sum -c SHA256SUMS --ignore-missing                        # for the tarballs
gh attestation verify gitquarry-0.7.0-aarch64-unknown-linux-gnu.tar.gz --repo OWNER/REPO
```

The attestation proves the artifact was built by this repo's workflow from the
tag. The image attestation is stored on GitHub, not in Docker Hub
(`push-to-registry: false`); the `oci://docker.io/...@sha256:...` form of
`gh attestation verify` is the documented shape but has not been run against
this repository (unverified), and `gh` must be logged in. It does not replace the signed tag: the blue/green flow still checks the
`vX.Y.Z` tag signature against `deploy/release-signers` (see
[release-signing.md](release-signing.md)). Check the signed tag, then trust the
digest the release records.

## Upgrade and rollback

```sh
GITQUARRY_VERSION=0.7.1 docker compose -f deploy/docker-compose.hub.yml up -d --force-recreate
```

`--force-recreate` also restarts the modules, which stay attached to the old
core's network namespace otherwise. Read the release's `tag-changelog` first:
a `compat: stop-the-world` release means stopping the old version before the
new one runs (the compose `up -d` of a new version does exactly that), and a
data migration may not be reversible. Rollback is the same command with the
previous version, unless the notes say the bucket was migrated past it.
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

## Build notes and security

- The image build fetches the `s3db` dependency named in `Cargo.toml` from its
  own host over HTTPS, anonymously. If that host is down, CI and the release
  fail; mirroring `s3db` is a later hardening.
- Workflows use `pull_request` (never `pull_request_target`) and
  `contents: read` by default. The Docker Hub secrets are read only on a tag
  push (preflight, build and merge jobs); `workflow_dispatch` builds without
  login or push. Write permissions are per job: `id-token` and
  `attestations: write` on merge and release, `contents: write` on the
  release job. The Docker Hub token is Read & Write on your account: scope
  it to this purpose and rotate it if leaked.
- Third-party actions are pinned to major tags, which move. Pinning to commit
  SHAs is the stricter option; Dependabot (`.github/dependabot.yml`) proposes
  weekly updates either way. Restrict who may push `v*` tags (a tag ruleset).
