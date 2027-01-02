# Webhooks

Webhook settings and the delivery format. The design rationale is in [webhooks-concept.md](webhooks-concept.md).

[Back to the README](../README.md)

A repo's webhooks are set up in its settings, webhooks tab, and stored in the
bucket under the repo (`repos/<uid>/webhooks`), sealed like everything else.
The repo's owners and maintainers (and instance admins) can open the tab and
manage them; anyone else is refused, and a private repo answers as if it
didn't exist to those who can't see it. A repo has at most 20 webhooks.
Everything but deleting one asks to confirm who is there, with the password, a
2FA code, a passkey or a new sign-in through OIDC.

Each webhook stores a destination URL, checked against `[webhooks]` when it is
saved (see Configuration), the events it is for (`push`, `issue`,
`merge_request`, `merge_request_updated`, `merge_request_comment`,
`merge_request_review`, at least one), whether it is active, who created it and
when, and a secret. Leave the secret field empty and the server generates one
(32 random bytes, 64 hex digits) and shows it once, on the page that answers
the create, sent `Cache-Control: no-store`: copy it then, it is never shown
again. It stays hidden until "show" is pressed; "copy" copies it without
showing it. A secret of your own is 16 to 128 printable ASCII characters without
spaces and is never shown back. After that the tab only says the secret is
configured; "rotate secret" replaces it with a new generated one, shown once
the same way. The list and the deliveries page name each destination by its
host alone, since the rest of a URL may be a credential. The full URL is hidden
behind "show" above the edit form, whose URL field keeps the stored one when
left blank.

Creating, editing, rotating and deleting are audited as `webhook.create`,
`webhook.update`, `webhook.rotate_secret` and `webhook.delete`, naming the
repo, the webhook id and the destination's host only, never its path, query
or secret. Rotating and deleting keep no copy of the old secret: the sealed
copy the storage keeps of a deleted entry is purged, and `gitquarry fsck
--archived-credentials` sweeps any left in `repos/*/webhooks`. A fork or a
repo created from a template starts without the source's webhooks; purging a
deleted repo removes them.

