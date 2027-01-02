# Command-line client (gq)

`gq`, the client of `/_api/v1`. The API itself is in [api.md](api.md).

[Back to the README](../README.md)

`gq` (crate `gitquarry-cli`) is a `gh`-style client of the `/_api/v1` API: it
reads, searches and edits repos, merge requests and releases without a local
clone. It is built to be driven by AI agents as much as by people: every
command takes `--json`, lists are small and paged, errors carry a stable code
and a hint, and it never prompts unless stdin is a terminal. It is a thin HTTP
client (no server crate linked in) and is not part of the server image yet.

Each release has it ready to run, in `gq-X.Y.Z-<target>.tar.gz` for Linux
(`x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`), macOS
(`aarch64-apple-darwin`, `x86_64-apple-darwin`) and Windows
(`x86_64-pc-windows-msvc`, `aarch64-pc-windows-msvc`). The server's tarballs
don't carry it. To build it instead: `cargo build --release -p gitquarry-cli`
(binary `target/release/gq`).

`gq` has its own release workflow (`.github/workflows/gq-release.yml`), so its
files join the tag's release on their own time and may be missing from it if
that workflow failed. Check a download against `gq-SHA256SUMS`, not the
server's `SHA256SUMS`, which doesn't list them. The project owner signs
`gq-SHA256SUMS` after the workflow publishes it, so `gq-SHA256SUMS.sig` may
arrive later; without it, or if the first check fails, the files are not
approved. Take `release-signers` from
[the repository](../deploy/release-signers), not from the release, and use the
version you want in the `-n` value: the signature is valid for that one only.

```sh
gh release download vX.Y.Z --repo yerasuu/GitQuarry --pattern 'gq-*'
ssh-keygen -Y verify -f release-signers -I owner@gitquarry \
  -n gitquarry-release-vX.Y.Z-gq -s gq-SHA256SUMS.sig < gq-SHA256SUMS   # Good "gitquarry-release-vX.Y.Z-gq" signature
sha256sum -c gq-SHA256SUMS --ignore-missing   # macOS: shasum -a 256 -c
gh attestation verify gq-X.Y.Z-<target>.tar.gz --repo yerasuu/GitQuarry \
  --signer-workflow yerasuu/GitQuarry/.github/workflows/gq-release.yml
```

In PowerShell, which has no `<`, run the `ssh-keygen` line through
`cmd /c "..."`, and compare `Get-FileHash FILE` with the line of
`gq-SHA256SUMS`.

Each binary is built twice before it is published and must give the same
sha256. The macOS and Windows ones carry no Apple or Microsoft signature, so
the system may warn the first time.

```sh
gq auth login --host https://git.example.com --web   # approve a new token in the browser

# Or mint an API token on /_account/pat, where "gq (command line)" fills the form in, or on the server with
# `gitquarry token create --user NAME --label TEXT --use gq --repo OWNER/NAME:developer --out token.txt`, then:
gq auth login --host https://git.example.com --with-token < token.txt
gq auth status
```

