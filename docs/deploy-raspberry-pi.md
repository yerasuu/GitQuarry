# Deploying on a Raspberry Pi from GitHub

The release workflow (`.github/workflows/release.yml`) publishes a multi-arch
image (`linux/amd64`, `linux/arm64`) to `ghcr.io/OWNER/REPO` for every `vX.Y.Z`
tag, plus `gitquarry-X.Y.Z-<target>.tar.gz` binaries and `SHA256SUMS` on the
GitHub release. `OWNER/REPO` is the lowercase GitHub owner and repository.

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
docker pull ghcr.io/OWNER/REPO:0.7.0
```

The first publish creates the package private. Switch it to Public once
(GitHub, the package's settings, Danger Zone, Change visibility) and the pull
needs no login. Only for a package left private:

```sh
echo "$TOKEN" | docker login ghcr.io -u GITHUB_USER --password-stdin   # token with read:packages
```

## First run

```sh
cp deploy/gitquarry.minio-test.toml.example gitquarry.toml   # edit: bucket, passphrase, ...
sudo chown 10001:10001 gitquarry.toml && chmod 0600 gitquarry.toml
# volumes written as root by an older image (README, "Running") need
# `chown -R 10001:10001` once; a fresh named volume is already owned by 10001.
sed -i 's#OWNER/REPO#owner/repo#' deploy/docker-compose.ghcr.yml   # your lowercase owner/repo
GITQUARRY_VERSION=0.7.0 docker compose -f deploy/docker-compose.ghcr.yml up -d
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
docker buildx imagetools inspect ghcr.io/OWNER/REPO:0.7.0      # Digest: sha256:...
gh attestation verify oci://ghcr.io/OWNER/REPO:0.7.0 --repo OWNER/REPO
sha256sum -c SHA256SUMS --ignore-missing                        # for the tarballs
gh attestation verify gitquarry-0.7.0-aarch64-unknown-linux-gnu.tar.gz --repo OWNER/REPO
```

The attestation proves the artifact was built by this repo's workflow from the
tag. It does not replace the signed tag: the blue/green flow still checks the
`vX.Y.Z` tag signature against `deploy/release-signers` (see
[release-signing.md](release-signing.md)). Check the signed tag, then trust the
digest the release records.

## Upgrade and rollback

```sh
GITQUARRY_VERSION=0.7.1 docker compose -f deploy/docker-compose.ghcr.yml up -d --force-recreate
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
`gitquarry:X.Y.Z`. To feed it from GHCR, pull the verified digest, tag it
`gitquarry:X.Y.Z` and `docker save -o gitquarry-image.tar gitquarry:X.Y.Z`
as the `FETCH` step; the tag signature check is unchanged.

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
- Workflows use `pull_request` (never `pull_request_target`), no secrets
  beyond the default `GITHUB_TOKEN`, and `contents: read` by default. Image
  push, attestations and the release run only on a tag push; write
  permissions are per job (`packages: write` on build and merge,
  `contents: write` on the release job).
- Third-party actions are pinned to major tags, which move. Pinning to commit
  SHAs is the stricter option; Dependabot (`.github/dependabot.yml`) proposes
  weekly updates either way. Restrict who may push `v*` tags (a tag ruleset).
