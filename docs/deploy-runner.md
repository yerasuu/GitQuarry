# Deploy runner (kb #312)

Who starts a deploy, with which key, and where each secret lives. The deploy
itself is `deploy.sh`'s ([deploy-bluegreen.md](deploy-bluegreen.md)); the
runner only asks for it over ssh.

The runner shares the machine with the instance (owner's decision, kb #327,
D2). It is a systemd unit of the host with its own user, not a service of
the compose project: a deploy stops and starts that project's containers, and
a runner inside one would die halfway through. The deploy itself survives its
runner anyway (`deploy.sh` ignores `SIGHUP`), but nobody would read its result.

Files in `deploy/runner/`, none of them holding a secret:

| File | Goes to |
| --- | --- |
| `gitquarry-deploy@.service` | `/etc/systemd/system/`; `systemctl start gitquarry-deploy@v0.8.0` is one deploy |
| `run-deploy.sh` | stays in `/opt/gitquarry`; the ssh call the unit makes |
| `authorized_keys.example` | `/etc/ssh/authorized_keys.d/gitquarry-deploy` |
| `sshd_config.example` | `/etc/ssh/sshd_config.d/50-gitquarry-deploy.conf` |
| `deploy.conf.example` | `/etc/gitquarry/deploy.conf` |

## The two users

| User | Can | Cannot |
| --- | --- | --- |
| `gitquarry-runner` | read the deploy key through its unit, connect to loopback | open a shell as anyone else, reach the Docker socket, read `deploy.conf` |
| `gitquarry-deploy` | run `deploy.sh`, use the Docker socket, read `deploy.conf` | log in: no password, and its only key runs `deploy.sh` |