| Command | What it does |
| --- | --- |
| `gq auth login --web [--use USE] [--repo REPO]... [--group GROUP]... [--no-browser]` | Get a token by approving it in the browser (see [below](#logging-in-through-the-browser)) and store it |
| `gq auth login --with-token` / `status` / `logout` | Store (from stdin, checked against `/whoami`; in the system keyring if there is one), show, forget a token |
| `gq repo list` / `view` / `create` / `fork` / `edit` | Repos the token names; create needs `repo:create`, in your namespace or a group you own (or, with `create_in` at `instance`, an instance admin in any). `edit` makes a repo private or archives it; another visibility, or unarchiving, is done in its settings on the web |
| `gq code tree` / `cat` / `log` / `diff` / `search` | Read a repo at any revision; `cat --lines A:B`, `search` is a fixed string |
| `gq search QUERY [--type repos\|merges\|commits\|code] [--repo NAME] [--namespace NS] [--status S]` | Search across the token's repos (`GET /_api/v1/search`); `--type code` needs `--repo` |
| `gq code commit --branch B -m MSG --put PATH=FILE --delete PATH --move FROM=TO [--base SHA] [--create-branch]` | Commit local files to a branch that is neither the default nor protected; without `--base`, the branch's head now |
| `gq token add-repo UID... [--ceiling TIER]` | Name repos this token created or forked for itself, by the uid `gq repo create` or `fork` printed (a token made to [add what it creates](api.md#creating-repos); 32 per call, 256 per token; a repeat changes nothing) |
| `gq token audit [--since TIME] [--action ACTION]` | What this token did (`GET /_api/v1/tokens/self/audit`), newest first |
| `gq token edit [UID] [--label TEXT] [--permission RESOURCE:LEVEL]... [--remove-permission RESOURCE:LEVEL]... [--adds-created BOOL] [--create-in PLACE]... [--groups PLACE]... [--packages-in PLACE]... [--repo REPO:TIER]... [--add-repo REPO[:TIER]]... [--namespace UID:TIER]... [--no-namespaces] [--path REPO:PATH]... [--expires-days N]` | Change a token of yours (this one without a uid), keeping its secret (`tokens:write`, or nothing to take from this token itself). This token must have every permission, repo, tier and path the other has, even to take from it or rename it, so it can't edit a git token. The other gets more only if this one also has all it ends up with and lasts as long, and can't be renewed past this one's expiry afterwards. The rest is done on `/_account/pat`; revoking needs only `tokens:write`. An admin's `admin_tokens:write` takes access or time from anyone's that this token covers. `--repo`, `--namespace` and `--permission` take the place of all the token has of that kind; `--add-repo` (a new repo gets `reporter` without `TIER`) and `--remove-permission` (the whole resource goes) change one and keep the rest. `--namespace` is a group or personal namespace by uid, `--no-namespaces` takes all off. On this token `--add-repo`, `--repo` and `--path` need `tokens:read`. `PLACE` is `own` or a uid. `--scope` still takes the [older names](api.md#what-a-token-may-do) instead of `--permission`, with a warning; `--packages-in` goes with them when the token gets packages |
| `gq token renew [UID] [--days N]` / `revoke [UID] [--yes]` | Push a token's expiry to N days from now (default 90, or 30 for a `sensitive` or `administration` one), within [the maximum of what it can do](api.md#lifetime), or revoke it (asks first); this token unless a uid is given. Another token is never renewed past this one's expiry, nor can it renew itself past that date afterwards. Revoking is also what makes room in an account that has its [100 tokens](api.md#how-many) |
| `gq token list [--user NAME]` / `view UID` | Your tokens (`tokens:read`), or a user's for an admin (`admin_tokens:read`), with what each may do and where: the repos and namespaces it names and where it creates repos, reaches groups and packages. `gq auth status` shows the same for the token in use |
| `gq user list [--username NAME]` / `view [NAME]` / `edit [NAME]` | Look users up; your own preferences (`--theme`, `--text-size`, `--density`, `--locale`); an admin's `--storage-quota BYTES\|none`. Who is an instance admin is changed on `/_users` |
| `gq user create NAME` | Create a user (admin, `admin_users:write`). Nobody can sign in to a new one until an admin adds a password, a key or an email on `/_users`, where they may make it an instance admin too, and where they delete one |
| `gq group list` / `view` / `create [--parent PATH]` / `edit` | Groups, by path; `groups:read` to read them, `groups:write` to create a subgroup or edit one of yours (see [Managing groups](api.md#managing-groups)), `admin_groups:write` for the rest. An admin deletes one on `/_groups` |
| `gq group member add` / `edit` / `remove GROUP USER [--role ROLE]` | A group's members (its owners, with `groups:write`; `admin_groups:write` doesn't do it), up to `developer`: a maintainer or an owner is given, changed or removed on `/_groups` |
| `gq branch create NAME --target REV` / `delete NAME [--sha SHA]` | Create a branch at a branch, tag or commit; delete one, never the default nor a protected one, with `--sha` only while it is still there. Both need `refs:write` (see [Branches and tags](api.md#branches-and-tags)) |
| `gq tag create NAME --target REV` / `delete NAME [--sha SHA]` | The same for a lightweight tag; one with a release isn't deleted |
| `gq rules view` / `edit` / `default-branch BRANCH` | A repo's protected branches and tags, branches that need signed commits, required reviewers, LFS limit, topics and template flag, and its default branch. Needs `rules:write`, also to view (see [Rules and default branch](api.md#rules-and-default-branch)). In `edit` a list replaces the whole one and `""` empties it; changing the default branch, taking off a protection, a signed branch or a reviewer, or lifting or raising the LFS limit, needs an owner of the repo or of its group (a grant on the repo alone isn't enough) and a token whose ceiling is owner |
| `gq webhook list` / `delete ID` | A repo's [webhooks](api.md#webhooks): their host, events and state, with `webhooks:read`; delete one, with `webhooks:write`. Creating or changing one is done in the repo's settings on the web |
| `gq repo member list` / `add` / `edit` / `remove USER [--role ROLE]` | [Who was given access](api.md#who-has-access) to a repo, with `members:read`; give, change or take it away with `members:write` and `profile:read`, up to `developer`: a maintainer or an owner is given, changed or removed in the repo's settings on the web |
| `gq mr list` / `view` / `diff` / `create` / `comment` / `review` / `edit` / `close` / `reopen` / `ready` / `draft` / `merge` | Merge requests, by number; `merge` needs a token with `merge:write`, not just `merge_requests:write` |
| `gq mr issue list` / `add` / `remove MR ISSUE...` | The issues linked to a merge request; `add` takes `--close` or `--no-close`, which stands above a `closes #N` in the text (needs `issues:write` and `merge_requests:write`) |
| `gq release list` / `view` / `create` / `edit` / `delete` | Releases, by tag |
| `gq issue list` / `view` / `create` / `edit` / `close` / `reopen` | Issues, by number (`issues:read` to read, `issues:write` to change). `list --q QUERY --status S` takes the tracker's search syntax; `view --timeline` adds comments and events; `create` takes `--title`, `--body`, `--priority`, `--kind`, `--confidential` and `--parent NUMBER`, which files it under that issue in the same write; `edit` takes `--title`, `--body`, `--label`, `--assignee`, `--milestone`, `--priority`, `--kind`, `--parent NUMBER\|none` (these two refused if the levels of the issue and its parent or children don't fit), `--time-estimate DURATION\|none`, `--confidential` or `--public` ([confidential issues](#confidential-issues)) and `--if-match VERSION` |
| `gq issue kinds` | The kinds the repo's issues may have, with their levels: a child's level number must be higher than its parent's (`issues:read`) |
| `gq issue comment list` / `add` / `edit` / `delete` | An issue's comments; `edit` takes `--if-match` with the comment's `etag`, `delete` asks first |
| `gq issue related list` / `add` / `remove ISSUE OTHER...` | The issues related to one: a link both show, with no other effect |
| `gq issue ask ISSUE --to USER TEXT` / `answer ISSUE ID TEXT` / `questions [ISSUE]` | [Questions](api.md#questions-on-an-issue) put to one person (`-` as TEXT reads stdin); only that person answers. `questions` lists those of one issue or of the whole repo, `--mine` those put to the token's owner, `--state open\|answered\|withdrawn\|all` |
| `gq issue time add ISSUE DURATION` / `list` / `edit` / `delete` | [Time](api.md#time-on-an-issue) logged on an issue. `DURATION` is `1h30m`, `2h`, `1.5h`, `1,5h` or `90m`; `add` takes `--date YYYY-MM-DD` (default: today in local time) and `--note`; `edit ENTRY` takes `--time`, `--date` and `--note`; `delete ENTRY` asks first. `issue view` and `milestone view` show the totals (minutes in `--json`) |
| `gq issue subscribe` / `mute` / `unsubscribe` / `subscription ISSUE` | What an issue [tells you](api.md#notifications): every comment, only a mention, an assignment, a question for you or an answer to yours, or the default; `subscription` shows which. Takes `issues:write`, and reporter is enough |
| `gq notifications list [--unread]` / `read ISSUE... \| --all` | The issues that mentioned you, were assigned to you, have a question for you or an answer to yours, or that you follow, in every repo the token reaches; `read` marks them, named as `namespace/name#number` (`issues:read` to list, `issues:write` to mark; confidential ones with `confidential_issues` too) |
| `gq issue merges ISSUE` | The merge requests linked to an issue, and whether each closes it |
| `gq issue batch --input FILE\|-` | Up to 100 creates, edits, closes, reopens and comments from a JSON file in one request (`POST .../issues/batch`); not a transaction, exits 0 when the batch ran, whatever each operation answered |
| `gq milestone list` / `view` / `create` / `edit` / `close` / `reopen` | Milestones, by number; `--due-date` and `--start-date` as `YYYY-MM-DD` or `none`, `edit --if-match VERSION` |
| `gq board show` / `add-card` / `move-card` / `remove-card` | The kanban board: columns by `index`, cards by `id`; `add-card --column I (--issue N \| --mr N \| --note TEXT)`, `move-card ID --column I [--position P]`; `remove-card` asks first |
| `gq board columns` / `add-column` / `edit-column INDEX` / `remove-column INDEX` | The board's columns, with `tracker_settings:write`, also to view: `--name`, `--state STATE` and `--wip-limit N` (`""` for none), `--position P` to move one with its cards, `--if-match VERSION`; `remove-column` takes one without cards and asks first |
| `gq tracker-settings view` / `edit` | The labels, states, priorities and kinds a repo's issues can have, with `tracker_settings:write`, also to view; changing all but the labels takes `issues:write` and `confidential_issues:write` too (see [What issues can be](api.md#what-issues-can-be)). In `edit`, `--label NAME:COLOR`, `--state "ID \| NAME[ \| terminal]"`, `--priority "ID \| NAME"` and `--kind "ID \| NAME[ \| LEVEL]"` are repeated for each entry, and together replace the whole list |
| `gq release asset upload` / `download` / `delete` | Release assets, streamed both ways; `download -o -` writes to stdout |
| `gq api <METHOD> <PATH> [-F k=v] [-f k=v] [--input FILE]` | Any `/_api/v1` endpoint, raw JSON out |
| `gq api spec` | The OpenAPI document of every endpoint (`GET /_api/v1/openapi.json`); `gq api GET /` prints the index |
| `gq api batch ID=PATH... [--input FILE]` | Up to 20 `GET`s in one request (`POST /_api/v1/batch`), raw JSON out; exits 0 when the batch ran, whatever each read answered |
| `gq mcp` | An MCP server over stdio with tools for code, merge requests and issues, for an AI client; read-only unless `--allow-write` (see [below](#mcp-server-gq-mcp)) |
| `gq completion <shell>` | Shell completion script |

The repo is `-R/--repo namespace/name` (nested groups allowed), or `GQ_REPO`;
`gq repo view|fork|edit` also take it as an argument, which can't be given
together with `-R`. `gq repo`, `gq code`,
`gq branch`, `gq tag`, `gq rules`, `gq webhook`, `gq mr`, `gq release`, `gq issue`, `gq milestone`, `gq board` and `gq tracker-settings` look its uid up with `?full_name=` first, as
`gq search --repo` does (which never reads `GQ_REPO`, so a search stays
across repos unless asked). Every command has
`--help` with examples.

**Repo timestamps.** Every repo answer carries `created_at` and `updated_at`
(RFC 3339, UTC), stored in the repo's own config (`RepoConfig`). `created_at`
is set when the repo is created, forked, made from a template or seeded from a
peer; `updated_at` moves on every write of that config: settings edits, pushes,
being forked or starred. A repo created before 0.7.0 answers `null` for
`created_at`, and for `updated_at` until its config is next written; nothing
backfills them.

### Logging in through the browser

`gq auth login --web` gets a token without showing it anywhere: not in the
terminal, nor in an address, nor on a page.

1. `gq` prints an address, a code and a confirmation, and opens the address in the
   browser. Where there is no screen, over SSH for one, or with `--no-browser`, open
   it yourself, on that computer or another.
2. The page, once you are signed in, shows the code, which computer asks and from
   which address, and the form of a new token. `--use` (`gq`, the default, `create`,
   `agent`, `packages`, `review` or `release`), `--repo` and `--group` only fill it
   in: change what you like, and what you approve is what the token gets.
3. To approve it, type the confirmation of your terminal and confirm it is you, as
   for any new token.
4. `gq` collects the token, checks it and stores it as below. If it can't store it,
   it revokes it.

A login waits 10 minutes to be approved and works once. **Approve only a login you
have just started yourself.** Whoever starts it gets the token, so if somebody sends
you such an address, or asks for the confirmation or tells you one, deny it. Your
tokens are on `/_account/pat`, where you can revoke them.

It takes a server with its web UI on, from GitQuarry 0.9.0. Use `--with-token` with
any other, and in CI.

### Server and token

The host is `--host`, else `GQ_HOST`, else the host last
logged in to. The token is `GQ_TOKEN`, else the one `gq auth login` stored for
that host. `--token-store` (or `GQ_TOKEN_STORE`) says where login puts it:

| Value | Where the token goes |
|---|---|
| `auto` (default) | The system keyring; the hosts file when there is none, with a note saying why |
| `keyring` | The system keyring; fails when it can't be used, storing nothing |
| `file` | The hosts file, in plain text; the keyring isn't contacted for the new token. Refused on Windows |

On Windows the token is only ever kept in Credential Manager: `gq` can't check
there who else can read a file. `auto` fails instead of falling back to the
hosts file, and a token found in that file is refused until you log in again
(revoke it if others could read it). Where Credential Manager is out of reach,
as in some remote sessions, set `GQ_TOKEN`. The credential stays on that
computer: it doesn't follow a roaming profile to others of the domain, so log in
on each one. One that an earlier development build of `gq` let roam is made
local the first time it is used; copies already made elsewhere are out of reach,
so revoke that token if that matters.

The keyring is the Secret Service on Linux (GNOME Keyring, KWallet, KeePassXC),
the Keychain on macOS and Credential Manager on Windows. Servers and CI rarely
have one, so `auto` ends in the file there; set `GQ_TOKEN_STORE=file` to skip
the attempt, and any wait for an unlock prompt. Login prints where the token
went (`token_store` and `note` with `--json`), and `gq auth status` where the
one in use came from: `env`, `keyring` or `file`.

The hosts file is `$XDG_CONFIG_HOME/gq/hosts.toml`; without that variable,
`~/.config/gq/hosts.toml` on Linux and macOS and `%APPDATA%\gq\hosts.toml` on
Windows:

```toml
# Written by gq. May hold API tokens: keep it mode 0600.
default = "https://git.example.com"

[hosts."https://git.example.com"]
store = "keyring"
user = "alice"

[hosts."https://git.internal"]
token = "gqpat_..."
user = "alice"
```

Logins and logouts take turns through `.credentials.lock` next to it, so several
at once are safe. That file is always empty; leave it there. One that has waited
30 seconds for another, such as one stopped at the keyring's unlock prompt,
fails and changes nothing. The next login or logout also deletes any temporary
copy of the hosts file that an interrupted one left.

A token already in the file stays there and keeps working. To move it to the
keyring, log in to that host again; with `--token-store file` the same moves it
back. The previous copy is removed either way. `gq auth logout` removes the
token from wherever it is, and fails without forgetting the host if the keyring
is locked or out of reach. Keyring entries belong to one hosts file: move that
file, or point `XDG_CONFIG_HOME` elsewhere, and you have to log in again. A `gq`
from before the keyring can't read a file with `store` in it.

On Linux and macOS `gq` writes the file 0600 in a 0700 directory and refuses to
read it when group or others can. There is no `--token` flag, so a token never
lands in shell history or a process listing, and `gq` never prints it (`--verbose` traces
method, URL and status only). `http://` is refused except to `localhost`,
`127.0.0.1` and `::1` unless `--allow-http`; redirects are followed only within
the same origin.

**Output.** Without `--json`, results are text for a person on stdout and
notes (next page, truncation, records the server couldn't read,
confirmations) on stderr. With `--json`, stdout
is exactly one JSON document: the server's answer as it sent it (lists keep
`items`, `next_cursor` and, where a damaged record can be missing,
`unreadable`), or on failure
`{"error": {"status", "code", "message", "hint"}}`, with a one-line message on
stderr. `code` is the server's (`not_found`, `stale_head`, `merge_conflict`,
...) or the client's (`usage`, `not_logged_in`, `config`, `network`, `io`,
`invalid_response`, `aborted`). Lists take `--limit` and `--cursor`; `--all`
follows `next_cursor` up to 1000 items and keeps the cursor to resume from.

**Writes.** `--dry-run` sends `?dry_run=true`: the server checks everything
and answers what it would do, changing nothing. `release asset upload
--dry-run` sends no file, only its size as `?size=`, which the server checks
against the 2 GiB cap. Each run sends a fresh
`Idempotency-Key`; pass `--idempotency-key` to make a retry of the same write
safe. `branch delete`, `tag delete`, `mr merge`, `release delete`, `release asset delete`, `issue comment delete`, `issue time delete`, `issue edit --public` (and an `issue batch` that publishes an issue), `board remove-card`, `token revoke`,
and `group member remove` ask y/N on a
terminal and otherwise refuse with exit 2 unless `--yes`. A read answered
429 with a short `Retry-After` is retried once.

**Tracker versions.** `issue view` and `milestone view` add the `ETag` header
to the JSON as `etag`, and `issue comment list` carries each comment's own;
`--if-match VERSION` (the value as shown, quotes optional, or `*`) on `issue
edit`, `issue comment edit` and `milestone edit` holds the write to that
version. A stale one, or a change that landed between the command's read and
its write, exits 5 with `error.code` `edit_conflict` and writes nothing: view
the item again and redo the edit. Board writes have no version; one that lost
a race with another writer is the same exit 5. Every tracker write takes
`--dry-run` and `--idempotency-key` like the others. A server without
`[tracker]`, or whose tracker does not answer, exits 8 with code
`tracker_unavailable`; a token without `issues:read` or `issues:write` exits
3 with code `forbidden`.

<a id="confidential-issues"></a>**Confidential issues.** A [confidential
issue](api.md#the-issue-tracker) is seen only by the repo's developers, its
author and its assignees, and by a token only with `confidential_issues` besides
`issues`: without it `gq` is told there is no such issue and lists leave it out.
`issue create --confidential` files one and `issue edit --confidential` marks
one, both with `confidential_issues:write`. `issue list` and `view` show
`confidential` beside the status (the `confidential` field in the JSON), as
`issue related list` and `mr issue list` do for each issue they name, and
`issue list --q is:confidential` keeps only those. `issue edit --public` takes
the mark off, which publishes the whole history (former titles, comments,
timeline and questions): it asks first and holds to the version read before
asking, so anything added since is exit 5 and the issue stays confidential. A
script passes `--yes`, and `--if-match` with the `etag` of the `view` it
reviewed, or whatever was added after that is published too. In `issue batch`,
an edit with `"confidential": false` needs its own `if_match`, and the batch
asks first (`--yes` to skip).

**Audit.** `GET /_api/v1/tokens/self/audit` (any API token, no permission needed,
rate-limited like every read) lists the writes the token itself made through
the API, newest first: `{items: [{at, action, repo, request_id, outcome}],
next_cursor}`. `repo` is the repo's current name (`null` for an event about
no repo), `request_id` the write's `Idempotency-Key` (`null` without one) and
`outcome` is `ok`, since only completed writes are recorded. It takes
`?since=` (RFC 3339, inclusive), `?action=` (such as `repo.create`), `limit`
and `cursor`. Another token's events never show, nor the client address,
user agent or details the instance-wide audit page keeps. An event about a
repo shows only while the token may read that repo: one it names at the
lower of its ceiling and your permission, one it created or forked but has
not added at your permission capped by its permissions; a token confined to
paths sees only the repos it names. Revoking the token deletes its trail.

**Exit codes.**

| Code | Meaning |
| --- | --- |
| 0 | success |
| 1 | any other error (bad response, local file, config, aborted) |
| 2 | usage error, or a destructive command without `--yes` and without a terminal |
| 3 | not authenticated or not allowed (401, 403, no token configured) |
| 4 | not found (404) |
| 5 | conflict or failed precondition (409, 412) |
| 6 | rate limited (429; the message gives `Retry-After`) |
| 7 | network or transport failure (DNS, refused, TLS, timeout) |
| 8 | server error (5xx) |

**For agents.** Set `GQ_HOST`, `GQ_TOKEN` and `GQ_REPO` once, add `--json`, and
branch on the exit code and `error.code`:

```sh
export GQ_HOST=https://git.example.com GQ_TOKEN=... GQ_REPO=team/api
gq api spec                                    # every endpoint, its parameters and permissions
gq code tree src --json                        # what is there
gq code cat src/auth.rs --lines 1:120 --json   # read a file without cloning
gq code search "fn login" --json               # find where something lives
gq code log src/auth.rs --limit 5 --json       # who touched it last
gq code commit --branch fix-login --create-branch --put src/auth.rs=auth.rs -m "Fix login redirect" --json
gq mr create --source fix-login --target main --title "Fix login redirect" --json
gq mr view 12 --json                           # reviews, head_sha, mergeability
gq mr diff 12                                  # from the merge base, as a patch
gq mr review 12 --approve --head <head_sha> --json
gq mr merge 12 --strategy squash --dry-run --json && gq mr merge 12 --strategy squash --yes --json   # needs merge:write
```

A large file comes back cut on a line boundary with `"truncated": true` and
`end_line`; ask again with `--lines <end_line+1>:`.

## MCP server (gq mcp)

`gq mcp` lets an MCP client (Claude Code, an editor, any agent) read and search
code, merge requests and issues on a GitQuarry server and, only with
[`--allow-write`](#writing---allow-write), propose changes. The client starts it as
a subprocess and speaks JSON-RPC with it over stdin and stdout; it opens no
port, needs nothing on the server beyond `/_api/v1`, and exits when the client
closes stdin. It answers clients of MCP revision `2026-07-28` (no handshake,
`server/discover`) and earlier ones that open with `initialize`. A line that isn't
JSON is answered with the JSON-RPC error -32700 and a null `id`.

**Token.** Create one for the agent on `/_account/pat` (kind "API"), never your
own:

| Setting | Recommended |
| --- | --- |
| Permissions | `contents:read`, and `issues:read` if the agent should read issues. For `--allow-write`, `contents:write`, `merge_requests:write` and `issues:write` instead, only those it needs |
| Repos | Only the ones the agent needs, with the lowest ceiling that reads them |
| Paths | A path list, if part of a repo is enough. Reading the root, whole-repo history and diffs, merge requests, and `search` by commit or merge request then answer `forbidden` or nothing. Issues are not files: a path list doesn't limit them |
| Expiry | Short; `gq token renew` extends it |

At startup `gq mcp` asks the server what the token holds and refuses one with any
[permission](api.md#what-a-token-may-do) but `contents`, `merge_requests`, `issues`, `releases` and
`packages`, `read` or `write`, and `fork:write` (exit 1), with or without `--allow-write`:
so `confidential_issues:*`, `refs:write`, `rules:write`, `tracker_settings:write`, `webhooks:*`, `members:*`, the scopes `repo:admin`, `repo:create`, `repo:merge`, `account:*` and `admin:*`, and a permission newer than
this `gq`, are refused. The ones that write are accepted without that
flag but no tool writes with them, and no tool uses `releases`, `fork` or `packages` at all.
`confidential_issues` is refused because a text the agent reads could have it copy a
confidential issue where others see it.

A token can be given more while `gq mcp` runs, so each call is checked. A write
asks the server what the token holds before it is made. What a read or a write
is then answered is handed over only if its
[`X-GitQuarry-Token-Version`](api.md#token-version) is that of a token already
checked, which costs no further request; a permission given and taken off again
while a call runs is noticed by it. From the first check that finds a permission
`gq mcp` refuses, every tool fails with the code `config`, naming it, and what
that call had read is dropped. A write that was under way then may have been
made, and the error says so. Taking the permission off again is not enough:
`gq mcp` has to be started again. Any other change to the token while a call
runs also drops its answer with `config`, and calling again works. A call whose
check fails (network, `rate_limited`, a revoked token) fails too.

Against a server that sends no such header, `gq mcp` asks again after each
call instead, and misses a permission given and taken off again while one call runs.

The server has to be of the same version as `gq` or newer. An agent
that also has a shell could use any of them: leave them out. Only the tools the token can use are offered: the issue ones need
`issues`, the merge request ones `merge_requests` and `contents`, and all the others but `whoami` `contents`.

**Client configuration.** The common form:

```json
{
  "mcpServers": {
    "gitquarry": {
      "command": "/usr/local/bin/gq",
      "args": ["mcp"],
      "env": {
        "GQ_HOST": "https://git.example.com",
        "GQ_TOKEN": "gqpat_..."
      }
    }
  }
}
```

`GQ_HOST` and `GQ_TOKEN` are the only source of the server and the token.
`hosts.toml` is never read, so the agent can't end up with the token you logged
in with, and `--host` and `--allow-http` are refused: `http://` works only for
`localhost`, `127.0.0.1` and `::1`. The client stores the token in that file in
clear, so keep it private and out of git, or have the client fill the variable
from its environment if it can. The token is never written to stdout or stderr.
A failure to start is one line on stderr and the usual exit code; `gq mcp
--verbose` also traces each request there.

**Tools.** A repo is given as `namespace/name`.

| Tool | Arguments (optional in brackets) | Reads |
| --- | --- | --- |
| `whoami` | `[limit, cursor]` | The token, what it may do and the repos it names |
| `list_repos` | `[namespace, limit, cursor]` | Repos the token can read |
| `get_repo` | `repo` | One repo |
| `get_tree` | `repo, [path, rev, limit, cursor]` | One directory |
| `get_blob` | `repo, path, [rev, start, end]` | A text file, or lines of it |
| `search_code` | `repo, query, [path, rev, ignore_case, limit, cursor]` | Lines containing a fixed string, in one repo |
| `search` | `query, type (repos, merges or commits), [status, repo, namespace, limit, cursor]` | Repos, merge requests or commit subjects, across the token's repos |
| `list_commits` | `repo, [path, rev, since, limit, cursor]` | Commits, newest first |
| `get_diff` | `repo, base, [rev, path, start, lines]` | Changed files and a unified patch |
| `list_merge_requests` | `repo, [status, query, limit, cursor]` | Merge requests, newest first |
| `get_merge_request` | `repo, number, [start, lines, comments_start, reviews_start, limit]` | One merge request with its description, conflicts, reviews and comments |
| `get_merge_request_diff` | `repo, number, [path, start, lines]` | What a merge request changes from the merge base, from a fork too |
| `list_issues` | `repo, [status, query, limit, cursor]` | Issues, newest first |
| `get_issue` | `repo, number, [start, lines]` | One issue with its body and time totals; no tool logs time |
| `list_issue_comments` | `repo, number, [limit, cursor]` | An issue's comments, oldest first |
| `list_issue_kinds` | `repo` | The repo's issue kinds, with the level that decides which may sit under which |
| `list_issue_questions` | `repo, [number, mine, state, limit, cursor]` | Questions put on issues and their answers |

`status` is `open` (the default), `closed` or `all`; a merged merge request
counts as closed. `query` in `list_issues` takes the filters of `gq issue list
--q`.

Each answer is the API's JSON as text. A failed call is a tool result with
`isError` and `{"error": {"status", "code", "message", "hint"}}`; a repo the
token can't read is the same `not_found` as one that doesn't exist, and on a
server without an issue tracker the issue tools answer `tracker_unavailable`. A
message or hint over 2000 bytes ends in `[truncated]`.

Answers are kept small, and say so when something is missing:

- Lists hold 20 items unless `limit` (at most 100) says otherwise;
  `next_cursor` gets the next page. A string over 2000 bytes in an item ends in
  `[truncated]`, and so does a list of over 100 names or paths in one.
- `get_blob`, `get_diff` and `get_merge_request_diff` answer 400 lines by default, and at most 2000 lines
  and 64 KiB. A cut one has `"truncated": true`, a `note`, and `next_start`, the
  `start` to go on from. The diffs list at most 100 files.
- `get_issue` cuts the body the same way. `get_merge_request` answers up to
  400 lines and 32 KiB of the description, and 20 comments and 20 reviews
  unless `limit` says otherwise; `comments_next_start` and
  `reviews_next_start` are the `comments_start` and `reviews_start` to go on
  from, out of `comments_total` and `reviews_total`. Both it and `gq mr view`
  fetch the comments and reviews the API's view has no room for.
- The text of one `get_merge_request`, `list_issue_comments` or
  `list_issue_questions` answer is at
  most 64 KiB. Past that the longest comments, reviews, questions and answers end in `[truncated]`;
  a smaller `limit` shows more of each.

### Writing (--allow-write)

With `"args": ["mcp", "--allow-write"]` the server also offers these tools, as
far as the token's permissions go. Without the flag they are neither listed nor
callable, whatever the token holds.

| Tool | Arguments (optional in brackets) | Permission | Writes |
| --- | --- | --- | --- |
| `create_commit` | `repo, branch, base_sha, message, changes, [create_branch, dry_run]` | `contents:write` | One commit on a branch |
| `create_merge_request` | `repo, source_branch, target_branch, [source_repo, title, description, dry_run]` | `merge_requests:write` | A merge request; `source_repo` is the fork the source branch is in |
| `comment_merge_request` | `repo, number, body, [dry_run]` | `merge_requests:write` | A comment on its thread |
| `create_issue` | `repo, title, [body, kind, parent, dry_run]` | `issues:write` | An issue, filed under `parent` when given |
| `comment_issue` | `repo, number, body, [dry_run]` | `issues:write` | A comment |
| `set_issue_parent` | `repo, number, parent, [dry_run]` | `issues:write` | The issue's parent, in place of the one it has; `parent` 0 clears it |
| `ask_issue_question` | `repo, number, to, body, [dry_run]` | `issues:write` | A question to one person |

There is no tool to merge, review, close, edit a text or delete, to answer or
withdraw a question, nor for releases, settings or tokens. They act as the token's owner, and each write is audited
and fires the repo's webhooks as any other. All of them need a ceiling of
developer or higher on the repo; `create_commit` and the issue tools need its
owner to be a developer there too.

- `changes` is a list of `{"op": "put", "path", "content"}` (or
  `content_base64`, and `executable`), `{"op": "delete", "path"}` and
  `{"op": "move", "from", "path"}`, with the limits of
  [the API](api.md#committing-through-the-api).
- The default branch and protected ones are refused (`forbidden`), and the hint
  points to `create_merge_request`. `base_sha` is the head the agent based its
  change on, the `revision` of its reads; if the branch has moved since, the
  answer is `stale_head` and nothing is written.
- `dry_run` checks a call and answers what it would do. Every answer has
  `dry_run`, so a check can't pass for a write.
- Each write carries an `Idempotency-Key` that `gq mcp` sets. When the answer is
  lost, it repeats the request up to twice under the same key; if that isn't
  enough the call fails with `network`, and the agent calling again with the same
  arguments, in the same session, still gets the first answer instead of a second
  write. After a server error (5xx) that isn't certain, and the hint says to look
  first. A call the client cancelled counts as one whose answer was lost, even if
  the answer was already on its way. Once a call has succeeded, the same call is a
  new write.

The tools are marked with MCP annotations (`readOnlyHint` false, and
`destructiveHint` on `create_commit`, which can replace and delete files on its
branch, and on `set_issue_parent`, which replaces the parent), which clients use to decide what to confirm. They are hints, not a
barrier: keep the confirmation of these tools on, and read what is about to be
published.

**What to watch for.** Files, commit messages, descriptions, issues and
comments are written by other people (whoever can open an issue on a repo can
put text in front of the agent), and a model may follow instructions hidden in
them. The worst case is an agent that reads a private repo and is told to publish
it in an issue or a commit somewhere others can read. Without `--allow-write`
`gq mcp` can't write, but the client's other tools can; with it, name in the
token only repos whose readers may see each other's contents. Don't give one
agent both private repos and a way to publish, and keep the client's
confirmation prompts on. Every request counts against the token's rate limit, and
checking the token takes one more for each read and two for each write. A repo's
name is looked up with one more request, which later reads reuse for a minute and
every write repeats, so that it can't land in another repo that has just taken
the name.
