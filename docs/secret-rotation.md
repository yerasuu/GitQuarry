# Secret rotation

What GitQuarry has for changing a secret, and what it does not. Every
command and key below exists in the tree; where nothing exists, it says so.

## Where a secret comes from

Every secret in `gitquarry.toml` and in the federation, tracker and artifacts
configs (`passphrase`, `internal_token`, `internal_token_previous`, a bucket's
`access_key_id` and `secret_access_key`) is written one of three ways
(`gitquarry-config`, `secret.rs`):

| Value | Source |
|---|---|
| `"hunter2"` | literal |
| `"env:NAME"` | environment variable `NAME`; unset, or not UTF-8, stops startup |
| `"file:/abs/path"` | the file's contents minus one trailing newline; the path must be absolute |
| `"literal:env:x"` | the literal `env:x`: `literal:` is stripped once, for a literal that starts with `env:`, `file:` or `literal:` |

An empty value from `env:` or `file:` is an error. Errors name the source,
never the value. A `file:` source is refused when group or others can write
it, and warned about when they can read it (Docker mounts secrets 0444).
A config that holds a literal secret is held to the same rule: refused when
group or others can write it, warned when it is not private. Keep such a
file 0600, or move its secrets to `env:`/`file:` sources.

`Secret` prints as `Secret(***)` in `Debug`. `gitquarry config check` prints
each secret key by source kind only (`literal`, `env:NAME`, `file:PATH`),
never the value, and warns when `internal_token_previous` equals
`internal_token`.

A secret read through `env:` or `file:` changes by changing the variable or
file and restarting the process: nothing reloads a running one.

## Internal tokens (core and the optional modules)

Core and each module (`[federation]`, `[tracker]`, `[artifacts]` in
`gitquarry.toml`, paired with that module's own toml) authenticate their
loopback calls with the `x-internal-token` header. A process always sends its
`internal_token`. A listener accepts `internal_token` and, when set,
`internal_token_previous` (`AcceptedTokens` in `gitquarry-wire`; core's side
is `accepted_tokens()` on each section, the modules' is their config's
`accepted_tokens()`). Comparison is constant time over both.

Calls go in both directions between core and a module, so each side is a
sender and a receiver. Putting the new token on the receiver first and then
switching the sender covers one direction only; the procedure below makes both sides accept
both tokens before anyone sends the new one, so the restart order inside
a phase does not matter.

```
gitquarry rotate internal-token --out FILE
```

Writes 256 random bits from the OS, URL-safe base64, to FILE, created 0600 and
never overwritten (exit 1 if it exists). The token is never printed and no
config is edited. Exit 0 written, 1 not written, 2 bad arguments. It prints
the phases with FILE as a `file:` source, which the processes must be able to
read:

1. A. On both sides set `internal_token_previous = "file:FILE"` and keep the
   old `internal_token`. Restart both, one at a time. Both now accept the new
   token.
2. B. On both sides set `internal_token = "file:FILE"` and
   `internal_token_previous` to the old value or source. Restart both, one at
   a time. Both now send the new token and still accept the old one.
3. C. Remove `internal_token_previous` from both. Restart. The old token is
   refused from now on.

Start a phase only once both sides run the previous one's config. A blank
`internal_token` or `internal_token_previous` stops startup (core and the
federation module reject an empty `internal_token_previous`: remove the key
when no rotation is under way).

Each pair (`[federation]`, `[tracker]`, `[artifacts]`) has its own token
and is rolled on its own. `gitquarry config check` reads the modules'
tomls when it finds them and warns about an unrotated `_previous`.

## Webhook secrets

Each webhook has its own signing secret (`X-GitQuarry-Signature`:
`sha256=` and the HMAC-SHA256 of `<timestamp>.<body>`). On the repo's
webhook settings tab, the `rotate_webhook_secret` action generates a new
secret and shows it once; it is not shown again and no edit form carries it.
The old secret is replaced and every archived sealed copy of it in the
collection is forgotten. Deliveries are signed with the secret stored when
each attempt is sent, so every attempt after the rotation, retries
included, uses the new one: update the receiver first or accept both for
the retry window. The action is audited as `webhook.rotate_secret`.

## Personal access tokens

There is no rotate action. On `/_account/pat`, or with `gitquarry token
create` on the server, create a new token (its value is shown when created),
switch the client to it, then revoke the old one (`revoke`; an admin may revoke
another user's; `gitquarry token revoke UID --user NAME` on the server). Revoking a user's sessions is
a separate action on the account security page (`revoke_sessions`).

## Bucket passphrase and S3 credentials

Not provided. `gitquarry rotate` has one subcommand, `internal-token`; there
is no command that changes the `passphrase`, re-seals the bucket under another
one, or rewrites the encryption envelope. A wrong passphrase fails once at
startup and nothing on the bucket changes. The passphrase also lives in each
module's own toml, so it is the same value everywhere. S3/R2 credentials are
plain config values (`access_key_id`, `secret_access_key`): change them at the
provider and in the config (with `env:`/`file:` sources if you want them out
of the toml), then restart.

## Old copies in the bucket

Before deletes purged them, the storage archived sealed copies of deleted
users, personal and federation access tokens, peer credentials, external and
publish mirrors, and webhooks. Today each delete (and a webhook rotation)
forgets its own, so what is left sits in collections nobody deleted from
again.

```
gitquarry fsck --archived-credentials [--bucket NAME] [--apply]
```

Counts the copies per collection, never their contents. `--apply` forgets
them and counts again; exit 1 if any is left.

Revoking a personal or federation access token also left copies of its index
entries, which hold no secret: which user it was of and, for a personal one,
which repos it made. Taking a repo off a token left one too. Neither does any
longer, and the ones from before go with their own command:

```
gitquarry fsck --revoked-token-copies [--bucket NAME] [--apply]
```

Without `--apply` it only lists them, by token. With it, it deletes them and
notes it in the audit log, `pat.purge_copies.start` before and
`pat.purge_copies` (or `pat.purge_copies.failed`) after. A copy goes only if it
is under one of these, opens, its token isn't in the bucket and the bucket has
the record of that token's deletion:

- `.conf/index/pat-owner/<user uid>/.history/<token uid>/`
- `.conf/index/pat-created/<token uid>/.history/<repo uid>/`
- `.conf/index/token-owner/<username>/.history/<token uid>/` (federation)

Anything else in there is listed and left alone. If a record of a deleted token
is damaged, the command stops with an error and deletes nothing. It is refused
on a backup's replica. Don't run it with `--apply` while a backup is being
restored into the bucket.

A personal access token's own audit trail is archived when the token is revoked
or, 90 days after it expired, deleted. Those copies
(`.conf/index/pat-audit/<token uid>/.history/`) are counted and never deleted:
they are the only place with the `Idempotency-Key` of each write and, for writes
from before the audit log named the token, with which token made them.
