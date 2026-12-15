# Docker checks for 0.7.0

What no test here could run: the image, the non-root user and the module
services. Run it on a scratch host with a throwaway MinIO bucket
(`deploy/docker-compose.minio.yml`, `deploy/gitquarry.minio-test.toml.example`),
never against the production bucket. Each step lists the expected result.

## 1. Image builds and runs as 10001

```sh
docker build -f deploy/Dockerfile -t gitquarry:0.7.0 .
docker run --rm --entrypoint id gitquarry:0.7.0          # uid=10001(gitquarry) gid=10001(gitquarry)
docker run --rm --entrypoint sh gitquarry:0.7.0 -c 'echo $HOME; ls -ld /var/lib/gitquarry /var/cache/gitquarry; git --version; ssh-keygen -V 2>&1 | head -1'
# expect /home/gitquarry, both dirs 10001:10001 mode 0750, git and ssh-keygen present
```

## 2. Config ownership and the startup errors

```sh
cp deploy/gitquarry.minio-test.toml.example gitquarry.toml   # edit: bucket, passphrase
sudo chown 10001:10001 gitquarry.toml && chmod 0600 gitquarry.toml
docker compose -f deploy/docker-compose.yml up -d gitquarry
curl -fsS http://127.0.0.1:8080/_readyz                       # 200
docker compose -f deploy/docker-compose.yml exec gitquarry gitquarry healthcheck
```

Negative cases (each must fail with a message naming the fix, not a bare error):

- `sudo chown root:root gitquarry.toml; chmod 0600` then `up`: unreadable config, mentions uid 10001.
- Volume left root-owned: `docker compose down; docker run --rm -v gitquarry-spool:/v alpine chown -R 0:0 /v`
  then `up`: "spool directory ... is not writable ... chown -R 10001:10001".
  Apply the README one-shot chown and confirm it starts.

## 3. Push, clone, ssh and signing as 10001

```sh
git clone ssh://git@127.0.0.1:2222/<owner>/<repo>.git    # with a user key registered
git push http://127.0.0.1:8080/<owner>/<repo>.git         # an access token
```

Create a repo, push over ssh and over HTTP, open a merge request and merge it
from the web UI (exercises git and gpg/ssh signing as the unprivileged user).
Check `docker compose logs gitquarry` for permission errors under `/home/gitquarry`.

## 4. Modules profile

```sh
# gitquarry.toml with [tracker] and [artifacts], plus their module tomls, all chowned 10001
docker compose -f deploy/docker-compose.yml --profile modules up -d
docker compose -f deploy/docker-compose.yml ps             # three healthy services
curl -fsS http://127.0.0.1:8080/_readyz                    # 200 only with both modules up
docker stop gitquarry-tracker; curl -s -o /dev/null -w '%{http_code}\n' http://127.0.0.1:8080/_readyz   # 503 module:tracker
docker start gitquarry-tracker
```

Create an issue and publish an npm package to see both modules write the bucket.

## 5. Blue/green with modules

```sh
export RUNTIME_MODULES=tracker,artifacts
docker build -f deploy/Dockerfile -t gitquarry:0.7.0 .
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
