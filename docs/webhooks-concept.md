# Webhooks

## Status

Built, in `gitquarry-core` (no separate binary, decision #361): the destination
guard (`webhooks/guard.rs`, `gitquarry-wire/src/address.rs`), the stored webhook
(`webhooks/entity.rs`, `domain/webhook.rs`), the delivery engine
(`webhooks/delivery/`), the settings tab in `gitquarry-webui`
(`webui/repo_settings/webhooks/`) and the wiring in
`gitquarry-server/src/serve.rs`. The engine is a `RepoEvent` consumer on core's
event bus (`events::emit`); push, issue, merge request, merge request comment and
merge request review events reach it (see "Events").

Not built: delivery of releases (`RepoEvent::Release` is on the bus but not
delivered), per-user subscriptions, `@mentions`, an actor on issue events,
automatic redelivery of failed deliveries (only manual).

Planned, not built: managing webhooks over the API and the CLI
(`/_api/v1/repos/{uid}/webhooks`, `gq webhook`), after 0.7.0 (kb #447). Today a
webhook is created, edited, rotated, deleted and redelivered only from the web
settings tab. See "Failure modes and known gaps".

## Goals and non-goals

Goals:

- A repo's maintainers register HTTPS endpoints that are told when a push, an
  issue change or a merge request change (state, edit, new commits, comment,
  review) happens, signed so a receiver can verify them.
- A webhook can never be used to make the server reach loopback, private,
  link-local or cloud-metadata addresses unless the operator said so in
  `[webhooks]`.
- Delivery survives a restart and a blue/green overlap without losing or
  duplicating an attempt.
- No secret outlives its rotation or deletion in the bucket.

Non-goals (v1): a payload that carries content (titles, bodies, diffs; a receiver
fetches what it needs with its own credentials), a generic rule engine,
automatic redelivery after the retry budget, tuning the limits per webhook
(they are fixed constants).

## Data model and storage prefixes

All objects are sealed (AAD = S3 key) and written with plain `put`.

| Prefix | Content |
|---|---|
| `repos/<uid>/webhooks/<webhook>` | `StoredWebhook`: the public `Webhook` (id, url, events, active, created_by, created_at, updated_at, consecutive_failures, disabled_reason), the `secret`, `redelivered_at_ms` |
| `repos/<uid>/webhook-deliveries/<webhook>/<delivery>` | `Delivery`: final body, status, attempts, `next_attempt_at_ms`, `claimed_until_ms`, `claim`, last status code, last failure, last duration, `redelivery` |
| `repos/<uid>/webhook-queue/<webhook>/<delivery>` | Empty pointer per delivery still pending |
| `.conf/index/webhook-queues/<uid>` | Repos whose queue may hold something; what the recovery sweep lists |

Ids: `WebhookId` is 16 lowercase hex digits generated server side; `DeliveryId`
is a UUIDv7 (first 48 bits the creation time in ms, so a listing sorted by name
is sorted by age). Both implement `FromStr` as the validation of an id taken
from a request before it names an S3 key.

Secrets:

- `WebhookSecret` is either generated (32 random bytes, 64 hex digits) or
  chosen by the user (16 to 128 bytes, printable ASCII, no spaces:
  `MIN_SECRET_LEN`, `MAX_SECRET_LEN`). Its `Debug` prints `WebhookSecret(***)`
  and it has no `Display`; `expose()` is the only read.
- Every list and get returns `Webhook`, never the secret. A generated secret is
  handed back once, by the create or rotate that made it (`Issued`); a chosen
  one is never handed back. The webui answers such a page `Cache-Control:
  no-store`.
- A delivery record never holds the secret: the signature is computed at send
  time from the webhook's current secret.
- No history: the collection of `StoredWebhook` is `without_history`. `delete` and
  `rotate_secret` end with `forget_history` (every archived version of that id,
  then `forget_deleted_history` for the collection), so no older secret stays
  in the bucket. A failing purge is reported as `WebhookError::Storage` even
  though the delete or rotation happened; the next delete in the repo retries it.
- `gitquarry fsck --archived-credentials [--apply]` counts and forgets archived
  copies under `repos/*/webhooks` too (label `webhooks`,
  `gitquarry-domain/src/commands/fsck/archived_credentials.rs`).

Limits: at most `MAX_WEBHOOKS_PER_REPO = 20` per repo; at least one event; URL at
most `MAX_URL_LEN = 2048` bytes. `KEEP_DELIVERIES = 50` deliveries are kept per
webhook; older finished ones are deleted by the queue housekeeping, a pending
one never is. Deleting a webhook removes its deliveries and queue pointers
(`purge_webhook`, best effort; the worker removes leftovers).

Classification (`backup/inventory.rs`, `domain/repo/`):

- Backup: `webhooks/` is `Class::Entities` (secrets nothing could rebuild);
  `webhook-deliveries/`, `webhook-queue/` and `.conf/index/webhook-queues/` are
  `Class::Never` (a restore would resend old events).
- Fork and create-from-template: `webhooks/`, `webhook-deliveries/` and
  `webhook-queue/` are in `NOT_INHERITED_BY_A_COPY` and stripped from the copy.
- Purge: `delivery::unmark_repo` removes the repo's `.conf/index/webhook-queues/`
  entry (it lives outside the repo prefix); the rest goes with `delete_all`.

## Destination guard

`DestinationPolicy` (`[webhooks]` in `gitquarry.toml`, keys `allow_http = false`,
`allow_hosts = []`, `allow_cidrs = []`; `Default` when absent: https only,
nothing allowed; loaded into `AppContext.webhooks`; the delivery limits below are
constants, not configuration). Parsed with `deny_unknown_fields`; a malformed
entry fails the load (`allow_hosts` entry that is an address, bad CIDR).

`validate_url` (syntax, no DNS): `https://` (`http://` only with `allow_http`),
no userinfo, no fragment, printable ASCII without `\`, port 1 to 65535, at most
`MAX_URL_LEN` bytes. A numeric host must be a dotted quad or a bracketed IPv6;
shorthand (`127.1`, `0x7f000001`, `2130706433`, `017.0.0.1`) is refused
(`OddIpLiteral`). No error quotes the URL.

Forbidden classes (`AddressClass`): unspecified, loopback, private (RFC 1918,
`fc00::/7`, `64:ff9b:1::/48`), shared CGNAT (`100.64.0.0/10`), link-local,
cloud metadata, multicast, broadcast, documentation, benchmarking, reserved. An
IPv6 address that embeds a forbidden IPv4 (mapped, compatible, NAT64, 6to4,
Teredo) is classified by the IPv4.

Allow lists, operator only, empty by default:

- `allow_cidrs`: ranges or single addresses (host bits zero, `/0` refused).
- `allow_hosts`: exact host names (lowercased) trusted to resolve into forbidden
  space; an address here is a config error.
- Metadata rule: `AddressClass::Metadata` (`169.254.169.254`, `100.100.100.200`,
  `192.0.0.192`, `fd00:ec2::254`) is allowed only by an `allow_cidrs` entry that
  is exactly that address (`Cidr::is_exactly`); neither a covering range nor
  `allow_hosts` opens it.
- `allow_http` changes only the scheme rule.

Resolve and pin: `resolve` returns every address of the host, each checked;
one forbidden address refuses the whole destination even when others are public.
`check` = `validate_url` + `resolve`, run when a webhook is created or edited and
again before every send attempt. The caller must connect only to the returned
addresses, send the original host as `Host`/SNI and verify the certificate
against it, and never follow redirects; `delivery::send` does this with
`resolve_to_addrs`, `redirect(Policy::none())` and `no_proxy()`.
`gitquarry config check` prints the policy (`Display` of `DestinationPolicy`).

## Events

A webhook subscribes to one or more of `WebhookEvent::ALL` (stored names, also the
form values and the `X-GitQuarry-Event` header). A delivery is created only for
webhooks subscribed to the event's own type; `payload::kind` maps each bus event
to exactly one type, so one change is never delivered twice to one webhook, even
one subscribed to several types.

| Type | Receives |
|---|---|
| `push` | every push that moves a ref: ssh, git-smart-HTTP, `POST /_api/v1/repos/{uid}/commits`, and a merge made in GitQuarry (a push of the target branch, `sender` the merger, `before` the old tip, `after` the merge commit) |
| `issue` | `opened`, `closed`, `reopened` |
| `merge_request` | `opened`, `updated` (an edit of title, description, labels, assignees, reviewers or milestone), `merged`, `closed`, `reopened`; everything except commits reaching the source branch |
| `merge_request_updated` | commits reaching the source branch of an open merge request: a push, an API commit, or a merge in GitQuarry whose target is that branch; from the same repo or from a fork; one event per merge request, on the repo that holds it, action `updated`, with the new `head_sha`. `merge_request_updated` is a separate type so webhooks stored before it existed don't start receiving one delivery per push |
| `merge_request_comment` | a comment on the thread or on a diff line, action `created` |
| `merge_request_review` | a review, action = its verdict (`approved`, `changes_requested`, `commented`) |

Not emitted: a closed or merged merge request whose source branch moves, deleting
the source branch, marking a merge request draft or ready, editing or deleting a
comment, releases. A merge request merged or closed upstream by an external
mirror is delivered (`merged` through `mark_merged_externally`, `sender` null).

## Delivery

Payload, schema 1 (`PAYLOAD_SCHEMA`), every key always present:

```json
{ "schema": 1,
  "event": "push|issue|merge_request|merge_request_updated|merge_request_comment|merge_request_review",
  "action": null, "repository": { "uid": "...", "path": "owner/name" },
  "sender": null, "number": null, "head_sha": null, "merge_commit_sha": null,
  "refs": [ { "ref": "refs/heads/main", "before": null, "after": "<sha>" } ],
  "refs_truncated": false }
```

- `action`: `opened|closed|reopened` (issue); `opened|updated|merged|closed|reopened`
  (merge request); `updated` (`merge_request_updated`); `created` (comment); the
  verdict (review); `null` for a push. `number` is null for a push. `refs` is
  empty for anything but a push; `before`/`after` null for a created/deleted ref.
- `sender`, `{ "name" }` or `null`:
  - push: the pusher when known (the merger for a merge).
  - `merge_request` `opened`: the author (`host/login` for one imported by an
    external mirror); `merged`, `closed`, `reopened`, `updated`: whoever did it
    (over the API, the token's owner). `merged` or `closed` recorded from
    upstream by an external mirror: `null`.
  - `merge_request_updated`: the pusher (or the merger).
  - comment and review: its author.
  - issue: always `null` (the bus event carries no actor).
- `head_sha`: on `merge_request` and `merge_request_updated`, the source branch
  head when the event was raised; `null` if the branch or its fork is gone, and on
  every other event. `merge_commit_sha`: the commit a `merged` landed as; `null`
  on every other action and event. Both keys are always present.
- New `event` and `action` values are additive and keep schema 1; a change a
  receiver could trip on bumps `PAYLOAD_SCHEMA`.
- Only ids, names and shas: no titles, bodies, labels or tokens.
- `MAX_PAYLOAD_BYTES = 64 KiB`. A push whose refs don't fit keeps the leading
  refs (ref-name order) and sets `refs_truncated`; a body over the cap even
  without refs is not delivered (logged).
- The body is rendered once at enqueue and stored in the delivery; a retry or a
  redelivery sends the same bytes.

Request: `POST`, headers `Content-Type: application/json`,
`User-Agent: GitQuarry-Webhook`, `X-GitQuarry-Event`, `X-GitQuarry-Delivery`
(the delivery id), `X-GitQuarry-Timestamp` (Unix seconds),
`X-GitQuarry-Signature`, and `X-GitQuarry-Redelivery: true` on a manual redelivery.

Signature: `sha256=` + hex HMAC-SHA256, key = the secret, message =
`<timestamp>.<body>` (`delivery/sign.rs`). The timestamp is inside the MAC so a
receiver that rejects old timestamps rejects a replayed body.

Fixed v1 limits: `CONNECT_TIMEOUT` 5 s, `REQUEST_TIMEOUT` 10 s (whole request),
`RESOLVE_TIMEOUT` 5 s (a timeout is failure `dns`), `MAX_RESPONSE_READ` 4 KiB
(read and dropped; nothing of the answer is stored). Success is any 2xx.

Outcomes (`DeliveryFailure`, a fixed vocabulary, nothing a receiver or resolver
said is stored): `dns`, `connect`, `timeout`, `redirect` (any 3xx; never
followed), `http_status`, `request` are retried; `destination_refused` (URL no
longer passes `[webhooks]` or resolves to a forbidden address) is permanent;
`webhook_inactive` (disabled before sending) and `event_unsubscribed` (the
webhook no longer takes that event, and nobody asked for a redelivery) are
permanent and not counted against the webhook.

## Queue, retry, disable, redelivery

Enqueue (`Engine::consumer`): never blocks the emitter. Each event is queued by a
tracked task; at most `MAX_PENDING_ENQUEUES = 256` at once, an event past that is
dropped with a warning. For each active webhook of the repo subscribed to the
event kind, a `Delivery` is created (CAS `put` with no etag), its queue pointer
written, then the repo marked in `.conf/index/webhook-queues/`. A repo's active
subscriptions are cached `HOOKS_CACHE_TTL = 30 s`; any create, update, delete or
auto-disable in this process drops the cache at once (`hooks_changed`).

Worker (`Engine::run`): every `POLL_INTERVAL = 1 s` a pass over the repos known
due; at most `MAX_IN_FLIGHT = 8` sends per process and
`MAX_IN_FLIGHT_PER_HOST = 2` per destination host. Nothing is claimed once the
process drains.

Deleted repo: right before claiming an attempt the worker reads the repo's config
past the read cache (`worker::is_live`), and claims nothing if the repo is
deleted or has none. The deliveries stay `pending` with their attempts, and the
repo is looked at again every `RECOVERY_INTERVAL`. A restore lets them through on
the next pass of its own process (`queues_released`) and within a minute in the
others; a purge deletes them. An attempt already claimed when the repo is deleted
still goes out.

Claim and lease: sending an attempt first CASes the record with a random
non-zero `claim` token and `claimed_until_ms = now + CLAIM_LEASE (30 s)`, above
the longest attempt (`RESOLVE_TIMEOUT` + `REQUEST_TIMEOUT`). A lost CAS means
another worker has it. The outcome is written only if the record still carries
the worker's token; otherwise it is logged and dropped. A claim abandoned by a
crash expires and the attempt is due again.

Retry: `MAX_ATTEMPTS = 6`: the first at once, then after 10 s, 1 min, 10 min,
1 h, 6 h (`retry_delay`), each plus up to 10% random jitter. After the sixth
failed attempt the delivery is `failed`.

Auto-disable: a finished delivery updates the webhook by CAS (leaving
`updated_at` alone): success resets `consecutive_failures`; a failed delivery
adds one, and at `DISABLE_AFTER_FAILED_DELIVERIES = 20` the webhook becomes
inactive with `disabled_reason = "too many failed deliveries"`, an audit entry
`webhook.disabled` (actor `system`) and a warning. Reactivating through an edit
clears the count and the reason. Pending deliveries of an inactive webhook end
as `failed` / `webhook_inactive`.

Redelivery (`delivery::redeliver`, webui action `redeliver_webhook`): only a
finished delivery (`Pending` is refused). Same id and body, status back to
`pending`, attempts 0, due now, `redelivery = true`, signed with the webhook's
current secret. Rate limit: one per webhook per `REDELIVERY_INTERVAL = 10 s`,
kept in `StoredWebhook.redelivered_at_ms` by CAS so it holds across processes.
Refusals: webhook or delivery not found, pending, rate limited (with
`retry_after`), conflict after 5 CAS attempts.

## Restart recovery and multi-process behaviour

- Pending state is in the bucket (records plus queue pointers), not in memory.
  Each process keeps only which repos it knows to be due and when. It learns them
  from its own enqueues, from the recovery sweep (`Engine::recover`) over
  `.conf/index/webhook-queues/` at startup and every `RECOVERY_INTERVAL = 60 s`,
  and from a redelivery counter (`REQUEUES`) that makes the next pass re-read the
  index.
- A pass that finds a repo's queue empty trims deliveries to `KEEP_DELIVERIES`,
  removes webhook-less delivery directories, then removes the repo's index entry
  unless a pointer appeared meanwhile.
- Every delivery state change is a CAS on its record. Two processes over one
  bucket (blue/green overlap) therefore claim an attempt at most once; the lease
  expiry is the only way an attempt is retaken. A crash after a send but before
  the outcome is written can resend that attempt (at-least-once): receivers
  dedupe on `X-GitQuarry-Delivery`.
- Event emission is in-process: only the process that handled the push or the
  merge request, or that received the tracker's `POST /_internal/tracker/event`,
  enqueues. That process's pointers are visible to every other worker through the
  bucket.

## Permissions and audit

- Opening the webhooks tab (`?view=settings_webhooks`) and every webhook action
  need `can_manage_repo_settings`: Maintainer or above on the repo, or an
  instance admin. It and the required reviewers are the only settings sections
  a Maintainer may open (`require_repo_authority`); a private repo this refuses answers as if it didn't
  exist. Without a configured login, only the first-boot bootstrap grant.
- Actions (form `action`): `add_webhook`, `edit_webhook`, `rotate_webhook_secret`,
  `delete_webhook`, `redeliver_webhook`. The deliveries page is
  `?view=settings_webhooks&deliveries=<webhook>` and lists the newest
  `KEEP_DELIVERIES` without bodies.
- The domain functions are transport-agnostic: the caller checks permission and
  CSRF and writes the audit entry. Audit actions: `webhook.create`,
  `webhook.update`, `webhook.rotate_secret`, `webhook.delete` (detail: the
  webhook; never the secret or the URL), `webhook.redeliver`
  (`id=<webhook> delivery=<delivery>`), `webhook.disabled` (actor `system`).

## Failure modes and known gaps

- HTTPS delivery to a pinned IP (`resolve_to_addrs` plus certificate check
  against the host name) is not yet tested end to end; the delivery tests use
  `http://` with an allowed loopback CIDR. Task #374.
- The limit of 20 per repo is checked by listing, so two concurrent creates can
  both pass (documented on `domain::webhook::create`).
- `sender` is `null` for issue events (their bus events carry no actor) and for
  a merge request closed or merged upstream by an external mirror.
- `RepoEvent::Release` exists on the bus but `payload::kind` returns `None` for
  it. No per-user subscriptions or `@mentions`.
- No webhook management over the API or CLI yet; planned after 0.7.0 (kb #447).
- An event that arrives while the queue backlog is full (256) or whose body
  exceeds 64 KiB is dropped, logged, not retried.
- Blue/green overlap sends each attempt at most once through the CAS claims, but
  this is not tested with real processes (the tests use one engine and a fake
  clock).
- Disabling is by failed deliveries, not time: a receiver down for under 20
  events stays enabled.

## Decision log

- #178: webhooks are planned around a single internal event bus
  (`events::emit`) with several consumers; the code comments that cite
  `docs/webhooks-concept.md` mean this document.
- #361: the engine lives in core (no separate binary); the operator, not repo
  owners, decides which private destinations are reachable, through the
  `[webhooks]` allow lists, empty by default; the first release has manual
  redelivery only.
