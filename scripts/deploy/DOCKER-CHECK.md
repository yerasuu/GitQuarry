# Docker checks for 0.7.0

What no test here could run: the image, the non-root user and the module
services. Run it on a scratch host with a throwaway MinIO bucket
(`deploy/docker-compose.minio.yml`, `deploy/gitquarry.minio-test.toml.example`),
never against the production bucket. Each step lists the expected result.

The compose files join the external network `expose-public`, and inside the
container `localhost` is the container itself, so MinIO goes on that network
and every config file (`gitquarry.toml` and the module files) names it:

```sh
docker network create expose-public
docker compose -f deploy/docker-compose.minio.yml up -d
docker network connect expose-public gitquarry-test-minio
# endpoint_url = "http://gitquarry-test-minio:9000"
```

Without this, `docker compose` pulls the published image from Docker Hub
instead of running the one step 1 builds:

```sh
export GITQUARRY_IMAGE=gitquarry GITQUARRY_VERSION=0.7.0
```

## 1. Image builds and runs as 10001

```sh
docker build -f deploy/Dockerfile -t gitquarry:0.7.0 .
docker run --rm --entrypoint id gitquarry:0.7.0          # uid=10001(gitquarry) gid=10001(gitquarry)
docker run --rm --entrypoint sh gitquarry:0.7.0 -c 'echo $HOME; ls -ld /var/lib/gitquarry /var/cache/gitquarry; git --version; command -v ssh-keygen'
# expect /home/gitquarry, both dirs 10001:10001 mode 0750, git and ssh-keygen present
```

## 2. Config ownership and the startup errors

```sh
cp deploy/gitquarry.minio-test.toml.example gitquarry.toml   # edit: endpoint_url (above)
sudo chown 10001:10001 gitquarry.toml && sudo chmod 0600 gitquarry.toml
docker compose -f deploy/docker-compose.yml run --rm gitquarry init
docker compose -f deploy/docker-compose.yml run --rm gitquarry admin create NAME
docker compose -f deploy/docker-compose.yml up -d gitquarry
curl -fsS http://127.0.0.1:8080/_readyz                       # 200
docker compose -f deploy/docker-compose.yml exec gitquarry gitquarry healthcheck
```

Without an account the server serves only the setup wizard, and `/_readyz`
answers 404.

Negative cases (each must fail with a message naming the fix, not a bare error):

- `sudo chown root:root gitquarry.toml; chmod 0600` then `up`: unreadable config, mentions uid 10001.
- Volume left root-owned, after the server has written to it (an empty named
  volume takes the image's ownership again):
  `docker compose -f deploy/docker-compose.yml down` (never `-v`), then
  `docker run --rm --user 0:0 --entrypoint chown -v gitquarry-spool:/v gitquarry:0.7.0 -R 0:0 /v`,
  then `up`: "spool directory ... is not writable ... chown -R 10001:10001".
  Apply the docs/docker.md one-shot chown and confirm it starts.

## 3. Push, clone, ssh and signing as 10001

```sh
git clone ssh://git@127.0.0.1:2222/<owner>/<repo>.git    # with a user key registered
git push http://127.0.0.1:8080/<owner>/<repo>.git         # an access token
```

Create a repo, push over ssh and over HTTP, open a merge request and merge it
from the web UI (exercises git and gpg/ssh signing as the unprivileged user).
Check `docker compose logs gitquarry` for permission errors under `/home/gitquarry`.

## 4. Modules (on by default)

`gitquarry.toml` needs both sections, on ports that agree with the module
files (copied from `gitquarry-tracker.toml.example` and
`gitquarry-artifacts.toml.example`, same passphrase and endpoint, one token
per module):

```toml
[tracker]
internal_bind = "127.0.0.1:8094"
internal_token = "local-test-internal-token-not-secret"
tracker_url = "http://127.0.0.1:8093"

[artifacts]
internal_bind = "127.0.0.1:8095"
internal_token = "local-test-internal-token-not-secret"
artifacts_url = "http://127.0.0.1:9092"
```

```sh
# gitquarry.toml and both module tomls chowned 10001, mode 0600
docker compose -f deploy/docker-compose.yml up -d
docker compose -f deploy/docker-compose.yml ps             # three running; only core has a healthcheck
curl -fsS http://127.0.0.1:8080/_readyz                    # 200 only with both modules up
docker stop gitquarry-tracker; curl -s -o /dev/null -w '%{http_code}\n' http://127.0.0.1:8080/_readyz   # 503 module:tracker
docker start gitquarry-tracker
```

Readiness is cached for about two seconds, so give the `curl` that long after
a stop or a start. Repeat with `gitquarry-artifacts`.

Create an issue and publish an npm package to see both modules write the bucket.

Federation is opt-in: add `[federation]` (commented in the example) and
`gitquarry-federation.toml`, then repeat with `--profile federation`; stopping
`gitquarry-federation` turns `/_readyz` into 503 `module:federation`. With
Podman, run `down` before `up -d` when the containers already exist (see
[docs/docker.md](../../docs/docker.md)).

## 5. Blue/green with modules

```sh
# RUNTIME_MODULES=tracker,artifacts goes in deploy.conf; with [federation], add
# `federation` there and gitquarry-federation-blue to the `up` below
docker build -f deploy/Dockerfile -t gitquarry:0.7.0 .
GITQUARRY_IMAGE=gitquarry:0.7.0 docker compose -f deploy/docker-compose.bluegreen.yml \
  --profile blue --profile modules-blue up -d gitquarry-blue gitquarry-tracker-blue gitquarry-artifacts-blue
# blue serves; then deploy a second tag (any rebuild) with scripts/deploy/deploy.sh
scripts/deploy/deploy.sh --config <deploy.conf> --tag v0.7.0 --dry-run   # plan lists the stop-modules step (scripts/deploy/README.md)
```

Verify against `docs/deploy-bluegreen.md`:

- the old colour's modules stop before the new colour starts, and never two trackers run at once (`docker ps`);
- a new colour that fails its readiness gate leaves the old one serving, with its modules restarted;
- the watch-window rollback stops the new modules before the old colour comes back;
- compose accepts the `modules-blue` / `modules-green` profiles and `network_mode: service:` survives `--force-recreate`;
- Traefik: what the old colour answers in the window between stopping its modules and the flip.

Report any failure with `docker compose logs` of the colour and its modules.
