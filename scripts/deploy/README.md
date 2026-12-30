# Deploy smoke test

`smoke.sh` runs against the NEW colour of a blue/green deploy, through its
direct ports (never the proxy), before the deploy gives it traffic. POSIX
`sh`; needs `git`, `ssh`, `ssh-keyscan`, `ssh-keygen` and `curl` (without
curl, `/_readyz` falls back to `gitquarry healthcheck`, the page checks fail).

```sh
SMOKE_SSH_KEY=/etc/gitquarry/canary_key \
SMOKE_HTTP_USER=deploy-canary SMOKE_HTTP_PASSWORD=... \
scripts/deploy/smoke.sh --web http://127.0.0.1:8081 --ssh 127.0.0.1:2223 \
    --repo deploy/canary --expect-host-key-file /etc/gitquarry/ssh_host.pub
```

Options: `--user NAME` (ssh login name, default `git`; the key picks the
account), `--timeout SECS` (every network call, default 30), `--no-web-ui`
(the instance has `[web] enabled = false`: `/` and `/_login` must answer 404,
and the login, home and repo pages are not checked), `--keep-going` (run every check instead of stopping at the first failure).

Exit codes: 0 every check passed, 1 a check failed, 2 usage error (nothing
was contacted). Output is one `PASS name` / `FAIL name` / `WARN ...` line per
check and a final `smoke: N passed, M failed`.

## Credentials

Only from the environment or files, never arguments; the script runs with
`set +x`, prints no environment and replaces any secret value in a failure
message by `***`.

| Variable | Meaning |
| --- | --- |
| `SMOKE_SSH_KEY` | path of the canary user's private key (required) |
| `SMOKE_HTTP_TOKEN` | a personal access token, for the HTTP `ls-remote` |
| `SMOKE_HTTP_USER` + `SMOKE_HTTP_PASSWORD` | password login: HTTP `ls-remote` and the web login for the repo page |

With neither HTTP credential the HTTP checks run anonymously: a private
canary repo then fails `ls-remote-http`. A token cannot log in to the web UI,
so the repo page is read through the login only with user and password. The
canary account must not have 2FA.

## Canary setup (once, per instance)

1. Create a repo, e.g. `deploy/canary`, with a `main` branch holding any
   commit. It must already have a head: the first branch pushed to an empty
   repo becomes its head, and the script's cleanup would be refused when
   deleting it.
2. Create a user (e.g. `deploy-canary`) with the Developer role on that repo
   only and no other grants, and a minimal quota. It never needs more.
3. Generate a key used for nothing else (`ssh-keygen -t ed25519 -N ''`), add
   its public half to that user, keep the private half where the deploy
   runner reads it (mode 600).
4. Record the host key once, from a trusted moment: `ssh-keyscan -t ed25519
   -p 2222 host > ssh_host.pub`. The host key lives in the bucket, so both
   colours serve the same one; a mismatch means the new colour points at
   another bucket.

Branches the script creates are named `deploy-canary/<unix time>-<pid>`. It
deletes only a branch of that form that it created itself, also when a check
fails or the run is interrupted (an `EXIT`/`INT`/`TERM` trap). If the delete
itself fails the run says so (`FAIL cleanup`); remove any leftover
`deploy-canary/*` branch by hand.

## What each check proves

| Check | Proves |
| --- | --- |
| `readyz` | `/_readyz` answers 200 `ok`: bucket, cipher, data version, ssh listener and modules (see the README's Health endpoints). `--modules` is not needed, readyz already covers them |
| `ssh-hostkey` | the ssh listener gives a banner and its host key matches `--expect-host-key-file` (a known_hosts line, a public key, or `SHA256:` fingerprints). Without the file: `WARN host key not pinned` and the fingerprint |
| `ls-remote-ssh` | pubkey auth and the read path over ssh, with `StrictHostKeyChecking=yes` against the pinned key |
| `ls-remote-http` | smart-HTTP auth and the read path |
| `push-canary` | a real push over ssh: pre-receive hook, pack upload, `refs.json` compare-and-swap |
| `clone-back` | a shallow clone of the pushed branch has the commit that was pushed |
| `delete-canary` | the branch deletes and is gone from the listing |
| `web-login`, `home-page`, `repo-page` | the web UI logs the canary in and serves `/` and the repo page with status 200 and no `internal error` text. Without login credentials a redirect to the same origin's `/_login` counts as served |

No check follows a redirect to another host, and every network call has a
timeout.

## From the deploy script (#309)

Run it after `/_readyz` of the new colour is green and before the traffic
flip, against the colour's own published ports:

```sh
if ! scripts/deploy/smoke.sh --web "http://127.0.0.1:$WEB_PORT" \
        --ssh "127.0.0.1:$SSH_PORT" --repo deploy/canary \
        --expect-host-key-file "$HOST_KEY_FILE"; then
    # stop the new colour; the old one was never touched
fi
```

Export the `SMOKE_*` variables from the runner's secret store, not from the
command line. A non-zero exit is a failed gate: stop the new colour and keep
the old. On a failure read the `FAIL` line first: `readyz` says the colour is
not ready (the reason is in the line), `ssh-hostkey` that it opened another
bucket or a different key, `push-canary` that the write path is broken (read
the server log), `delete-canary` that a `deploy-canary/*` branch may remain.
Exit 2 is a bug in the call, not in the release.

# Release verification

`verify-release.sh` runs before the deploy touches anything: the tag's
signature, the owner's signature over `SHA256SUMS` for this version, every
file's hash and the provenance commit, against the closed signers list
`deploy/release-signers`. `make-provenance.sh` and `sign-release.sh` produce
what it checks. `--component gq` signs and verifies the `gq` client's files,
which have their own `gq-SHA256SUMS`. Process, trust model and the exact contract (arguments, exit
codes) for the deploy script: [docs/release-signing.md](../../docs/release-signing.md).

# Blue/green deploy

`deploy.sh` is what the runner calls, over ssh with a key whose `command=`
is the script (`--from-ssh`): verify the release, check its `compat:`
declaration, check the configuration with the new binary (`gitquarry config
check`: secret sources, file modes, each bucket's passphrase, and every
enabled module listed in `RUNTIME_MODULES` or `EXTERNAL_MODULES`), stop the
serving colour's modules if it has any, start the idle colour with its own,
gate it on `/_readyz` and `smoke.sh`, flip, drain the old colour,
watch, and roll back when the reader floor allows it. `runtime-compose.sh` is its adapter for
`deploy/docker-compose.bluegreen.yml` and Traefik.

```sh
deploy.sh --config /etc/gitquarry/deploy.conf --tag v0.8.0 [--stop-the-world] [--watch-minutes N] [--dry-run]
```

| Exit | Meaning |
| --- | --- |
| 0 | deployed |
| 1 | a gate failed; the old colour kept serving |
| 2 | usage or setup error; nothing touched |
| 3 | rolled back to the previous colour |
| 4 | stopped; needs a human |

Config keys, state layout, the adapter verbs, the audit and runner hooks and
what the tests do not cover: [docs/deploy-bluegreen.md](../../docs/deploy-bluegreen.md).