An API token [lists and deletes](api.md#webhooks) webhooks with `webhooks:read` and
`webhooks:write`, and never creates or changes one.

### Deliveries

Each event a webhook subscribes to becomes a delivery, stored sealed under
`repos/<uid>/webhook-deliveries/<webhook>/<delivery>` and sent by the server
itself, only to destinations the `[webhooks]` keys allow (see
[Configuration](configuration.md)); the destination is checked again before
every attempt. The "deliveries" link on a webhook's row opens its log
(`?view=settings_webhooks&deliveries=<id>`, same permission as the tab): the
newest 50 deliveries, newest first, older ones being deleted. Each row shows
when it was queued, the event, a "redelivery" marker, its status (pending,
succeeded, failed), the attempts made, the last HTTP status and duration in
ms, the last failure in words, the next attempt while pending, and the end of
the delivery id (the whole id on hover). The body sent, its signature, the
secret and the receiver's answer are never shown, and the failure is a fixed
code (`destination_refused`, `dns`, `connect`, `timeout`, `redirect`,
`http_status`, `request`, `webhook_inactive`,
`event_unsubscribed`), never text the receiver sent.

A 2xx answer is a success. Anything else is a failure: a 3xx too (redirects
are never followed), a connection that fails or takes more than 5 s, or a
request that takes more than 10 s. At most 4 KiB of the answer is read, and
none of it is kept. A failed attempt is retried after 10 s, 1 min, 10 min,
1 h and 6 h, each with up to 10% added at random: 6 attempts in all, after
which the delivery is failed. A destination the server no longer allows, or
whose name now resolves to a forbidden address, fails at once without being
contacted or retried. A delivery whose webhook was deactivated before it went
out fails as `webhook_inactive` and doesn't count against it; one whose event
the webhook has stopped subscribing to fails as `event_unsubscribed` in the same
way, unless it was redelivered by hand. After 20 failed
deliveries in a row (a success resets the count) the webhook is disabled with
the reason "too many failed deliveries", audited as `webhook.disabled` by
`system`; ticking "active" again and saving re-enables it and resets the
count.

Nothing is sent for a deleted repo, except an attempt already on its way when it
is deleted. What was pending, retries included, waits: restoring the repo sends
it, purging it deletes it.

"Redeliver", on a finished delivery, queues it again: same id, same body, a
fresh 6 attempts starting now, signed with the webhook's current secret and
sent with `X-GitQuarry-Redelivery: true`. One redelivery per webhook every
10 s; it is audited as `webhook.redeliver` with the webhook and delivery ids
only.

Each attempt is a `POST` with these headers:

| Header | Value |
|---|---|
| `Content-Type` | `application/json` |
| `User-Agent` | `GitQuarry-Webhook` |
| `X-GitQuarry-Event` | `push`, `issue`, `merge_request`, `merge_request_updated`, `merge_request_comment` or `merge_request_review` |
| `X-GitQuarry-Delivery` | the delivery id (a UUIDv7), the same on every attempt and redelivery |
| `X-GitQuarry-Timestamp` | Unix seconds when this attempt was sent |
| `X-GitQuarry-Signature` | `sha256=` and the hex HMAC-SHA256, keyed by the secret, of `<timestamp>.<body>` |
| `X-GitQuarry-Redelivery` | `true`, only on a redelivery |

The timestamp is inside the signature, so a receiver that refuses old
timestamps also refuses a replayed body; the delivery id lets it drop a
delivery it already handled. Every attempt, retries and redeliveries
included, is signed afresh with the time it is sent, so a receiver can keep
its window short: refuse a timestamp more than 5 minutes from its own clock,
and remember the delivery ids it saw for at least that long. Verifying in
Python:

```python
import hashlib
import hmac
import time

def verify(secret: bytes, headers, body: bytes, window: int = 300) -> bool:
    ts = headers["X-GitQuarry-Timestamp"].encode()
    if abs(time.time() - int(ts)) > window:
        return False
    expected = "sha256=" + hmac.new(secret, ts + b"." + body, hashlib.sha256).hexdigest()
    return hmac.compare_digest(expected, headers["X-GitQuarry-Signature"])
```

The body is JSON, schema 1, at most 64 KiB, every key always present except the optional
`head_sha` and `merge_commit_sha`, which are omitted (never `null`) when unknown:

```json
{
  "schema": 1,
  "event": "push",
  "action": null,
  "repository": { "uid": "<32 hex>", "path": "alice/proj" },
  "sender": { "name": "alice" },
  "number": null,
  "refs": [ { "ref": "refs/heads/main", "before": "<sha>", "after": "<sha>" } ],
  "refs_truncated": false
}
```

v1 sends ids, names, numbers and shas only, never titles, bodies or labels: a
receiver that wants more fetches it with its own credentials. `action` is
`opened`, `closed` or `reopened` for an issue; `opened`, `updated`, `merged`,
`closed` or `reopened` for a merge request; `updated` for
`merge_request_updated`; `created` for a merge request
comment (on the thread or on a diff line); the verdict (`approved`,
`changes_requested`, `commented`) for a merge request review; and `null` for a
push. `number` is the issue or merge request number, `null` for a push;
`refs` is empty for anything but a push, and `before`/`after` are `null` for a
ref the push created or deleted (a branch or tag created has `before: null`,
one deleted `after: null`). `sender` is the pusher when known; for a merge
request, whoever acted: its author when it is opened (`host/login` for one
imported by an external mirror), whoever merged, closed, reopened or edited it
(over the API, the token's owner), and the pusher (or the merger) on a
`merge_request_updated`; the author of a comment or review; and `null` for
issue events and for a close or merge an external mirror recorded from
upstream.

A confidential issue sends nothing: neither when it is opened, closed or reopened,
by hand or by merging a merge request, nor when it is made confidential or public.

On a `merge_request` or `merge_request_updated` event, `head_sha` is the head
of the source branch when the event was raised (omitted if that branch or its
fork is gone) and `merge_commit_sha` is the commit a `merged` landed as; both
are omitted on every other event, and `merge_commit_sha` on every other action.
Receivers must treat both as optional; adding them did not change `schema`.
A `merge_request` `updated` is an edit of its title, description, labels,
assignees, reviewers or milestone. Commits reaching the source branch of an
open merge request (a push over ssh or HTTP, `POST
/_api/v1/repos/{uid}/commits`, or a merge in GitQuarry into that branch), from
the same repo or from a fork, send one `merge_request_updated` event, action
`updated`, per merge request with the new `head_sha`; a closed or merged one
sends nothing, and neither does deleting the branch. It goes only to webhooks
subscribed to `merge_request_updated`, never to those subscribed to
`merge_request` alone, and a webhook subscribed to both gets it once. A merge
in GitQuarry also sends a `push` of its target branch, `sender` the merger,
`before` the old tip and `after` the merge commit, as if the merger had pushed
it. Marking a merge request draft or ready and editing or deleting a comment
send nothing. A push
whose refs don't fit in 64 KiB keeps those that do, in ref-name order, and
sets `refs_truncated`.

