# Running with Docker

Volumes, permissions, shutdown timing, modules and blue/green with the compose files in `deploy/`. The shortest path is in the [README](../README.md#quick-start).

[Back to the README](../README.md)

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
  the file on the host and mount it. With `[web] enabled = false` there is no
  wizard: before the first `up`, run `init` and `admin create NAME` with
  `docker compose -f deploy/docker-compose.yml run --rm gitquarry`.

### First run

While the bucket has no user, the server only serves the setup wizard, and its
log names the file with the one-time link that opens it. Read it from inside
the container, whose default user owns it:

```bash
docker compose -f deploy/docker-compose.yml logs gitquarry      # names the file
docker compose -f deploy/docker-compose.yml exec gitquarry \
  cat /var/cache/gitquarry/gitquarry/setup-link-8080
```

Open it with `0.0.0.0:8080` replaced by the address you reach the server at,
such as `localhost:8080` on the host itself. The file is in the
`gitquarry-mirrors` volume with mode 0600, and is deleted once the wizard
finishes. Where `exec` isn't available, `GITQUARRY_PRINT_SETUP_TOKEN=1` in the
service's `environment` puts the link in the log instead; remove it once the
admin exists. More in [Operations](operations.md#first-run-setup-wizard).

### Restarts and shutdown

Recreating the container without the spool volume loses queued writes that
have not reached S3 yet. Never `docker compose down -v` a real deployment.
Lose only the mirrors volume and the cost is re-downloading mirrors.

`stop_grace_period` is 150 s: Docker kills after 10 s by default, which cuts
clones and pushes in flight. On SIGTERM the server stays up but unready for
`shutdown_unready_secs` (5 s), drains for up to `shutdown_grace_secs` (120 s)
and gives forced ssh disconnects 5 s (see [Operations](operations.md#running)): 130 s at the
defaults, so 150 s leaves 20 s of margin. Raise the stop timeout with either
setting, or Docker kills the drain halfway.

The image `HEALTHCHECK` runs `gitquarry healthcheck`, which GETs `/_readyz`
on port 8080 (see [Health endpoints](operations.md#health-endpoints)). The container reads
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
(`up -d --force-recreate`): they stay attached to the old namespace. Podman
refuses to recreate a container whose network others share: there, run `down`
(never `-v`) and then `up -d`.
Core's `/_readyz` is 503 while a configured module is down. The module config
files are in `.dockerignore`, so they never enter an image layer; federation
is opt-in: it starts only with `--profile federation` (or `COMPOSE_PROFILES=federation`
in `deploy/.env`) and needs `gitquarry-federation.toml` and a `[federation]` section.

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
Each colour runs its own tracker, registry and federation on its own release under the
`modules-blue`/`modules-green` profiles (`RUNTIME_MODULES` for the deploy
script, or `EXTERNAL_MODULES` for one run outside it); only one release of a module runs at a time, so a deploy stops the
old colour's modules before it starts the new colour (see
[deploy-bluegreen.md](deploy-bluegreen.md#modules)). The whole
self-update story — overlap safety, rollback and the operator runbook — is
[self-update-concept.md](self-update-concept.md).

On a Raspberry Pi, or to run the image published to Docker Hub instead of building it, see
[deploy-raspberry-pi.md](deploy-raspberry-pi.md) and
`deploy/docker-compose.hub.yml`.