Access to the Docker socket is root on the host
([Docker: attack surface](https://docs.docker.com/engine/security/#docker-daemon-attack-surface)),
so `gitquarry-deploy` counts as root and what protects the host is that
nothing but `deploy.sh`'s argument grammar reaches it. `gitquarry-runner` never
joins the `docker` group. With the deploy key an attacker can install any
release the owner signed, an older one included as far as the reader floor
lets it, and cause the downtime of a `--stop-the-world`; nothing else.

## Setup

As root, with `/opt/gitquarry` a root-owned checkout of the running release:

```sh
useradd --system --shell /usr/sbin/nologin gitquarry-runner
useradd --system --create-home --home-dir /var/lib/gitquarry-deploy \
    --shell /bin/sh --groups docker gitquarry-deploy
install -d -m 0755 /etc/gitquarry-runner /etc/ssh/authorized_keys.d
ssh-keygen -t ed25519 -N '' -C deploy-runner -f /etc/gitquarry-runner/deploy_key
```

`gitquarry-deploy` needs a real shell, because sshd runs the forced command
through it. Leave its password locked. Then:

1. Copy `authorized_keys.example` and put `deploy_key.pub` in it.
2. Copy `sshd_config.example`, `sshd -t`, reload sshd.
3. Pin the host key from the file, not from the network:
   `printf '127.0.0.1 %s\n' "$(cut -d' ' -f1,2 /etc/ssh/ssh_host_ed25519_key.pub)" >/etc/gitquarry-runner/known_hosts`.
   With another sshd port the name is `[127.0.0.1]:PORT`.
4. Copy `deploy.conf.example` (0600, owned by `gitquarry-deploy`), write the
   canary credentials in it, and bootstrap the state
   ([deploy-bluegreen.md](deploy-bluegreen.md#state)).
5. Copy the unit and `systemctl daemon-reload`.

### Check that the key opens no shell

As root, which can read the key:

```sh
export DEPLOY_KEY=/etc/gitquarry-runner/deploy_key
/opt/gitquarry/deploy/runner/run-deploy.sh v0.8.0 --dry-run   # the plan, exit 0
key="ssh -F /dev/null -i $DEPLOY_KEY -o IdentitiesOnly=yes -o UserKnownHostsFile=/etc/gitquarry-runner/known_hosts"
$key -T gitquarry-deploy@127.0.0.1       # deploy.sh's usage, exit 2
$key -T gitquarry-deploy@127.0.0.1 id    # `unknown argument`, exit 2
$key -tt gitquarry-deploy@127.0.0.1      # `PTY allocation request failed`
```

`crates/gitquarry-server/tests/deploy/deploy_runner.rs` runs the same calls, plus
sftp and a port forward, against a real sshd set up from these files.

## Where each secret lives

| Secret | Store | Who reads it |
| --- | --- | --- |
| Deploy ssh key | `/etc/gitquarry-runner/deploy_key`, root 0600, handed to the unit with [`LoadCredential=`](https://www.freedesktop.org/software/systemd/man/latest/systemd.exec.html#LoadCredential=ID:PATH) | the runner's unit |
| Image registry, to push a build | the build job's own `LoadCredential=`; never the deploy unit's | the build job |
| Release download, if it needs a token | a 0600 file of `gitquarry-deploy` | `FETCH` |
| Canary account | `deploy.conf` and `SMOKE_SSH_KEY`'s file, 0600 of `gitquarry-deploy` | `deploy.sh`, which gives it to `smoke.sh` only |
| Bucket passphrase, S3 keys | the instance's config ([secret-rotation.md](secret-rotation.md)) | the instance |
| Release signing key | off this host ([release-signing.md](release-signing.md)) | the owner |

The canary's credentials are on the deploy side and not in the runner's
store because the restricted key carries arguments only: sending them would
put a secret in an ssh command line. None of these goes in the repository, a
unit's `Environment=` (any local user can read it with `systemctl show`),
or a command line (any local user can read it in `ps`).

`systemd-creds encrypt --name=deploy_key deploy_key deploy_key.cred` with
`LoadCredentialEncrypted=` keeps the key encrypted at rest with the host's key
or its TPM. It protects a copied disk or backup, not a host that is already
root for someone else.

### Masking

What the runner prints is `deploy.sh`'s output, which goes to the journal
(`journalctl -u 'gitquarry-deploy@*'`) and to `deploy.log`:

- `deploy.sh`, `smoke.sh`, the adapter and `run-deploy.sh` start with `set +x`,
  so a caller's `sh -x` or `SHELLOPTS` doesn't trace them.
- `deploy.sh` replaces the canary's token, password and key path with `***`
  in everything it shows from another command. That is exact text: a
  credential that comes back encoded (base64, URL-escaped) is not caught.
- `FETCH` is the operator's: its output is shown when it fails, and
  `deploy.sh` doesn't know its token. Don't print it, and give it to curl with
  `--config` or `--netrc-file`, not in the URL or in `--header`.
- A build job logs in with `docker login --password-stdin` and a
  `DOCKER_CONFIG` inside its `RuntimeDirectory=`, because `docker login` writes
  the credential, base64 only, to that directory.
- A CI in front of the runner masks its own secrets too, but masking is the
  last net: a secret that reached a log is rotated, not deleted from the log.

## Rotation

Rotate on a schedule of your own, when someone with root leaves, and at once
if a secret was exposed.

**Deploy key**, without a moment when no key works:

1. `ssh-keygen -t ed25519 -N '' -C deploy-runner -f /etc/gitquarry-runner/deploy_key.new`
2. Add a second line to `/etc/ssh/authorized_keys.d/gitquarry-deploy`: the
   same options, the new public key.
3. `DEPLOY_KEY=/etc/gitquarry-runner/deploy_key.new run-deploy.sh vX.Y.Z --dry-run`
4. `mv deploy_key.new deploy_key` (and the `.pub`); the unit reads it at its
   next start.
5. Remove the old line, and check that the old key is refused.

If the key leaked, start at 5: no deploy is possible until the new one is in
place, which is the point. Then read `deploy.log` and the `server.deploy`
entries of `/_audit` for deploys nobody asked for.

**Canary**: add the new key or token to the canary account, change it in
`deploy.conf` (or the key file), run `scripts/deploy/smoke.sh` against the
serving colour, then revoke the old one. A password has no overlap: change
both sides with no deploy running.

**Registry and download tokens**: create the new one, replace the file, run the
job or `FETCH` once, revoke the old one at the provider.

**Host key of this machine**: write the new one to
`/etc/gitquarry-runner/known_hosts` before sshd starts using it. A mismatch
stops the deploy with exit 255 and is never answered with
`StrictHostKeyChecking=no`.

## What fails together

Runner, deploy user and instance share one machine, so:

- **The host is down: so is the way to deploy.** Neither a new release nor a
  rollback can be started remotely. Keep a console or another way in that
  depends on neither GitQuarry nor the runner.
- **A reboot in the middle of a deploy** leaves `$STATE_DIR/lock` and maybe
  both colours, or neither, running. Nothing resumes: compare `active`, the
  last lines of `deploy.log` and `docker ps`, then remove the lock by hand.
- **A Docker daemon restart** can take down both colours and the deploy's own
  calls. Don't upgrade Docker during a deploy.
- **A full disk** stops the instance, `deploy.log` and the image load
  at once. Images are never removed by the adapter: prune old ones, keeping
  the previous release's.
- **A build on the same host** competes with the serving colour for memory and
  CPU, on top of the two colours of the overlap. Give the build unit
  `MemoryMax=`, `CPUWeight=` and `Nice=`, or build elsewhere.
- **Root on the host is everything**: instance, deploy key and canary. A second
  user separates mistakes and a compromised runner, not a compromised host.
- **The source must not be only here.** If the release tag and files are
  served by the instance being repaired, a broken instance can't fetch its own
  fix. Point `RELEASE_REMOTE` and `FETCH` at a copy off this host (the public
  mirror), and keep the bucket's backups off it too.

A runner on another host would take the builds away and keep the outcome of a
deploy readable while this one is down; the rest stays, because `deploy.sh`
always runs next to the instance. To move it, only `DEPLOY_TARGET`, `known_hosts`,
`from=` in `authorized_keys` and the unit's `IPAddressAllow=` change.
