# HTTP API

Personal access tokens, the `/_api/v1` resources, search, committing, discovery, batch reads, error codes, rate limits and paging. The command-line client is in [cli.md](cli.md).

[Back to the README](../README.md)

## Personal access tokens

`/_account/pat`, or `gitquarry token create` on the server, mints two kinds of token, each refused where the other
works: git tokens clone and push over HTTPS, API tokens work on `/_api/v1`
and `/_packages/*`. An API token carries permissions, a ceiling per repo, group or
personal namespace, and optional paths. The page starts from a use (clone and push,
read-only CI, `gq`, creating repos, an agent that creates its own, publishing
packages or releases, reviewing) and offers every [permission](#what-a-token-may-do) your
account can reach, one control per resource, with the sensitive and administration ones
marked. It offers the repos you hold a permission on, and your groups and personal
namespace, whose repos created later are included. A repo or group gets the ceiling you
choose, or the one the permissions need. Nothing comes chosen, and the page says what
the token will be able to do, its class and how you will confirm it is you before you
save it. It works without JavaScript. The `:read` permissions are how a token is kept
to reading. `repo:write` never merges (see [Merging](#merging) below).
`account:*` reaches the owner's own account and tokens, and reads their groups
without changing them (see [Managing groups](#managing-groups));
`admin:*` every user, group and token, and only while the owner is an
instance admin: the check is made on each request, so a demoted admin's
tokens lose it at once. Neither needs a repo, and neither reaches into a
repo. `admin:*` stands for three permissions, each over its own area only (see
[Administering the instance](#administering-the-instance)).

Git and Git LFS over HTTPS take a git token, or a federation token from
`/_account/tokens`, in either field of the credentials they ask for: as the
password, with the username of the token's owner spelled exactly as it is, or
as the username, with any password or none. A token next to somebody else's
username is refused like an unknown one, except next to `x-access-token`, the
username GitHub's convention uses, which goes with anybody's token: mirrors send
it, so a mirror can publish to another GitQuarry. An account with two-factor
authentication on can use its tokens this way; its password is refused.

```sh
git clone https://alice@git.example.com/alice/proj.git   # paste the token as the password
```

### Logging in from a program

`gq auth login --web` gets an API token its user approves in the browser. These are
the two requests it makes, which take no credential. They take JSON, answer
[errors](#api-errors) as the API does, and exist only with the web UI on:

| Request | What it does |
| --- | --- |
| `POST /_login/gq` `{"challenge", "use", "repos", "groups", "device"}` | Starts a login. `challenge` is the SHA-256, in lowercase hex, of a random verifier the program keeps to itself. `use` is `gq`, `create`, `agent`, `packages`, `review` or `release`; it, and `repos` and `groups` (optional, 20 names each at most), only fill the page in. `device` (optional) is the host name the page shows. Answers `{code, confirmation, expires_in, interval}`, the last two in seconds |
| `POST /_login/gq/token` `{"code", "verifier"}` | What became of it, to be asked every `interval` seconds: `{"status": "pending"}`, `{"status": "denied"}`, or once, when it is approved, `{"status": "approved", token, token_uid, label, user, expires_at}`. `404` when it expired, was collected or never was, and for a verifier that isn't its own |

The user approves it on `/_account/pat/authorize?code=CODE`, signed in, typing the
`confirmation` and confirming their identity as for any new token. The program shows
the confirmation and never puts it in the address: whoever only follows a link
hasn't got it.

A login waits 10 minutes to be approved, and an approved one 2 minutes to be
collected. No token exists before that, and signing out of every session in between
cancels it. Five wrong confirmations end a login. One client address may start 10 a
minute, have 30 waiting and get 20 codes wrong a minute; past that the answer is
`429` with `Retry-After`. Behind a reverse proxy set `trust_forwarded_for`, or
everybody shares those limits. The logins under way are in the memory of the server's
process: a restart ends them, and with several processes behind one address the
program and the browser have to reach the same one.

### What a token may do

The API names what a token may do by permissions, each a resource and a level. An
answer has them as `permissions`, `{"contents": "write", "issues": "read"}` being
`contents:write` and `issues:read`. `write` includes `read`.

| Permission | What it reaches |
| --- | --- |
| `contents:read`, `contents:write` | The repo, its code, history and search; commits |
| `refs:write` | [Creating and deleting branches and tags](#branches-and-tags) |
| `merge_requests:read`, `merge_requests:write` | Merge requests, comments and reviews; never merging |
| `merge:write` | [Merging](#merging), with `merge_requests:read` |
| `releases:read`, `releases:write` | Releases and their assets |
| `issues:read`, `issues:write` | The issue tracker, board and milestones |
| `confidential_issues:read`, `confidential_issues:write` | The [confidential issues](#the-issue-tracker) of that tracker, together with `issues` |
| `fork:write` | Forking, with `contents:read` |
| `settings:write` | The repo's description, making it private and archiving it |
| `rules:write` | Its [rules and default branch](#rules-and-default-branch), to read and to change |
| `tracker_settings:write` | The [labels, states, priorities and kinds](#what-issues-can-be) of its issues and the board's columns, to read and to change; changing states, priorities or kinds takes `issues:write` and `confidential_issues:write` too |
| `webhooks:read`, `webhooks:write` | The repo's [webhooks](#webhooks), to list and to delete |
| `members:read`, `members:write` | [Who was given access](#who-has-access) to the repo, to list and to change up to developer |
| `repo:create` | [Creating repos](#creating-repos) |
| `packages:read`, `packages:write` | [Packages](#packages) of the owner's namespaces, or of some of them |
| `profile:read`, `profile:write` | The owner's own account |
| `tokens:read`, `tokens:write` | The owner's own tokens |
| `groups:read`, `groups:write` | The groups the owner is in; [managing them](#managing-groups) |
| `admin_*` | [Administering the instance](#administering-the-instance) |

Tokens made up to 0.8.0 have scopes instead, and `gitquarry token create` and
`PATCH` still take those names until 0.10.0. Each stands for these permissions, which is
what every answer shows; a token made with one works as it did:

| Scope | Permissions |
| --- | --- |
| `repo:read` | `contents:read`, `merge_requests:read`, `releases:read` |
| `repo:write` | `contents:write`, `merge_requests:write`, `releases:write`, `fork:write` |
| `repo:merge` | Those of `repo:read`, and `merge:write` |
| `repo:admin` | Those of `repo:write`, and `merge:write`, `settings:write` and `repo:create` in any namespace (for an instance admin) |
| `repo:create` | `repo:create` in the owner's namespaces |
| `tracker:read`, `tracker:write` | `issues:read`, `issues:write` |
| `packages:read`, `packages:write` | The same |
| `account:read`, `account:write` | `profile` and `tokens` at that level, and `groups:read` |
| `admin:read`, `admin:write` | `admin_users`, `admin_groups` and `admin_tokens` at that level |

A ceiling on a repo is `reporter` at least: `guest` opened nothing and is refused in a
new token or an edit. A token that already has one keeps it, and it still opens nothing.

### Merging

Merging a merge request, a dry run included, needs `merge:write`
(`repo:merge` or `repo:admin` among the scopes), a ceiling of developer or more on the repo, and developer from
the token's owner. `repo:write` does not include it, so a token for an agent
can commit to a feature branch and open a merge request that somebody else
merges. `repo:merge` reads the repo and merges, and writes nothing else: a
token that also commits, comments or reviews needs `repo:write` too.

Before this scope existed `repo:write` could merge. A token created then keeps
its scopes, so it no longer merges: that is `forbidden`, with a hint naming
`merge:write`. Where merging is wanted, [edit the token](#editing-a-token) and
give it `repo:merge`.

What withholding `repo:merge` does not stop:

- `POST .../commits` never writes to the default branch or a protected one,
  but `repo:write` does write to any other branch. Protect a branch that
  merge requests target if it isn't the default one.
- A review with `repo:write` counts as its owner's, so it can be the approval
  a merge request was waiting for.
- API tokens are refused by git, but a git token or an SSH key pushes with its
  own rules, and a federation token created with "merge" merges through `/_api/pulls`.
  Don't hand those to an agent that must not merge.

### Creating repos

`repo:create` makes empty repos and does nothing else: a token with only that
scope names no repo, and reads and changes none, not even those it creates.

- It creates in its owner's personal namespace and in the groups they own, or
  own through a group they are inside of, checked on each request. An owner who
  stops owning a group leaves the token with nothing to create there. Being an
  instance admin adds no namespace.
- It can be held to some of those when it is made: on `/_account/pat` with "only
  in these", or with `--create-in` in `gitquarry token create`. A group includes
  those inside it. A place is the group or account itself, not its name: a new
  group with the name of a deleted one isn't it.
- Any other namespace is `forbidden`, the same whether it exists or not.
- It can be let add the repos it creates to itself ("it may add the repos it
  creates to itself", or `--add-created`), with `POST /_api/v1/tokens/self/repos`.
  Then its other permissions work on them, and it needs no repo to begin with: an agent
  that makes its own repos and touches nothing else.
- A token that also reaches the group or personal namespace a repo is created in
  has that repo at once, as every other there.

`GET /_api/v1/whoami` and `/tokens` say it in `create_in`: `null` for nowhere,
`"own"` for wherever its owner may, `{"listed": [uid...]}` for the chosen places
and `"instance"` for the older way below. `adds_created` says whether it adds what
it creates.

`repo:admin` alone still creates as it always did: in any namespace, and only while
the token's owner is an instance admin. A token made for anybody else gets the rest
of `repo:admin` without `repo:create`, and renewing or editing an older one, or
making its owner an instance admin, takes it off ([Lifetime](#lifetime)). The
owner of a group gets nothing new from a token with it. A token with both creates where `repo:create` lets it.

On the web anybody signed in creates repos on `/_new`, in the same places as with
`repo:create`, and an instance admin in any.

### Managing groups

Creating a subgroup, editing a group's description and adding, changing or
removing its members need the `groups:write` permission, and an owner of the
group or of one it is inside. An instance admin does the first two with
`admin_groups:write`, but not the members.

No token gives power in a group. It gives a role up to `developer`, and doesn't
change or remove a `maintainer` or an `owner`, nor remove a user whose default
permission would then give them more than `developer`. Those are `forbidden`: an
owner of the group or an instance admin does them on `/_groups`, which asks to
confirm who they are.

No scope includes `groups:write`. `account:write` used to manage every group its
owner runs, and so could make anybody an owner of them and reach repos the token
doesn't name. It now only reads them, in every token, those created before
included: the rest is `forbidden`, with a hint naming `groups:write`.

A token has `groups:write` over all the groups its owner runs, or over chosen
ones and those inside them; the others are `not_found` to it. No page or command
gives it yet, and a token gives another only what it has itself, so for now a group's owner manages it on `/_groups`.

### Administering the instance

Each of these reaches only what it names, and only while the token's owner is an
instance admin, which every request checks:

| Permission | What it reaches |
| --- | --- |
| `admin_users:read` | Every user, with their account |
| `admin_users:write` | Also creates users and sets their storage quota |
| `admin_groups:read` | Every group |
| `admin_groups:write` | Also creates top-level groups and subgroups, and sets the description and storage quota of any; never its members |
| `admin_tokens:read` | Everyone's tokens, never a secret |
| `admin_tokens:write` | Also revokes any, and gives less access or time to those the calling token covers |
| `admin_audit:read` | The instance's [audit log](#audit-log) |

`admin:read` stands for the first, third and fifth, and `admin:write` for all but
the last: no token made with either reads the audit log. No page or command gives
one of these alone, nor `admin_audit:read`, yet; a token with one of the others can
[give it to another](#editing-a-token) by itself.

Only the token of an instance admin is given any of them, wherever it is made or
edited. A token that had one before its owner stopped being an admin keeps it, and it
does nothing meanwhile.

No token deletes a user or a group or makes an instance admin: that is done on
`/_users` and `/_groups`, which confirm who you are.

### Lifetime

How long a token may live depends on the most powerful thing it can do:

| Token with | Default | Maximum | `[api]` key |
| --- | --- | --- | --- |
| `admin:read`, `admin:write` or any `admin_*` | 30 days | 30 days | `max_admin_token_lifetime_days` |
| `repo:admin`, `repo:create`, `groups:write` or `confidential_issues:*` | 30 days | 90 days | `max_sensitive_token_lifetime_days` |
| anything else, git tokens included | 90 days | 365 days | `max_token_lifetime_days` |

The maximum holds wherever an expiry is set: creating a token on
`/_account/pat` or with `gitquarry token create`, renewing it, and editing it.
Asking for more is refused, and the default becomes the maximum when that is
lower. No key may be higher than the one below it in the table: the server
doesn't start with one that is, and one left out is lowered to it. Only
`max_token_lifetime_days` takes `0`, which lifts that maximum and allows "no
expiry"; tokens in the first two rows always expire.

A token keeps the expiry it has when a maximum is set or lowered, or an update
brings one: it goes on working until then, and tokens minted before 0.7.0 never
expire unless revoked. The maximum reaches it the next time it is renewed, or
edited to last another time or to get more access. A renewal can then bring its
expiry forward, and is refused once the maximum has passed since it was created.

### How many

An account has at most 100 tokens, git and API ones together. The next one is
refused on `/_account/pat` and by `gitquarry token create` until one is revoked:
there, with `DELETE /_api/v1/tokens/{token_uid}` or `gq token revoke UID`, or with
`gitquarry token revoke UID --user NAME` on the server. An account that already had more
keeps them, and gets no other until it is below 100. Federation tokens aren't counted.

An expired token stays listed, and counts, for 90 days. Then the server deletes it
and says so in the audit log (`pat.expire`, by `system`).

### Renewing and revoking

On the server, `gitquarry token renew UID --user NAME` renews any account's token,
under the same maxima and limits as below.

A token manages its own lifetime through the API, with no particular permission:

| Request | What it does |
| --- | --- |
| `POST /_api/v1/tokens/self/renew` `{"days": N}` | Sets the calling token's expiry to N days from now (the default above if left out); more than its maximum is `invalid_parameter`. Under a maximum, never past the token's creation plus that maximum: more days than that is `forbidden`, the default stops there. Changes nothing else about the token. Answers `{token_uid, previous_expires_at, expires_at, max_lifetime_days}`, the last being its maximum |
| `DELETE /_api/v1/tokens/self` | Revokes the calling token; its next request gets the same `invalid_token` an unknown secret gets. Answers `{token_uid, label}` |

Both take `?dry_run=true` and `Idempotency-Key` like every write, and are
recorded in the audit log (`pat.renew`, `pat.revoke`; a renewal also in the
token's own trail). An expired token can't renew itself: mint a new one. Nor
does a token whose expiry was brought forward renew itself past that date, nor
one that another token renewed or gave more to, past the expiry that other token
had then (see [Editing a token](#editing-a-token)).

When somebody stops being an instance admin, on `/_users` or with `gitquarry user
admin set NAME off`, every token of theirs with any `admin_*` permission (or the
older `admin:read` or `admin:write`), or with `create_in` `"instance"` (which
[`repo:admin`](#creating-repos) gives), is revoked whole, whatever else it could do,
and each is in the audit log as `pat.revoke`. If one can't be revoked, neither
works meanwhile, and `admin set NAME off` again retries. Those left are revoked
before their owner is made an instance admin again. Their other tokens stay.

When somebody is made an instance admin, their older tokens with `create_in`
`"instance"` from [`repo:admin`](#creating-repos) lose it, together with
`repo:create`, and keep the rest: it did nothing until then, and would start to
create repos in any namespace. Each is in the audit log as `pat.edit`. If one
can't be changed, its owner isn't made an admin; make the change again to retry.
To create repos in any namespace, make a new token afterwards.

While its owner isn't an instance admin, a token with any `admin_*` permission,
or with `create_in` `"instance"`, isn't renewed, by itself or by another token:
it is `forbidden`. It keeps working for everything else, can be revoked, and can
be edited to take those off. The exception is `create_in` `"instance"` that comes
from [`repo:admin`](#creating-repos) (the token also has `settings:write`), which
releases up to 0.8.0 put in every owner's such token and which does nothing for them: the renewal goes
through and takes it off, together with `repo:create`, and the audit log says so
(`create_in: instance -> none`).

The owner's other tokens, and for an instance admin everyone's, are managed
through the API too:

| Request | What it does |
| --- | --- |
| `GET /_api/v1/tokens` | The owner's tokens, git and API, this one marked `current` (`tokens:read`) |
| `GET /_api/v1/users/{user_uid}/tokens` | One user's tokens: your own with `tokens:read`, anyone's for an admin with `admin_tokens:read` |
| `PATCH /_api/v1/tokens/{token_uid}` `{"label", "permissions", "repos", "namespaces", "expires_days", ...}` | Change one of your own tokens (`tokens:write`) that has no more than the calling token, and give it no more than that; an admin with `admin_tokens:write` gives less access or time to anyone's that the calling token covers (see [Editing a token](#editing-a-token)) |
| `GET`, `DELETE /_api/v1/tokens/{token_uid}` | One token; revoke it (your own with `tokens:write`, anyone's for an admin with `admin_tokens:write`) |
| `POST /_api/v1/tokens/{token_uid}/renew` `{"days": N}` | Renew another token of yours (`tokens:write`), only one that reaches no further than the calling token: no permission that its own don't include (`contents:write` includes `contents:read`), and no repo, place, higher ceiling or path outside its own. Never past the calling token's expiry: more days than that is `forbidden`, and so is a renewal without `days` of a token that already lasts longer; otherwise the default stops there. After it, no token renews the other past that date, itself included. An expired token is never renewed |

A token answer has `owner_uid`, `label`, `kind` (`git` or `api`), `permissions`
([what it may do](#what-a-token-may-do), `null` for a git token), `class` (`normal`,
`sensitive` or `administration`, which decides its [lifetime](#lifetime)), `repos` (`[{repo_uid, ceiling, paths}]`), `namespaces` (`[{uid, ceiling}]`, the
[places](#groups-and-personal-namespaces) it covers), `expires_at`, `last_used_at` and
`current`, `create_in` and `adds_created` ([creating repos](#creating-repos)),
`groups` and `packages_in` (where those permissions are held: `"own"` for wherever the
owner reaches, `{"listed": [uid...]}` for some, `null` for nowhere), and
never a secret or hash. `whoami` has the same in `token`, and the repos the token
names, a page at a time, in `repos`. Neither has `scopes` any more. Another user's token is the same
`not_found` as a missing one unless an admin with `admin_tokens:read` asks.

Under a maximum, renewing can't keep a token alive for good: however often
it renews, it expires at the latest its maximum after it was created, and a
token whose stored record has no creation time can't renew at all. Past that
it answers `forbidden`, and the way on is a new token from `/_account/pat` or
`gitquarry token create`.
With `max_token_lifetime_days = 0` (no maximum), each renewal of a token that
administers nothing is bounded only by the days it asks for, so one that keeps
renewing never expires: leave the key out, or set a number, to keep a ceiling
on every token. The other two maxima hold all the same, counted from creation.

### Groups and personal namespaces

A git or API token can cover places as well as repos: groups its owner is a
member of, and their own personal namespace, up to 32, each with a ceiling of
`reporter` or more. `gitquarry token create --group` and `token edit --group` or
`--add-group` select them on the server, and a `PATCH` does, for a token that already
covers it; no page does yet. What follows is how a token that has one behaves.

- It covers every repo in the place, in its subgroups too, those created there
  or moved in later included. A repo that leaves stops being covered at once.
- On each repo it has the lower of the ceiling and what its owner can do there at
  that moment. An owner who leaves the group leaves the token with nothing in it,
  even on repos they were given one by one: name those repos for that.
- A place is the group or account itself, not its name. A new group with the name
  of a deleted one isn't covered, and a repo counts only while it belongs to the
  group or account whose name it is under.
- If a place holds another that the token also covers, the closest one's ceiling
  counts, and it can't be the lower.
- A repo that is both named and in a place has the higher ceiling of the two. One
  named for some paths can't be in a place of the same token when they are given.
  If it is moved into one later, the token keeps to those paths, at the repo's own
  ceiling: the place adds nothing there. Taking such a repo off a token that covers
  any place counts as giving it more, since the place may open all of it.

### Packages

`packages:read` downloads from the registry (`/_packages/*`), and `packages:write`
publishes and deletes too. `packages_in` says in which namespaces:

- `{"listed": [uid...]}` keeps the token to those, up to 32: groups its owner is a
  member of, each with the groups inside it, and the owner's own uid for their
  personal namespace. In any other, reading, publishing and deleting are answered as
  in a namespace that doesn't exist.
- `"own"` is every namespace the owner reaches, groups they join later included.

A token that gets packages has to say which: the page and `gitquarry token create` ask for it
(`--packages-in`, or `--packages-anywhere`), and so does a `PATCH`, in `packages_in`,
also with the older `scopes` names. Either way the token does no more than its
owner can there at that moment: reporter to download, developer to publish, maintainer
to delete. A listed namespace is the group or account itself, not its name: a new group
with the name of a deleted one is not in the list. A publish whose token is
revoked or loses the namespace before it finishes is refused.

A token made before `packages_in` existed has `"own"`, and nothing narrows it by itself: with
`packages:write` it still publishes in every namespace where its owner is a developer,
and deletes where they are a maintainer. `gitquarry token list` and
`GET /_api/v1/tokens` show which ones have it. To keep one to some namespaces,
[edit it](#editing-a-token); its secret stays the same.

### Editing a token

A token's label, repos, paths, permissions and expiry can be changed without making
a new one. The secret stays the same and is never shown again, so whatever uses
the token goes on working with the new terms, which count from the next
request, as a revocation does. A git token never becomes an API one, nor the
reverse, and an expired or revoked token is never brought back.

An edit that gives the token more than it has (a permission, a repo, a higher
ceiling, a path outside its own, a later expiry) gives it to anyone who copied
the secret too. If it may have leaked, revoke it instead.

| Where | What it may change |
| --- | --- |
| `/_account/pat` | Everything, on your own tokens. Giving more, like creating a token there, asks you to confirm who you are: with your password or a 2FA code, or, for an account with neither, with a passkey or by signing in through OIDC again if that was more than 5 minutes ago |
| `gitquarry token edit` on the server | Everything, on any account's. Giving more needs `--yes` |
| `PATCH /_api/v1/tokens/{token_uid}`, `gq token edit` | Everything, on the owner's own API tokens that have no more than the calling token, with `tokens:write`. The calling token takes from itself with none. Giving more only goes as far as the calling token does (see below) |

A bearer token doesn't prove who sends it, so through the API a token edits
another, even to take from it or only to rename it, when it has every permission,
repo, ceiling and path the other has, and is `forbidden` otherwise. An API token
never covers a git token, so neither the API nor `gq` narrows, shortens or
renames one: do it on `/_account/pat` or with `gitquarry token edit`. A repo or
subgroup inside a group the calling token covers counts as its own, for its packages too; a whole group
never does because its repos are named one by one. Revoking
doesn't take covering: `tokens:write` revokes any token of yours, and
`admin_tokens:write` anyone's.

To give the other more, all of this must hold too:

- It has `tokens:write`, and both tokens are the same user's.
- It has every permission, repo, ceiling and path the other ends up with, not just
  the ones added.
- The other ends up expiring no later than it does. A token given more access
  or more time can't be renewed past that date either, not even by itself.
- The other isn't taken past a date an earlier edit or renewal set as its latest,
  nor given time past its creation plus its maximum, as in a renewal.
- It isn't the same token: none gives itself more.

An instance admin gives another user's token less access or less time through
the API with `admin_tokens:write`, never more, nor another label, and only if the
calling token covers it as above; one it doesn't, it can revoke. In a
`PATCH`, what isn't sent stays as it is, and these take the place of all there was:

- `permissions`, as an answer has them. One left out takes with it where it was held.
  Refused for a git token.
- `create_in`, `groups` and `packages_in`, as an answer has them: where `repo:create`,
  `groups` and `packages` are held, needed when the token gets the permission.
  `packages_in` [names](#packages) groups its owner is in and the owner themselves.
  `"instance"` in `create_in` is only for the token of an instance admin. `adds_created` is `true` or `false`.
- `repos`, each `{"repo_uid", "ceiling", "paths"}`: without `paths` it keeps the list it
  has, and `null` is the whole repo.
- `namespaces`, each `{"uid", "ceiling"}`: the [places](#groups-and-personal-namespaces)
  whose repos it covers, at most 32.

`scopes`, with the older names, still works instead of `permissions` and the fields
that go with it, not together with them but for `packages_in`: the names say nothing of
whose packages, so a token that gets packages by them needs it. It is read as the permissions in the table
[above](#what-a-token-may-do), a token held to some groups or namespaces stays held to
them, and the answer has a `Warning: 299` header: it goes away in 0.10.0. An answer
replayed for its `Idempotency-Key` doesn't repeat that header.

While the token's owner isn't an instance admin, an edit gives no more time to
one with `admin_*` permissions (narrowing it, or taking them off, is allowed).
One with `create_in` `"instance"` is refused whatever the edit changes unless it
takes that off, except when it comes from `repo:admin`: then any edit takes it
off, with `repo:create`, as a renewal does.

An edit answers
the token as `GET` does, and takes `If-Match`, `?dry_run=true` and
`Idempotency-Key`.

The limits of a new token hold for an edited one. A later expiry never passes
the token's creation plus `max_token_lifetime_days`, as in a renewal. A token
without an expiry, or with one past that maximum, gets a new one in the same
edit that gives it more access. More days than the maximum of what the token
can do after the edit are refused, even if it lasted longer before. For a token
that can administer something, that maximum (30 or 90 days, see
[Lifetime](#lifetime)) counts from the edit when its owner confirms who they
are or the operator makes it; if the edit gives it anything more and chooses no
lifetime, a later expiry is brought forward to it. An edit that only takes
access or changes the label leaves the expiry as it is.

An edit that brings the expiry forward also sets the latest the token can be
renewed until, by itself or by another token: more days than that are
`forbidden`, and the default stops there. Another token that renews it or gives
it more access or time sets that date too, to its own expiry. Only its owner, confirming who they
are on `/_account/pat`, or `gitquarry token edit --yes` takes it further, which
lifts the limit. A repo taken off a
token that created it can't be added back by the token itself.

`updated_at` tells when a token was last edited, renewed or given a repo it
created. The audit log keeps each token made as `pat.create`, each edit as `pat.edit`
and each renewal as `pat.renew`. All three say who made it: the calling token
(`by=token:UID`), the operator, or what the owner confirmed who they are with;
and, after `grant:`, all the token can do from then on: its permissions, repos,
paths, groups and namespaces, where it creates repos, its class and its expiry.
The last two also say what every field that changed was and is, and whether the
token got more. None ever holds the token or its hash.

## API resources

`/_api/v1` addresses a repo by its `uid`, which a rename or move never
changes, and everything in a repo below it:

| Request | What it does |
| --- | --- |
| `GET`, `PATCH /_api/v1/repos/{uid}` | The repo; its description, visibility, archived flag. A token may make a repo private or archive it, never the other way round: another visibility, or unarchiving, is `403 forbidden` and done in the repo's settings on the web, which confirm who you are |
| `GET`, `PATCH /_api/v1/repos/{uid}/rules` | Its protected branches and tags, required signatures and reviewers, LFS limit, topics and template flag (`rules:write`, [below](#rules-and-default-branch)) |
| `PATCH /_api/v1/repos/{uid}/default-branch` `{default_branch}` | Change its default branch (`rules:write`, by [an owner](#rules-and-default-branch)) |
| `GET /_api/v1/repos/{uid}/webhooks`, `DELETE .../webhooks/{id}` | Its webhooks; delete one (`webhooks:read`, `webhooks:write`, [below](#webhooks)) |
| `GET`, `POST /_api/v1/repos/{uid}/members` `{user, role}` | Who was given access to it; give it to a user (`members:read`, `members:write`, [below](#who-has-access)) |
| `PATCH`, `DELETE /_api/v1/repos/{uid}/members/{user_uid}` `{role}` | Change a member's role, take it away (`members:write`) |
| `POST /_api/v1/repos/{uid}/forks` | Fork it, within the owner's storage quota and the instance's `max_repos_per_account` (`403 forbidden` past either) |
| `GET /_api/v1/repos/{uid}/{tree,blob,commits,diff,search}` | Read it at `?rev=`, with `path`, `base`, `q` and the rest as query parameters |
| `POST /_api/v1/repos/{uid}/commits` | Commit file changes to a branch that is neither the default one nor protected (see below) |
| `POST /_api/v1/repos/{uid}/{branches,tags}` `{name, target}` | Create a branch or a tag (`refs:write`, [below](#branches-and-tags)) |
| `DELETE /_api/v1/repos/{uid}/branches/{branch}`, `.../tags/{tag}` `{sha}` | Delete one (`refs:write`) |
| `GET`, `POST /_api/v1/repos/{uid}/merges` | List merge requests (`?status=`, `?q=`), open one (from a fork: `source_repo` is its uid) |
| `GET`, `PATCH /_api/v1/repos/{uid}/merges/{number}` | One merge request; edit its title, description, labels, assignees, reviewers |
| `GET /_api/v1/repos/{uid}/merges/{number}/comments` | Its comments, oldest first |
| `GET /_api/v1/repos/{uid}/merges/{number}/reviews` | Its reviews, oldest first |
| `GET /_api/v1/repos/{uid}/merges/{number}/diff` | What it changes, from the merge base, for a fork too (`?path=`) |
| `POST /_api/v1/repos/{uid}/merges/{number}/{comments,reviews}` | Comment, review |
| `GET`, `POST /_api/v1/repos/{uid}/merges/{number}/issues` | The issues it is linked to and those its text closes; link and unlink them, choosing which ones the merge closes (below) |
| `POST /_api/v1/repos/{uid}/merges/{number}/merge` | Merge it (`merge:write`) |
| `POST /_api/v1/repos/{uid}/merges/{number}/{close,reopen,ready,draft}` | Change its state |
| `GET`, `POST /_api/v1/repos/{uid}/releases` | List releases (drafts only for a token that could publish them), create one, creating its tag at `target` when missing (a protected one [as here](#branches-and-tags)) |
| `GET`, `PATCH`, `DELETE /_api/v1/repos/{uid}/releases/{tag}` | One release; edit its title, notes, draft and prerelease flags; delete it and its assets (the tag stays) |
| `POST /_api/v1/repos/{uid}/releases/{tag}/assets?name=` | Upload the request body as an asset, streamed, up to 2 GiB and within the owner's storage quota (`403 forbidden` past it) |
| `GET`, `DELETE /_api/v1/repos/{uid}/releases/{tag}/assets/{name}` | Download an asset, delete it |
| `POST /_api/v1/tokens/self/repos` `{"repos": [uid...], "ceiling"}` | Add repos this token created or forked to those it names (`adds_created`, [an option](#creating-repos) of `repo:create`; 32 per request, 256 per token; a repeat changes nothing) |

Users and groups, by uid, with the web UI's rules (`/_users`, `/_groups`).
The `admin_*` permissions are only for an instance admin's token
(see [Administering the instance](#administering-the-instance)):

| Request | What it does |
| --- | --- |
| `GET /_api/v1/users?username=` | Look a user up (`profile:read`); without `username`, every user, for an admin with `admin_users:read` |
| `POST /_api/v1/users` `{username}` | Create a user, whom nobody can sign in as until an admin adds a password, a key or an email on `/_users` (admin, `admin_users:write`). A token can't give any of them, nor make an instance admin: `email`, `pubkey` or `is_admin` here is `403 forbidden` |
| `GET`, `PATCH`, `DELETE /_api/v1/users/{user_uid}` | One user; your own preferences (`text_size`, `theme`, `density`, `locale`, `favorites_public`; `profile:write`); `storage_quota_bytes` (admin, `admin_users:write`); `is_admin` is `403 forbidden`, an admin changes it on `/_users`. No token deletes a user: `DELETE` is `403 forbidden`, and an admin does it on `/_users`, confirming who they are |
| `GET /_api/v1/groups?name=` | The groups you belong to and their subgroups (`groups:read`), every group for an admin (`admin_groups:read`); `name` looks one up by path |
| `POST /_api/v1/groups` `{name, parent, description}` | A subgroup of a group you own ([`groups:write`](#managing-groups)), or a top-level group (admin, `admin_groups:write`); you become its owner |
| `GET`, `PATCH`, `DELETE /_api/v1/groups/{group_uid}` | One group (`groups:read`); its description (its owners, `groups:write`, or an admin, `admin_groups:write`), `storage_quota_bytes` (admin, `admin_groups:write`). No token deletes a group: `DELETE` is `403 forbidden`, and an admin does it on `/_groups`, confirming who they are |
| `POST /_api/v1/groups/{group_uid}/members` `{user, role}` | Add a member, or set the role of one, up to `developer` (the group's owners, [`groups:write`](#managing-groups)) |
| `PATCH`, `DELETE /_api/v1/groups/{group_uid}/members/{user_uid}` | Change the role of a member up to `developer`, or remove them (the group's owners, [`groups:write`](#managing-groups)) |

A user answer always has `username`; its `account` (email, admin flag,
quota, preferences, whether a password and 2FA are set, never their
secrets) is `null` unless it is your own with `profile:read` or you are an
admin with `admin_users:read`. A group answer has `name` (its path),
`parent_uid`, `description`, `storage_quota_bytes`, your own `role` (the
highest over its chain) and its `members`, by username. A group you can't see is the same
`not_found` as a missing one.

Every write through the API is in the audit log under the token's owner, with
`by=token:UID` naming the token that made it, and in the token's own trail.
Creating a user is `user.add_user`; `user.unconfirmed` when the bucket failed
meanwhile and they may or may not be there.

Packages of the registry, on an instance with `[artifacts]`:

| Request | What it does |
| --- | --- |
| `DELETE /_api/v1/packages/{namespace}/{format}/{package}` | Delete a package with all its versions; its name is then free for any namespace |
| `DELETE /_api/v1/packages/{namespace}/{format}/{package}/versions/{version}` | Delete one version; the package keeps its name |

`{namespace}` is a username or a group path and `{format}` is `raw` or `npm`;
each is one path segment, so `team/sub` is sent as `team%2Fsub` and
`@alice/pad` as `@alice%2Fpad`. Both need `packages:write` [in that namespace](#packages) and a token owner
who is at least a maintainer of the namespace, and can't be undone. The answer
is `{format, name, versions, package_removed, freed_bytes}`: the versions
deleted, and what the namespace's quota usage went down by (`null` in a dry
run). A package, version or namespace that is missing, one the owner can't
read and one the token doesn't reach are the same `not_found`. If a package's delete fails part-way, the
package takes no publish until the delete is sent again and finishes. After `artifacts_unreachable` the delete may
still be running: a dry run shows what is left.

`GET /_api/v1/repos?full_name=team/api`
finds a name's uid: a page holding that one repo, or an empty one when the
token can't read it. A name the repo had before a move answers a token that
can read the repo with a `301` to the same lookup of its present name, which
the body gives too (`{"full_name": "team/new-name"}`); for any other token it
is the same empty page. Nothing else in `/_api/v1` redirects, since a uid
survives a move. A uid the token can't see, whether it doesn't cover it,
its owner can't read it, it was deleted, it never existed or it is not a
uid at all, answers the same `not_found` body; so does a merge request
`{number}` that is missing or not a number, and a release `{tag}` or asset
`{name}` that is missing, a draft the token can't publish, or not a valid
name. A tag or asset name is one path segment: `v1/rc1` is sent as
`v1%2Frc1`. A repo a token created or forked outside its
[places](#groups-and-personal-namespaces) is not named by it until
`POST /tokens/self/repos` adds it, so the token can't look it up by name
before then: add it by the `uid` the create or fork answered.

Every resource answer starts with the same fields:

| Field | Meaning |
| --- | --- |
| `uid` | The resource's id (a merge request's is its number, a release's its tag, a branch's or tag's its name, a commit's its sha); `null` only in a dry run of a create, fork or commit |
| `url` | Its absolute API URL, from the request's `Host`, with the scheme the client used (see [operations.md](operations.md) for what a proxy must send) |
| `created_at`, `updated_at` | RFC 3339 UTC, `null` where not recorded (a repo made before 0.7.0, a release's `updated_at`) |
| `permission` | The lower of the token owner's permission and the token's ceiling; `null` when the token doesn't cover the repo |
| `can` | What this token may do on it: `read`, `write` (commit, merge requests, releases; on a repo itself, only with `contents:write`), `admin` (settings). Merging isn't in it: a merge request's `can_merge` says so |

A `GET` of a resource answers a strong `ETag`. A `PATCH` or `DELETE` takes
`If-Match` with it to apply only to that version:
any other version answers `precondition_failed` (412) and writes nothing;
`*` matches any version. A merge request's state changes and merge take it
too, and its tag covers the source head, so a push since the read is 412.
`If-Match` is optional: without it the write applies to the version the
request read, and a change landing in between is `edit_conflict` (409).

### Audit log

`GET /_api/v1/audit` reads the instance's whole audit log, the one `/_audit` shows,
with `admin_audit:read` and an owner who is an instance admin:
`{items: [{at, actor, action, target, detail}], next_cursor, unreadable}`, newest
first. It takes `limit`, `cursor`, `?since=` (RFC 3339, inclusive) and `?action=`
(such as `repo.create`); with `action`, a page can hold fewer than `limit` items,
even none, and still have a `next_cursor`. `unreadable` counts the entries of the
page left out because they are damaged.

It names the users, groups, tokens and private repos of everybody, but gives no
access to them. It never holds a secret: what looks like a token, or the
credentials of a URL, in what somebody typed comes as `(hidden)`. Nothing in the
API changes or deletes an entry. What a token itself did is in its own trail,
`GET /_api/v1/tokens/self/audit`, which needs no permission.

### The issue tracker

On an instance with `[tracker]`, `/_api/v1/repos/{uid}/tracker` is the
repo's issue tracker, answered through `gitquarry-tracker`. Its endpoints
need `issues:read` to read and `issues:write` to change anything, but for
[what issues can be](#what-issues-can-be), and no
other permission reaches them: each caps a token independently, so an
`issues:write` token can file issues on a repo it can't push to. A
token's ceiling on the repo and its owner's permission still apply, and a
repo the owner can't read is the same `not_found` as anywhere else. Each
write is recorded in the audit log and the token's own trail as the
token's owner, who is also who the tracker records as its author: no
request field can name another one.

| Request | What it does |
| --- | --- |
| `GET /_api/v1/repos/{uid}/tracker` | Whether the tracker answers, and the token's `permission` and `can` (`read`, `write`) there (`issues:read`) |
| `GET`, `POST /_api/v1/repos/{uid}/issues` | List issues (`?q=`, `?status=`), file one `{title, body, priority, kind, parent, labels, assignees, milestone, estimate, confidential}`, all but `title` optional and filed in one write (below) |
| `GET`, `PATCH /_api/v1/repos/{uid}/issues/{number}` | One issue; edit its title, body, labels, assignees, milestone, priority, kind, parent and [time estimate](#time-on-an-issue), and whether it is confidential (below) |
| `GET /_api/v1/repos/{uid}/issues/kinds` | The repo's issue kinds, `{"kinds": [{id, name, level}]}` (`issues:read`) |
| `POST /_api/v1/repos/{uid}/issues/{number}/{close,reopen}` | Close or reopen it |
| `GET`, `POST /_api/v1/repos/{uid}/issues/{number}/comments` | List its comments, oldest first, with `unreadable` (see the lists below); comment `{body}` |
| `PATCH`, `DELETE /_api/v1/repos/{uid}/issues/{number}/comments/{comment_id}` | Edit your own comment `{body}`; delete yours, or anyone's |
| `POST /_api/v1/repos/{uid}/issues/batch` | Up to 100 creates, edits, closes, reopens and comments in one request, a result each (below) |
| `GET /_api/v1/repos/{uid}/issues/{number}/timeline` | Its comments and events merged, oldest first; each entry is `{kind: "comment"\|"event", id, created_at, actor}` plus `body`, `etag` or the event's `type` and fields (`unknown` for a type this server can't name; merge requests' as below; `time_estimate_changed`, in minutes, only for a developer and for whoever made the change); `partial` is `true` when the tracker left older events out, and `unreadable` counts the damaged comments and events left out (see the lists below) |
| `GET`, `POST /_api/v1/repos/{uid}/issues/{number}/related` | The issues related to it, `{items: [{number, title, status, kind, confidential}], unreadable}`, at most 50 and never paged; relate it to others and take such links away `{add, remove}` (numbers of the same repo, each once; one already so is left alone), answering the list afterwards |
| `GET /_api/v1/repos/{uid}/issues/{number}/merges` | The merge requests linked to it, `{items: [{number, title, status, closes}], unreadable}`, newest first, at most 50 and never paged; needs `merge_requests:read` too |
| `GET`, `POST /_api/v1/repos/{uid}/issues/{number}/questions` | The [questions](#questions-on-an-issue) on it, oldest first (`?state=`, `?to=me`); ask one person `{to, body}` |
| `POST /_api/v1/repos/{uid}/issues/{number}/questions/{question_id}/answer` | Answer a question put to you `{body}`; a reporter may |
| `POST /_api/v1/repos/{uid}/issues/{number}/questions/{question_id}/{withdraw,reassign}` | Withdraw an open question; pass it on to somebody else `{to}` |
| `GET /_api/v1/repos/{uid}/questions` | The questions on every issue the token sees, newest first (`?state=`, `?to=me`) |
| `GET`, `POST /_api/v1/repos/{uid}/issues/{number}/time` | The [time](#time-on-an-issue) logged on it: its totals and the entries the token may read; log your own `{minutes, day, note}`; an assignee who is a reporter may |
| `PATCH`, `DELETE /_api/v1/repos/{uid}/issues/{number}/time/{time_id}` | Edit your own entry `{minutes, day, note}`; delete yours or, as a developer, anyone's |
| `GET`, `PATCH /_api/v1/repos/{uid}/issues/{number}/subscription` | What the token's owner is [told](#notifications) of it, `{state}`: `default`, `subscribed` or `muted`; a reporter may change it |
| `GET /_api/v1/notifications` | What the token's owner was [told](#notifications), in every repo (`?unread=true`) |
| `POST /_api/v1/notifications/read` | Mark some of it as read `{notifications: [{repo_uid, issue, at}]}` |
| `GET`, `POST /_api/v1/repos/{uid}/milestones` | List milestones (`?status=open\|closed\|all`, `open` when absent); open one `{title, description, due_date, start_date}` |
| `GET`, `PATCH /_api/v1/repos/{uid}/milestones/{number}` | One milestone; edit its title, description and dates |
| `POST /_api/v1/repos/{uid}/milestones/{number}/{close,reopen}` | Close or reopen it |
| `GET /_api/v1/repos/{uid}/board` | The columns (each with its `index`) and their cards, in order |
| `POST /_api/v1/repos/{uid}/board/columns/{column}/cards` | Put a card at the end of a column: `{type: "issue"\|"merge_request", number}` or `{type: "note", text}` |
| `POST /_api/v1/repos/{uid}/board/cards/{card_id}/move` | Move a card `{column, position}` |
| `DELETE /_api/v1/repos/{uid}/board/cards/{card_id}` | Take a card off the board |
| `GET`, `PATCH /_api/v1/repos/{uid}/tracker/settings` | Its labels, states, priorities and kinds (`tracker_settings:write`, and two more to change all but the labels, [below](#what-issues-can-be)) |
| `GET`, `POST /_api/v1/repos/{uid}/board/columns` | The board's columns without their cards; add one `{name, bound_state, wip_limit}` (`tracker_settings:write`) |
| `PATCH`, `DELETE /_api/v1/repos/{uid}/board/columns/{column}` | Change or move one `{name, bound_state, wip_limit, position}`; remove one without cards (`tracker_settings:write`) |

Reading needs `issues:read` and reporter on the repo; every write needs
`issues:write` and developer (the lower of the token's ceiling and its
owner's permission), so a reporter who files issues in the web UI can't
through the API. The exceptions are about [questions](#questions-on-an-issue) and
[time](#time-on-an-issue): asking on an issue that the token's owner opened or is assigned to,
answering what they were asked, withdrawing what they asked, logging their own time on an issue
they are assigned to, and editing and deleting it take `issues:write` and only reporter. So does
choosing what an issue [tells you](#notifications).
Editing a comment is its author's alone, a developer's included (`forbidden`
otherwise, as the tracker answers it); deleting one is its author's or any developer's, as the web UI lets moderators. The author
is the account that wrote it, not whoever has its name now; see
[Authors and deleted accounts](features.md) for what was written before 0.9.0.

An archived repo takes none of these writes, dry runs included: its issues, comments,
milestones and board answer `forbidden` until it is unarchived, and can still be read.
Only the lists of its tracker settings can be changed meanwhile ([below](#what-issues-can-be)).

A confidential issue is `not_found` to a token, and left out of every list, unless
the token has `confidential_issues` besides `issues`: `read` to see it, `write` to
change it or comment on it. A write by a token that only reads them is `not_found`
too. With the permission a token sees what its owner does: every one if the owner is a
developer or more on the repo and the token's ceiling there is `developer` or more, and
otherwise those the owner opened or is assigned to. No scope includes it, so no token
made before it exists has it, and [`gq mcp`](cli.md#mcp-server-gq-mcp) refuses a token that does.

**`confidential`** says whether an issue is one of those. Only the repo's developers, its
author and its assignees see it, so assigning it gives access and unassigning takes it
away. `true` in the `POST` files it so; in the `PATCH`, `true` marks it and
`false` takes the mark off, in the same write as the other fields. Either needs
`confidential_issues:write`, and is `forbidden` without it. Four things to know before
changing one:

- Restoring a backup from before the mark leaves the issue confidential ([operations](operations.md)).
- Marking an issue doesn't call back what was public: whoever read it, a clone of its
  text or a webhook already sent keep it.
- An author or an assignee whose account is newer than the issue, or whose creation date isn't
  known (an account created before 0.9.0), gets no access when it is marked, as somebody else may have
  had that name. Unassigning and assigning them again gives it; an author, by
  assigning them. An operator can also [vouch for the account](operations.md#accounts-from-before-090)
  before the issue is marked.
- Taking the mark off shows the whole issue, its comments and its timeline included, former titles too.
  So it takes the issue's `ETag` in `If-Match` (`if_match` in a batch), and is `invalid_parameter` without it.
  While an issue is confidential that `ETag` also covers its comments, questions and timeline, for a token that
  may take the mark off: `GET` the issue first and then its thread, and if anything was added or edited since,
  the answer is `edit_conflict` and the issue stays confidential. Any other edit with that `ETag` only minds the issue itself.

A comment or a question sent while somebody makes the issue public may be `edit_conflict`: it was
written for the few who read the issue, so it isn't stored. Send it again if it can be public.

A confidential issue sends no [webhook](webhooks.md) for anything done to it.
Every answer of the API says `Cache-Control: no-store`, so none is kept by a
cache on the way.

An issue's `locked` and `pinned` are read-only here, set by a developer
from the web UI: while `locked`, only developers may comment, edit a
comment, or ask or answer a [question](#questions-on-an-issue); `pinned` puts it first on
the web UI's issue list while open, at most 3 per repo.

A token that can't read the repo's merge requests (one with only
`issues`, or confined to paths) isn't given their numbers. An
issue closed by one has `closed_by: null` and a `close_reason` of
`{type: "merge_request"}` without its `number`; the timeline has
`closed_by_merge_request` without its `number` and leaves
`referenced_by_merge_request`, `merge_request_linked` and
`merge_request_unlinked` out; and a `merge_request` card on the board
has no `number`. Such a token can't put a merge request on the board
either: that is `forbidden`, dry runs included, with the same answer
whether or not the number exists. It can still move and remove the cards
that are there, by `card_id`. What people wrote in an issue, a comment or a
note is answered as it is.

**The issues of a merge request** need a permission of each half: `issues:read`
and `merge_requests:read` to read them, `issues:write` and `merge_requests:write` to edit them,
which its author (a reporter is enough) or a developer may do until it is
merged (`invalid_state` afterwards). `POST` takes
`{"add": [{"number": 15, "closes": false}], "remove": [16]}`: each issue once,
at most 50 per merge request and per issue. Without `closes`, a link that is
there stays as it is, and a new one closes the issue unless its kind groups
work (an epic or a feature) and the text doesn't close it either. Both answer
`{items, target_branch_closes, will_close, partial, unreadable}`. An item has
`number`, `title`, `status`, `kind`, `linked`, `by_keyword` (the text says
`closes #N`), `closes`, `blocked` and `open_children` (these two `null` when
not known) and `confidential`. `closes` is what the link says or, without one, `by_keyword`: a
link with `closes: false` keeps the issue open whatever the text says. Nothing
closes on a merge into a branch that closes no issues (`target_branch_closes`,
from the repo's settings); `will_close` is what merging now closes.

`q` is the issue search syntax, at most 512 bytes and 16 terms:
`is:open`/`is:closed`, `is:confidential` (those the token sees; none, and no
error, if it sees none), `label:` (each one must match), `no:label`,
`assignee:` (`me` is the token's owner, `none` nobody), `milestone:` (a
number, a title or `none`), `author:` (`me` too),
`sort:created-desc`/`created-asc`/`updated-desc`, and free words matched in
the title or body ignoring ASCII case; quote a value with spaces. A query
that doesn't parse is `invalid_parameter` with the byte it failed at.
Without `is:`, `status=open|closed|all` picks (`open` when absent). A page
is cut by position in the sorted list, so an issue filed or changed between
two pages can shift where the next one starts.

```sh
curl -fsS -G -H "Authorization: Bearer $GQ_TOKEN" \
  --data-urlencode 'q=is:open label:bug assignee:me sort:updated-desc' \
  https://git.example.com/_api/v1/repos/$UID/issues
curl -fsS -H "Authorization: Bearer $GQ_TOKEN" -H 'Content-Type: application/json' \
  -d '{"title": "Login fails on Safari", "body": "Steps: ..."}' \
  https://git.example.com/_api/v1/repos/$UID/issues
```

An issue's `ETag` is the tracker's own version of it: it changes with whatever
the answer says of the issue, and with nothing that the caller may not see.
`If-Match` on its `PATCH` is handed to the tracker, which refuses a stale one in the same
write that would apply it: **a stale `If-Match` is `edit_conflict` (409)
here, not `precondition_failed`** (412 is only for a tag this server never
issued). Without `If-Match` the edit still holds to the version the request
read, since the tracker writes every field of the issue at once; a change
landing in between is the same `edit_conflict`. A comment's version is its
`etag` field in the list, taken the same way by its `PATCH`.

```sh
etag=$(curl -fsS -o /dev/null -D - -H "Authorization: Bearer $GQ_TOKEN" \
  https://git.example.com/_api/v1/repos/$UID/issues/12 | sed -n 's/^etag: //Ip' | tr -d '\r')
curl -fsS -X PATCH -H "Authorization: Bearer $GQ_TOKEN" -H "If-Match: $etag" \
  -H 'Content-Type: application/json' -d '{"labels": ["bug"], "milestone": null}' \
  https://git.example.com/_api/v1/repos/$UID/issues/12
```

`parent` is the number of another issue of the repo: in the `POST` the one to
file the new issue under, in the `PATCH` the one to move it to, or `null` to
take it out from under the one it has. The levels of
`GET .../issues/kinds` decide which fit, as in the web UI: a child's kind needs
a deeper level (a higher number) than its parent's, and levels may be skipped; a
kind whose `level` is `null`, or no kind, nests anywhere. A `parent` or a `kind`
that breaks this with the issue's parent or children is `invalid_parameter`, as
are a parent that doesn't exist and one that already sits under the issue. Both
fields can be set in one request, and are checked together; a `POST` refused for
either files nothing.

A body field the endpoint doesn't document, `author` or `actor` among them,
is `invalid_parameter`: the tracker records the token's owner as who filed,
edited, closed or commented. Writes are audited as `issue.create`,
`issue.edit`, `issue.make_confidential`, `issue.make_public` (both besides
`issue.edit`), `issue.close`, `issue.reopen`, `issue.comment`,
`issue.comment.edit` and `issue.comment.delete`, and take `dry_run` and
`Idempotency-Key` as every write does. The answer to a comment's `POST` has the
`id` and the `etag` its `PATCH` takes; both are `null` in a dry run. An issue `{number}` that is
missing or not a plain number, and a `{comment_id}` that isn't one, are
`not_found`.

`POST /_api/v1/repos/{uid}/issues/batch` takes `{"operations": [...]}`,
1 to 100 of them; more, or none, is `invalid_parameter` and nothing runs.
Each operation is `op` (`create`, `edit`, `close`, `reopen` or `comment`),
the issue's `number` (all but `create`), for an `edit` an optional
`if_match` (the `ETag` its `If-Match` would take, quotes included), and the
body fields its own endpoint takes. The gates (token, `issues:write`,
developer, the repo, the tracker) are checked once for the whole batch.
**The batch is not a transaction**: operations run one at a time in order,
each validated, held to its version, written and audited (`issue.create`,
`issue.edit`, …) exactly as its own request would be, as the token's
owner; a failing one, an `edit_conflict` from a stale `if_match` included,
gets its error as its result and never stops the others, and those that
ran stay written. An `author` or `actor` field fails its operation as an
unknown field.

The answer is `200` with `{"results": [...]}`, one per operation in order:
`{index, status, headers, body}`, where `status` and `body` are what its
own request would have answered (an `Error` body when it failed) and
`headers` its `etag` and `location`. A result that would take the answer
past `[api] max_response_bytes` keeps its status and headers, with `body`
`null` and `body_omitted: true`; a batch that couldn't fit even that is
refused before it runs. `dry_run=true` checks every operation against the
issues as the operations before it would leave them, and writes nothing (an
issue that a `create` would file has no number yet, so no later operation
can name it); an `Idempotency-Key` replays the whole answer. Each
operation counts once more against the token's rate, as a read in
`POST /_api/v1/batch` does; one past it gets a `rate_limited` result.

```sh
curl -fsS -H "Authorization: Bearer $GQ_TOKEN" -H 'Content-Type: application/json' \
  -H "Idempotency-Key: $(uuidgen)" -d '{"operations": [
    {"op": "create", "title": "Docs: describe the batch", "kind": "subtask", "parent": 7},
    {"op": "edit", "number": 12, "if_match": "\"MTc\"", "labels": ["bug"]},
    {"op": "comment", "number": 12, "body": "Fixed in !40"},
    {"op": "close", "number": 12}
  ]}' https://git.example.com/_api/v1/repos/$UID/issues/batch
# {"results": [
#   {"index": 0, "status": 201, "headers": {"location": "/_api/v1/repos/.../issues/31"}, "body": {...}},
#   {"index": 1, "status": 409, "headers": {}, "body": {"code": "edit_conflict", ...}},
#   {"index": 2, "status": 201, "headers": {}, "body": {"id": null, "author": "you", ...}},
#   {"index": 3, "status": 200, "headers": {"etag": "\"MTk\""}, "body": {...}}]}
```

Milestones are listed soonest due first, undated ones last. Dates are
`YYYY-MM-DD` (`null` or absent for none; the start may not fall after the
due date), and `PATCH` takes `null` to clear one. A milestone's `ETag` is the
tracker's version of its title, description and dates, held to as an
issue's is: a stale `If-Match` is `edit_conflict`, and the issue counts
changing doesn't move it. Closing and reopening take no version, and a
milestone already in the status asked for is `invalid_parameter`. Writes are
audited as `milestone.create`, `milestone.edit`, `milestone.close` and
`milestone.reopen`. The tracker can't delete a milestone, so there is no
`DELETE`.

The board is one answer, not pages: at most 16 columns and 200 cards, whose
notes hold at most 240 KiB in all. A board never changed has four columns,
"To do", "In progress", "To review" (bound to the workflow state `open`) and
"Done" (bound to `closed`). `{column}` is a column's `index` from the read. Every card write answers the board as it is after it, since that is
where the new card's `id` is; an issue or merge request may be on the
board once, a note any number of times. The board has no `ETag`: the
tracker writes it whole and refuses a write that lost a race as
`edit_conflict`. A card put in or moved to a column bound to a workflow
state moves its issue to that state as the token's owner, and that is
audited too as `issue.transition`, besides `board.card.add`,
`board.card.move` and `board.card.remove`. A `{column}` or `{card_id}` that
names none is `not_found`.

A confidential issue the token may not see is on neither. Its card is left out of
the board, and to a write its `{card_id}` is one that names none and its number an
issue that doesn't exist; the 200 cards, and the `position` a card is moved to,
count only the cards the token sees. A milestone's totals count the confidential
issues that the token sees, so two tokens can read different ones.

Without `[tracker]`, or when `gitquarry-tracker` doesn't answer, every
tracker endpoint is `tracker_unavailable` (503), after the token and the
repo are checked. A refusal from the tracker keeps its meaning:
`invalid_parameter`, `not_found`, `forbidden`, `edit_conflict` when
the issue changed since it was read, or `limit_reached` when it has no room for
one more.

### Questions on an issue

A question is put to one person, who has to answer it. To ask two people, ask twice.

- **Asking** is for a developer, the issue's author and its assignees, as on the
  web; anybody else is `forbidden`. It takes `issues:write`, and for the author and the
  assignees reporter on the repo, and a token's ceiling of `reporter`, are enough. On a
  locked issue only a developer asks. `to` is the username of somebody with a role
  on the repo, or of the issue's author, who must already see the issue: asking
  gives nobody access. Anybody else is the same `invalid_parameter`, whether or
  not the account exists. An issue has at most 20 open questions and 500 in
  all, `limit_reached` past either.
- **Answering** is for the person asked and nobody else, a developer
  included (`forbidden`). It takes `issues:write`, and reporter is enough here
  too. An issue's author with no role on a public repo can be asked too, but no
  token of theirs reaches the repo, as for everything else here. The account
  decides and not its name: whoever takes the username of a deleted account can't
  answer what the first one was asked. On a locked issue only a developer answers.
- **Withdrawing** is for whoever asked and for a developer, with `issues:write`;
  for whoever asked, reporter is enough, whether or not they still take part in the
  issue. **Passing on** takes a developer, whoever asked. Who is the author, an
  assignee or the one who asked is decided by account too. A withdrawn question stays
  listed, with who withdrew it. One passed on shows only whom it is put to now; who it
  was put to before is in the audit log.

Only an open question can be answered, withdrawn or passed on: when it is no longer
open, or another write got there first, the answer is `edit_conflict`. An open
question doesn't keep its issue from being closed. An archived repo takes none of
these writes (`forbidden`), and still lists its questions. Texts are at most 8 KiB.

A question is `{id, issue, asked_by, to, body, created_at, state, answer,
withdrawn, recipient_has_access}`. `state` is `open`, `answered`, `withdrawn`, or
`unknown` for one this server can't name; `answer` is `{body, created_at}` or `null`,
`withdrawn` is `{by, at}` or `null`. `recipient_has_access` says whether the person
asked can still see the issue: only in the lists, for an open question, and to a token
with `issues:write` and developer on the repo; otherwise it is `null`.

Both lists take `state` (`open`, `answered`, `withdrawn` or `all`, the one when absent)
and `to=me`, the questions put to the token's owner. A page of a repo's looks at a
bounded number of questions, so with a filter it may hold fewer than `limit`, or none,
and still have a `next_cursor`; keep going until it is `null`.

A question is as visible as its issue. On a confidential issue that the token doesn't
see, every one of these requests answers as for a number that was never filed, and the
repo's list leaves its questions out and doesn't count them. To ask, answer or withdraw
one there, a token needs `confidential_issues:write` too.

Writes are audited as `issue.question.ask`, `issue.question.answer`,
`issue.question.withdraw` and `issue.question.reassign`, with the question's id and
the people named, never a text. They take `dry_run` and `Idempotency-Key` as every write does.
The first question asked on an instance is one of the things after which
[0.8.0 can't be started again](release-compat.md) on its bucket; a refused one or a dry run
is not.

### Time on an issue

`time_estimate` is how long the work on an issue is expected to take, in whole
minutes: 1 to 600,000 (ten thousand hours), or `null`. It is apart from `estimate`,
which is story points and no unit of time. `PATCH` on the issue sets it, alone or with
other fields and in the same write, and `null` clears it; so does an `edit` of a batch.
`POST` files an issue without one. Whoever sees the issue sees its estimate. Who changed
it, from what and when, is the `time_estimate_changed` of the timeline, and only for a
token that may act as a developer there, by its owner's permission and its own ceiling,
and for the one who made the change.

Time is logged in entries, each one person's own:

- **Logging** is for a developer and the issue's assignees, each for themselves; anybody
  else, its author included, is `forbidden`. It takes `issues:write`, and for an assignee
  reporter on the repo, and a token's ceiling of `reporter`, are enough. An entry is
  `{minutes, day, note}`: 1 to 1440 minutes, the `YYYY-MM-DD` it was spent on, not in the
  future (tomorrow in UTC is let through, as it may be today already where you are), and
  an optional note of at most 500 bytes. `day` has no default, since the server can't tell
  what day it is for you. An issue has at most 1000 entries, `limit_reached` past that.
  A closed or a locked issue takes time.
- **Editing** one is for whoever logged it and nobody else, a developer included
  (`forbidden`), even if they are no longer assigned. **Deleting** it is for whoever
  logged it and for a developer, and answers it as it was. Whose an entry is goes by the
  account, so whoever takes the username of a deleted one gets none of its entries.
  Whose a damaged one is can't be told, so only a developer deletes it: the issue's page on the web
  lists them, and by its id it is deleted here too, answered with `minutes` 0 and the rest
  empty.
- **Reading** takes `issues:read`. Whoever sees the issue gets `time_spent` and
  `time_estimate`, the totals in minutes of everybody's time. `items` holds every entry
  for a token that may act as a developer there, by its owner's permission and its own
  ceiling, and only the token's owner's own for any other. Only the total tells that there
  are others, not whose, and somebody else's entry is `not_found`, as one that was never
  logged. Entries go in the order they were logged, in pages.

An entry is `{id, issue, user, minutes, day, note, created_at, edited_at}`. `unreadable`
counts the damaged ones of the issue, which `time_spent` lacks too. Logging time leaves
nothing on the timeline, which would tell everybody who worked and when.

`GET` of an issue with `?time=true` answers `time_spent` too, and that of a milestone the
sums of its issues: `time_spent`, `time_estimate` and `issues_without_time_estimate`, how
many have nothing for their time to be compared with. Only the issues the token may see
count, confidential ones included if it may, and nothing tells that there are others.
`time_partial` is `true` when something damaged is missing from a sum, or may be. Without
the parameter, in lists and in what a write answers, all of them are `null`, as adding them
up takes reading every entry; `time_estimate` of an issue is always there. The time logged
doesn't change an `ETag`.

The time of an issue is as visible as the issue. On a confidential one that the token
doesn't see, each of these requests answers as for a number that was never filed, and to
write there a token needs `confidential_issues:write` too. An archived repo takes none of
these writes (`forbidden`), and still shows its time.

Writes are audited as `issue.time.log`, `issue.time.edit` and `issue.time.delete`, with the
entry's id and, for a deleted one, whose it was or that it was damaged; never the minutes, the day or the note. They
take `dry_run` and `Idempotency-Key` as every write does.

The first time logged, or time estimate set, on an instance is one of the things after which
[0.8.0 can't be started again](release-compat.md) on its bucket; a refused one or a dry run
is not.

### Notifications

`GET /_api/v1/notifications` (`issues:read`) lists the issues that mentioned the token's owner,
were assigned to them, got a question for them, an answer to one of theirs or a comment while
they followed them, in every repo, the latest first:
`{items: [{repo_uid, repo, issue, title, confidential, reason, at, read}], next_cursor, unread}`.
There is one for each issue, the server keeps the latest 200, and `?unread=true` leaves out
what was read. `reason` is the strongest since it was last read: `asked` (a question
put or passed on to them), then `assigned`, `answered` (an answer to a question of theirs),
`mentioned` and `commented`.

It tells only of what the token may read at that moment: issues of the repos it reaches, with
reporter at least, and a confidential one only with `confidential_issues:read` and if that token
would see the issue. The rest are left out of the list and of `unread`, and nothing says so.

`POST /_api/v1/notifications/read` (`issues:write`) takes up to 200 of them as
`{repo_uid, issue, at}`, with `at` as the listing gave it, so one that something happened to since
stays unread. It answers `{marked}`, how many of them weren't read before. One the token may not
see, one that doesn't exist and one already read aren't counted, and nothing tells them apart. A
confidential issue's needs `confidential_issues:write` too. This one isn't in the audit log.

The `state` of `/issues/{number}/subscription` is what the issue tells the token's owner, nobody
else's:

| `state` | Told of |
| --- | --- |
| `default` | A mention, an assignment, a question put to them, an answer to one of theirs, and the comments if they opened it or are assigned to it. Commenting on it, or being mentioned, makes it `subscribed` |
| `subscribed` | That and every new comment |
| `muted` | All of that but the comments, also on their own issue; commenting doesn't undo it |

Subscribing gives access to nothing: whoever can't read the issue any more is told nothing. An
issue takes 200 subscriptions and 1000 mutes (`limit_reached`), an archived repo refuses the change
(`forbidden`), and it is audited as `issue.subscription`.

### What issues can be

`GET /_api/v1/repos/{uid}/tracker/settings` answers the labels, states, priorities
and kinds the repo's issues can have, the defaults where it has none of its own, and
`PATCH` changes the lists it is given, all in one write:

| Field | Each entry |
| --- | --- |
| `labels` | `{name, color}`, with a color such as `#d73a4a` and no comma in the name; up to 500, answered by name |
| `states` | `{id, name, terminal}`, in order; an issue in a `terminal` one is closed. Up to 32, at least one of each sort |
| `priorities` | `{id, name}`, the highest first; up to 16 |
| `kinds` | `{id, name, level}`, `level` being 1 (the highest) to 16, or `null`; up to 16 |

- They and the board's columns need the `tracker_settings:write` permission, which no
  older scope includes, also to read them, and from the token and its owner both what
  the web asks: maintainer for the lists, developer for the columns. A token confined
  to paths in the repo is refused (`forbidden`).
- A list takes the place of the whole one: send the entries to keep too. An `id` is up
  to 32 lowercase letters, digits and `-`, and is what the issues hold; a `name` is
  free to change. `[]` puts the priorities or the kinds back on the defaults.
- A state, priority or kind that some issue has can't be dropped, nor such a state
  change its `terminal`: that is `invalid_parameter`, and nothing is written. Without
  `[tracker]` every one there counts as held. A label can go; the issues keep its name.
- That refusal counts confidential issues, so it could tell of one. A `PATCH` with
  `states`, `priorities` or `kinds` therefore takes a token that is shown every issue:
  `issues:write` and `confidential_issues:write` besides `tracker_settings:write`. Without
  them it is `forbidden`, whether or not the repo has any and even if the list is the one
  in effect. Reading the lists and changing the labels or the columns don't need them.
- The columns are answered as a list of `{index, name, bound_state, wip_limit}`, after
  a write too. `bound_state` is the `id` of a state, or `null`; `wip_limit` is 1 to
  999, or `null`, and refuses no card. A column added is the last one; `position` moves
  one, with its cards. One that has cards the token sees can't be removed; the cards it
  doesn't see move to the nearest column left, and their issues keep their state.
- `ETag` and `If-Match` work as on the repo itself, but only a change of these makes a
  new `ETag`, not a push. A column is known by its `index` alone, so send the `ETag`
  you read it with. A change that lands meanwhile is `edit_conflict`.
- The lists can be changed on an archived repo, as on the web; the columns can't
  (`forbidden`).
- Each change is in the audit log under the name the web uses: `repo.set_labels`,
  `repo.set_workflow_states`, `repo.set_issue_priorities`, `repo.set_issue_kinds`,
  `board.add_column`, `board.rename_column`, `board.column_settings`,
  `board.move_column` and `board.remove_column`. `?dry_run=true` checks all of the
  above and answers what there would be.

### Searching across repos

`GET /_api/v1/search?type=&q=` finds `q` in every repo the token covers and
may read (`contents:read`, or `merge_requests:read` for `merges`), in repo uid order, as one page of
`{type, query, items, next_cursor, budget_exhausted, unreadable}`:

| `type` | Matches | Each item |
| --- | --- | --- |
| `repos` | Name, display name, description, topics | The repo, as `GET /repos/{uid}` answers it |
| `merges` | Title, description, or the number (`12`, `#12`); `status=open` (default), `closed`, `all` | The merge request, plus `repo: {uid, url, full_name}` |
| `commits` | Subjects in the repo's search index, newest first (built after each push; a repo not pushed to since has none) | `{repo, sha, subject}` |
| `code` | Needs `repo`: the per-repo `GET /repos/{uid}/search`, with its `rev`, `path` and `ignore_case` | That endpoint's answer |

`q` is a fixed string matched ignoring ASCII case, never a pattern: 1 to
255 bytes, not starting with `-`, no control characters; anything else, an
unknown `type` or `status`, is `invalid_parameter`. `namespace=` keeps the
repos directly under one user or group, `repo=<uid>` one repo, answered
`not_found` exactly as `GET /repos/{uid}` would. A repo the token can't
read adds nothing, not even to a count; one where the token is confined to
paths adds no merge requests or commits, which span the whole tree (with
`repo=` naming it, that is `forbidden`). One request examines at most 25
repos and never runs git over them; past that the page ends with
`budget_exhausted: true` and a `next_cursor` that resumes at the next repo,
so a page can be short of `limit` and still have more. `unreadable` counts
the damaged merge requests of the repos the page examined (see the lists
below); it is 0 for `repos` and `commits`.
### Committing through the API

`POST /_api/v1/repos/{uid}/commits` makes one commit on a branch without a
clone. **It only commits to a branch that is neither the repo's default
branch nor a protected one.** The default branch and every protected branch
take changes through a merge request, whoever asks: even the repo's owner or
an instance admin, who may push to a protected branch over git with a password
or an SSH key, gets `forbidden` (403) here, with a hint naming `POST /_api/v1/repos/{uid}/merges`.
Commit to a feature branch, then open a merge request into the target.

```json
{
  "branch": "fix-login",
  "base_sha": "<the branch's head as read>",
  "message": "Fix the login redirect",
  "create_branch": false,
  "changes": [
    {"op": "put", "path": "src/auth.rs", "content": "...", "executable": false},
    {"op": "put", "path": "assets/logo.png", "content_base64": "iVBORw0..."},
    {"op": "delete", "path": "src/old.rs"},
    {"op": "move", "from": "src/a.rs", "path": "src/b.rs"}
  ]
}
```

- Needs `contents:write` and developer on the repo (the lower of the token's
  ceiling and its owner's permission), and every path, a move's `from`
  included, inside the token's paths.
- `base_sha` is the branch's head the caller read; once the branch has moved
  the commit is refused with `stale_head` (409) and nothing is written.
  With `create_branch: true` the branch must not exist yet (`already_exists`)
  and starts at `base_sha`.
- At most 100 changes, 1 MiB per file and 8 MiB per request
  (`request_too_large`). A path has no `.`, `..` or `.git` segment (in any
  case, or with trailing dots or spaces), no backslash, and appears in one
  change only. A `put` writes a regular file (no symlinks), `delete` removes
  a file, `move` takes a file to a free path. An LFS pointer is an ordinary
  file here; the LFS object itself is not uploaded.
- The commit's author is the token's owner, its committer the instance,
  which signs it with its own key as it signs merge commits.
- It lands the way a git push does: the same compare-and-swap of the branch,
  quota, `require_signed_commits` and `lfs_max_blob_size` checks, size and
  last-push accounting, and a `push` webhook event. It is audited as
  `code.commit`. A branch with `require_signed_commits` refuses it
  (`forbidden`): the instance's signature says the server built the commit,
  not that someone with push access signed it.
- The answer is the commit (`sha`, `tree`, `branch`, `parent`, `changes`)
  with `Location` and `url` pointing at
  `/_api/v1/repos/{uid}/commits?rev=<sha>`. `?dry_run=true` checks it
  against the tree and answers the tree it would commit with `sha` `null`;
  `Idempotency-Key` replays the first answer.
- `?rev=` on reads and `base_sha` here resolve any commit the server's copy of
  the repo still holds, as git does: a commit a force-push left unreachable
  stays readable by its sha, to a token that can read the repo, until the
  server's copy is evicted. Knowing the sha is the only barrier.

### Branches and tags

`POST /_api/v1/repos/{uid}/branches` and `POST .../tags` create a branch or a
lightweight tag from `{"name": "fix-login", "target": "main"}`; `target` is a
branch, tag or commit the repo has (`not_found` otherwise). `DELETE
.../branches/{branch}` and `DELETE .../tags/{tag}` delete one. The name in the path
is one segment, so `release/1.2` is sent as `release%2F1.2`.

- They need the `refs:write` permission, which no older scope includes, and
  developer from the token and its owner both. A token confined to paths in the
  repo is refused (`forbidden`): a branch or a tag spans all of it.
- They land the way a git push does, with the same rules. Only who may push to a
  protected branch or tag creates one with a protected name, by a token whose ceiling
  on the repo is owner, and nobody deletes one that exists. The same ceiling is
  needed to push to one with a git token, and to create a protected tag with a release.
  With any token, a federation one too, an instance admin counts only by being the
  owner of the repo or of its group; past the protection of any other repo they get
  with their password or SSH key.
  The default branch and a tag with a release aren't deleted either. Those are `forbidden`,
  as an archived repo and an owner over their quota are.
- A name that is taken is `already_exists`: nothing here moves a branch or a tag.
  `v1/rc1` can't be created where there is a `v1`, nor the other way round
  (`invalid_parameter`). Names take letters, digits, `-`, `_`, `.` and `/`; delete one
  with anything else with git.
- A delete takes `{"sha": "<full sha>"}` to go ahead only while the branch or tag is
  still there. Anything else, and one that moves while the request runs, is
  `stale_head` (409) and deletes nothing. For an annotated tag it is the sha of the
  tag object, as `git ls-remote` shows it.
- The answer is `{name, ref, sha}` in the usual envelope; a delete answers what is
  gone, so its `sha` is where to create it again. `url` and `Location` list the
  commits of the ref, which needs `contents:read`.
- Each sends a `push` webhook event and is in the audit log as `branch.create`,
  `branch.delete`, `tag.create` or `tag.delete`. `?dry_run=true` checks all of the
  above and changes nothing.

### Rules and default branch

`GET /_api/v1/repos/{uid}/rules` answers what the repo's settings pages show, and
`PATCH` changes the fields it is given, all in one write:

| Field | Value |
| --- | --- |
| `protected_branches`, `protected_tags` | Names of branches and tags the repo has |
| `require_signed_commits` | Names of the branches that take only signed commits |
| `required_reviewers` | Usernames, each with at least reporter on the repo. Each asks the account that had the name when it was added; to ask a new account of that name, take it off and add it again |
| `lfs_max_blob_size` | A size such as `50M`; `""` takes the limit off, shown as `null` |
| `topics` | Up to 32 lowercase letters, digits and `-` each |
| `is_template` | Whether new repos can be made from it |

- They need the `rules:write` permission, which no older scope includes, and
  maintainer from the token and its owner both, also to read them. A token confined
  to paths in the repo is refused (`forbidden`): the rules are for all of it.
- **Loosening what guards a push or a merge needs what pushing to a protected branch
  does**: a token whose ceiling on the repo is owner, of an account that owns the repo or
  the group it is in. Owner granted on the repo alone isn't enough. Loosening is leaving a name out of `protected_branches`,
  `protected_tags`, `require_signed_commits` or `required_reviewers`, also one the repo
  no longer has, and taking off or raising `lfs_max_blob_size`. It is `forbidden`
  otherwise, and nothing in the request is written. Being an instance admin doesn't
  count. A maintainer can still add names and set or lower the limit, and loosen the
  rules on the web.
- **With an owner ceiling, `rules:write` can take any of those rules off.** A token that
  also has `contents:write` or `merge:write` can then write where the rule stood in its
  way, so give both only to something you trust with the repo.
- A list takes the place of the whole one: send the names to keep too. A name that is
  added and isn't a branch or a tag of the repo, or an account that can't read it, is
  `invalid_parameter`, and nothing is written. One that was already there may stay.
- `ETag` and `If-Match` work as on the repo itself, but only a change of the rules
  makes a new `ETag`, not a push. A change that lands meanwhile is `edit_conflict`.
- `PATCH .../default-branch` takes `{"default_branch": "main"}`, a branch the repo has.
  It needs what loosening a rule does, and is `forbidden` otherwise: the branch that was
  the default one takes commits through the API afterwards, unless it is protected.
  On an archived repo it is `forbidden`; the rules can still be changed there, as on
  the web.
- Each rule changed is in the audit log under the name the web uses, such as
  `repo.set_protected_branches`, with its new value. `?dry_run=true` checks all of the
  above and answers what the rules would be.
- Which merges close issues, mirrors, and deleting, moving or opening the repo are
  not here: they are done in its settings on the web.

### Webhooks

`GET /_api/v1/repos/{uid}/webhooks` lists the repo's [webhooks](webhooks.md), oldest
first, a page at a time. Each is `{id, host, events, active, created_by, created_at,
updated_at, consecutive_failures, disabled_reason}`. `host` is all it tells of the
destination, whose path and query are often a credential, and the secret is never
answered. `DELETE .../webhooks/{id}` deletes one, with what waits to be sent to it,
and answers it as it was.

- They need `webhooks:read` and `webhooks:write`, which no older scope includes, and
  maintainer from the token and its owner both, also to list them. A token confined to
  paths in the repo is refused (`forbidden`).
- **No token creates or changes a webhook**, rotates its secret or sends a delivery
  again: a maintainer does it in the repo's settings on the web, confirming who they
  are. A webhook keeps telling somebody else what happens in the repo long after the
  token that made it is revoked.
- A delete is in the audit log as `webhook.delete`, works on an archived repo as on
  the web, and `?dry_run=true` checks it and deletes nothing. A `Warning` header on
  the answer says that the webhook is gone but the storage still keeps a sealed copy
  of its secret, for the operator to [sweep](webhooks.md).

### Who has access

`GET /_api/v1/repos/{uid}/members` lists who was given access to the repo by itself,
by username and a page at a time, each `{user_uid, username, role}`. Whoever reaches it
by its namespace, by a group or by their default permission isn't listed. `unreadable`
is how many accounts couldn't be read.

`POST` `{"user": "<uid>", "role": "developer"}` gives a user a role, also one who
already had another. `PATCH .../members/{user_uid}` `{role}` changes one of those
listed and `DELETE` takes it away; both are `not_found` for anybody else.
`GET /_api/v1/users?username=` gives a user's uid. Each answers that user's entry, a
`DELETE` as it was.

- They need `members:read` and `members:write`, which no older scope includes, and
  maintainer from the token and its owner both, also to list them. A token confined to
  paths in the repo is refused (`forbidden`).
- **The role is `guest`, `reporter` or `developer`.** Another is `forbidden`, and so is
  changing or removing whoever is a maintainer or an owner of the repo, by a group or
  by default included: an owner does it in the repo's settings on the web, confirming
  who they are. So nobody raises their own role, or removes an owner, with a token.
- A role given on the repo stands above what a group or the default gives, also when it
  is lower. Taking away one that held a user below maintainer is `forbidden` too: they
  would get more access, not less.
- Each change is in the audit log as `repo.set_perm`, with the user and the role, or
  `none`. It works on an archived repo, as on the web. `?dry_run=true` checks all of the
  above and changes nothing. An account that changes while the request runs is
  `edit_conflict`.

### Merge request diffs

`GET /_api/v1/repos/{uid}/merges/{number}/diff` answers what `.../diff` does
(`revision`, `base`, `path`, `files`, `patch`, `truncated`, same caps), but from
the merge base: `base` is the last commit the target and source branches share
and `revision` the source's head, also when it is on a fork. So what the target
gained meanwhile doesn't show, as it does when comparing the two branches with
`.../diff?base=`. Once merged and the source has nothing new, it is what landed;
for a `rebase` merge, its last commit only. With the source gone and nothing merged,
or no commit in common, it is `not_found` with a message that says which.

### Discovering the API

Two endpoints describe all the others. They need an API token like
`whoami` does (no permission), and answer an anonymous request with the same
`401 unauthenticated`:

| Request | What it answers |
| --- | --- |
| `GET /_api/v1` | `{version, openapi, resources: [{name, url_template, methods, operations}]}`: every route, its URL template, its methods and their `operationId`s |
| `GET /_api/v1/openapi.json` | An OpenAPI 3.1 document of every `/_api/v1` endpoint: path and query parameters with their constraints (`uid` 32 lowercase hex, `{tag}` one percent-encoded segment, `number` from 1, `limit`, `cursor`), `dry_run`, `Idempotency-Key` and `If-Match`, request and answer bodies as JSON Schemas, the error codes and their statuses, the `RateLimit-*`, `X-GitQuarry-Token-Version`, `ETag` and `Idempotent-Replayed` headers, and per operation the permission it needs of the token (`security`, `x-gitquarry-scope`) and the permission on the repo (`x-gitquarry-permission`) |

Both come from the table the server registers its routes from, so neither
lists a route that doesn't answer or misses one that does. The document is
not held to `[api] max_response_bytes`.

```sh
curl -fsS -H "Authorization: Bearer $GQ_TOKEN" https://git.example.com/_api/v1/openapi.json > gitquarry-openapi.json
gq api spec > gitquarry-openapi.json   # the same document
gq api GET /                           # the index
```

### Batch reads

`POST /_api/v1/batch` runs up to 20 reads in one request, so an agent gets a
tree, a few files and a merge request in one round trip. It needs no permission of
its own: each read is checked as the `GET` it stands for.

```json
{"requests": [
  {"id": "tree",   "path": "/_api/v1/repos/<uid>/tree?path=src"},
  {"id": "readme", "path": "/_api/v1/repos/<uid>/blob?path=README.md&rev=v1.0"},
  {"id": "mr",     "path": "/_api/v1/repos/<uid>/merges/12"}
]}
```

The answer is `{responses: [{id, status, headers, body}]}`, in the order of
`requests`. Each entry is what that `GET` answers this token on its own: the
same status, body and `revision`, the same `not_found` for a repo it can't
see, the same `forbidden` outside its paths, and its `etag`, `location`,
`retry-after` and `ratelimit-*` headers. A failing read never fails the others.

- A `path` is a `GET` of a JSON endpoint, from `/_api/v1/`, with only the
  query parameters that endpoint documents, each once. Anything else is
  answered in its own entry and never run: no route (`not_found`), a route
  without `GET` (`method_not_allowed`), a file download, another batch, an
  undocumented or repeated parameter, a host, `.`/`..` segments in any
  spelling, or broken percent-encoding (`invalid_parameter`).
- The whole batch is refused (`invalid_parameter`) when it holds no reads,
  more than 20, an `id` empty, over 64 bytes or repeated, or an unknown
  field, or when the request has a query string; a body over 64 KiB is
  `request_too_large`.
- Rate limit: the batch counts once against the token's window and each
  read it runs once more, so 3 reads cost 4 requests. A read past the limit
  gets its own `rate_limited` entry. The batch's own `RateLimit-*` headers
  are its standing when it was let in; each entry's are its standing after
  that read.
- Size: the whole answer is held to `[api] max_response_bytes`. An entry
  that would take it past is answered `response_too_large` (400) instead,
  and the reads after it still run. A read is never cut short.

```sh
gq api batch tree='repos/<uid>/tree?path=src' readme='repos/<uid>/blob?path=README.md'
gq api batch --input reads.json
```

## API errors

Every `/_api/v1` failure is `{"code", "message", "hint"}`. `code` is one of
a closed list (below), and each code always carries the same HTTP status,
whatever the endpoint. `message` and `hint` are text and may be reworded;
`hint` is always a string saying what to do next (the request or command that
fixes it). A new code is a new release, never a reuse of a close one.
`/_packages/*` answers with these codes when core refuses the request, and
with the registry's own (`quota_exceeded`, `scope_mismatch`, `busy`, ...)
when `gitquarry-artifacts` does.

| `code` | HTTP | Meaning |
|---|---|---|
| `unauthenticated` | 401 | No bearer credential was sent. |
| `invalid_token` | 401 | Malformed, unknown, revoked or expired token, or its owner is gone. |
| `forbidden` | 403 | The token's permissions, ceiling, paths or owner's permission don't allow it, or the repo is archived and the request changes its code, releases, merge requests, issues, questions and time on them, milestones or board. |
| `not_found` | 404 | No such endpoint, repo, revision, path, merge request, release, package, user, group or token for this token. |
| `method_not_allowed` | 405 | The endpoint doesn't take that method. |
| `invalid_cursor` | 400 | A `cursor` this server did not issue for this listing. |
| `invalid_parameter` | 400 | A parameter, header, path or body field is missing or invalid. |
| `response_too_large` | 400 | The answer is over `[api] max_response_bytes`. |
| `request_too_large` | 413 | The request body is over what the write accepts. |
| `idempotency_key_reused` | 422 | The `Idempotency-Key` was used for a different request. |
| `idempotency_key_in_use` | 409 | The first request with this key is still running. |
| `already_exists` | 409 | A repo, release, branch, user or group with that name exists. |
| `edit_conflict` | 409 | The thing changed between read and write; nothing written. |
| `precondition_failed` | 412 | `If-Match` names an older version of the resource; nothing written. |
| `invalid_state` | 409 | The merge request's status or draft state doesn't allow the action. |
| `stale_head` | 409 | The review or commit names a branch head that is no longer current. |
| `merge_blocked` | 409 | A gate refuses the merge for now. |
| `merge_conflict` | 409 | The merge would conflict; nothing written. |
| `token_scope_full` | 409 | Adding the repos passes the most repos one token may name. |
| `limit_reached` | 409 | The issue already has the most of these it may have, such as open questions or time entries; nothing written. |
| `rate_limited` | 429 | Over the rate limit, or a fork over the limit of copies at once; `Retry-After` says when to retry. |
| `internal` | 500 | Server-side failure; details only in the server log. |
| `artifacts_unreachable` | 502 | `/_packages/*` or `/_api/v1/packages` couldn't reach `gitquarry-artifacts`, or it failed. |
| `artifacts_unavailable` | 503 | `/_packages/*` or `/_api/v1/packages` on an instance without `[artifacts]`. |
| `tracker_unavailable` | 503 | A tracker endpoint on an instance without `[tracker]`, or `gitquarry-tracker` didn't answer core. |

### Token version

A response to a request with a valid token, success or error, carries
`X-GitQuarry-Token-Version`: an opaque value that changes when what the token
may do does (its permissions, repos, places and paths, or whether its owner is
an instance admin). It is the version of the token that request was authorised
with, so a client that checked what the token holds, with
[`whoami`](#what-a-token-may-do), knows from the same header on a later answer
that nothing changed in between. Compare it only for equality: it is not ordered,
and one token's says nothing about another's. It doesn't change with the
owner's own permissions on a repo, nor with the token's label or expiry. A
response without a valid token, every `401` included, carries none, and neither
does an unknown route. The entries of a [batch](#batch-reads) leave it to the
batch's own header.

### Rate limits, replays and paging

A response to a request with a valid token, success or error, carries the
token's budget, as draft-ietf-httpapi-ratelimit-headers names the fields:

| Header | Value |
|---|---|
| `RateLimit-Limit` | Requests the token may make per window (`[api] requests_per_minute`). |
| `RateLimit-Remaining` | Requests left in this window. |
| `RateLimit-Reset` | Seconds until the window ends and the quota is whole again. |
| `RateLimit-Policy` | `<limit>;w=60`, the limit and its window in seconds. |
| `Retry-After` | On a `429` only: seconds to wait, equal to `RateLimit-Reset` unless the refusal is for unknown account names or a fork (below). |
| `Idempotent-Replayed` | `true` only on a write answered from the stored record of its `Idempotency-Key`; a fresh answer doesn't carry it. |

A response without a valid token (no credential, a refused one, an unknown
route) carries no `RateLimit-*` field, so it tells nothing about any token's
budget. If that client address is past `[api] failed_auth_per_minute`, its
`429` carries only `Retry-After`.

Naming accounts that don't exist has a limit of its own, per account and
shared by its tokens and its web session: past 10 such names in a minute,
`GET /_api/v1/users?username=` and `/_packages/<namespace>/…` answer
`rate_limited` for every name, existing ones included (for `/_packages`, a namespace the
token doesn't reach counts as one that doesn't exist), until the
`Retry-After` they carry, and the web forms that grant a repo permission or
add a group member refuse alike. Names that exist never count, and an instance
admin (over the API, with `admin_users:read`) is not limited in the user lookup or
the forms.

A user may have 2 copies of repos running at once (forks, repos from a template
and forks from a peer, started from anywhere) and the server 4. A fork past
either waits up to 30 seconds for its turn, then answers `rate_limited` with
nothing copied.

Lists answer `{items, next_cursor}` and take `limit` (default 50, at most
`[api] max_page_size`, itself at most 100; `limit` over the maximum is
`invalid_parameter` and its hint names the maximum). No list gives a `total`:
counting would mean walking the whole history, tree or bucket listing.

A merge request's `comments` and `reviews.items` hold the oldest that fit in one
answer, the room shared between them. When that is fewer than its
`comments_total` or `reviews_total`, `GET .../merges/{number}/comments` or
`.../reviews` lists them all; a page of long ones ends before `limit` and has a
`next_cursor`. `approved_by` and `changes_requested_by` count every review.

The lists of users, groups, merge requests, issues, milestones, the questions, the time and the comments of an issue, the comments of a merge request and a merge request's reviews also answer `unreadable`:
how many stored records are missing from the list because they are damaged and
can't be parsed. Above 0 the list is incomplete, on every page and whatever the
filters, since nothing is known about what is missing (a repo's list of questions
counts only those it met looking for that page); the server's log names
each one. An issue list whose `q` names a milestone by title counts damaged
milestones too, since one of them may be the one meant. A record that can't be
decrypted, or a bucket that can't be read, fails the whole list instead. A
damaged issue may be a confidential one, so only whoever sees every issue is
told of it: any other token gets 0 for issues and `not_found` for its number.

A link to a confidential issue (parent, dependency, related, merge request) is
left out of every answer to whoever may not see it, timeline included, and naming
one to link it is naming a number that no issue has. An edit keeps the links it
leaves out; only setting another parent replaces a parent that wasn't shown.

`gq` maps the status to its exit code (see below): 401 and 403 to 3, 404 to 4,
409 and 412 to 5, 429 to 6, 5xx to 8, any other 4xx to 1.

