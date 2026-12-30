# External mirror — push/pull against GitHub, GitLab, Gitea/Forgejo and any git host

Scope: the `gitquarry-mirror-external` crate (`ExternalMirror`, the ref sync
engine, Track B merge-request sync) and `gitquarry-forge-clients` (the REST
adapters). The publish mirror (`docs/publish-mirror-concept.md`,
`docs/publish-mirror-inbound-concept.md`) lives in the same crate but is a
different feature and is not covered here.

This is the document the crate's source comments cite
(`access.rs`, `engine/`, `lib.rs`, `mr_sync/mod.rs`, `forge-clients/src/lib.rs`,
`webui/.../mirrors.rs`, `wire/merge_request.rs`). The anti-loop rules of inbound
MR comments are in §2.7 and in the module doc of `mr_sync/mod.rs`.

**Status.** §1-§2 describe what is built. §3 on is the design accepted by the
owner in kb #278 (from the report in kb #251, extended by #295-#298), written
before it was built. Much of it has been built since, release and asset sync
included, while some "planned: task #N" markers and "today" tables still say
otherwise. Where this document and the code disagree, the code is right; what
release sync does for a user is in [mirror-releases.md](mirror-releases.md).

**Notation.** `[V]` is a statement verified in the code (file and symbol
cited; line numbers are of this tree and drift). `[P]` is the accepted design,
not built. `[?]` is something nobody has verified; §14 collects them.

## 1. What an external mirror is

One `ExternalMirror` entity ties one gitquarry repo to one repository on a
forge that is not a gitquarry instance. A repo can have several, even against
the same forge (`generate_mirror_id`, random 64-bit hex). Each is stored as an
`s3db` object under `repos/<uid>/mirrors/<id>` (`access.rs`,
`mirrors_collection`); the repos that have at least one enabled mirror are
indexed in `.conf/index/mirrors-enabled/<uid>` (`domain::refresh_mirrors_enabled_index`)
so the sweep finds them without listing every repo. `[V]`

Two independent tracks run per mirror:

- **Track A, refs.** Branches and tags move between the repo and the remote
  with plain git (`ls-remote`, `fetch`, `push`). Always on while the mirror is
  `enabled`.
- **Track B, merge requests.** Opt-in per mirror (`sync_merge_requests`):
  merge requests and their comments are synced through the forge's REST API
  (§2.7).

Releases (`domain/release/`, `releases/<tag>/` in the bucket) sync in a phase
that follows Track A on mirrors with `sync_releases` on (`releases/`, §9 and
[mirror-releases.md](mirror-releases.md)).

### 1.1 Record `[V]`

`ExternalMirror` (`access.rs`), every field `#[serde(default)]`:

| Field | Meaning |
|---|---|
| `id`, `label`, `created_at`, `updated_at` | identity and display |
| `remote_url`, `token`, `provider` | endpoint and credential; `provider` is `GitHub`, `GitLab`, `Codeberg` or `Other` |
| `remote_generation` | a new random id each time `remote_url` changes, empty until it does: which remote the state below is about ("A new URL") |
| `direction` | `PushOnly`, `PullOnly`, `Bidirectional` (default); `allows_push`/`allows_pull` |
| `enabled` | the sweep skips a disabled mirror |
| `branch_patterns` | globs (`git::codeowners::segments_match`); empty means every branch |
| `tag_patterns` | the same globs for tags (short names); empty means every tag (#257) |
| `move_tags` | lets the sync move a tag that moved on one side since `last_synced` (§2.5, #257) |
| `last_synced` | ref name to the last sha this mirror synced: the three-way comparison's memory (§2.3) |
| `ref_status` | ref name to `InSync` / `Diverged` / `Error(text)`, UI-facing, kept apart from `last_synced` so a failing ref never loses its last good sha |
| `ref_status_reasons` | ref name to why its status is what it is (`TagMoved`, `NotACommit`, ...), written in the same write as the status (`set_ref_status_with_reason`) |
| `last_error` | what the last sync didn't do: a failure (credential rejected, host unreachable) or something it held back on purpose; `None` when it recovered |
| `last_notice` | set when `last_error` is no failure: its kind (diverged, deletions held back by a breaker, synced refs a full record has no room for, release conflicts, rate limit, an archived or deleted repo whose mirror waits, a mirror changed during its sync, ...) and names, which the mirrors tab words in the reader's language and `gitquarry mirror list|show` prints as a code |
| `sync_merge_requests`, `mr_export_failures`, `mr_discovery_cursor` | Track B state (§2.7) |
| `rate_limited_until` | Unix time the forge's rate limit ends; the MR and release syncs of a sweep or a pre-serve run send it nothing before (`rate_limit.rs`, §9.4) |

Per-MR links live in a second collection, `repos/<uid>/mirrors/<id>/mr-links`
(`ExternalPrLink`, keyed by the local MR number, `mr_links_collection`), and
under `repos/<uid>/mirrors/<id>/remotes/<remote_generation>/mr-links` once the
URL has changed (`ExternalMirror::remote_key`). Release links (§9.1) do the same.

**A new URL starts the mirror over** (`domain::update`). A ref, a merge request
number, a release id or a cursor of one remote means nothing on another, where
the same number is somebody else's merge request. So the edit clears
`last_synced`, the ref and release statuses, the release list's ETag, the
discovery cursor, the failed exports, the last error and the rate limit, and
draws a new `remote_generation`:

- MR and release links are read from the new, empty prefix. Those of the old
  remote stay in the bucket, unread, until the mirror is deleted. A run that was
  still at the old remote writes its links there, and nothing else of what it
  learnt (`same_remote`, `update_same_remote`); before its next write it stops
  (§8.3).
- A queued deletion carries the generation it was judged on; for another one it
  is asked again, whatever was answered.
- Records of deletions and forced overwrites **on the forge** can't be restored
  any more (`on_former_remote`; the tab says "on a former remote"), since the
  restore would go to the new one. Their objects are kept until the retention
  ends, and those of this repo's own side stay restorable.

Changing the URL back draws a new generation too, and so does a cosmetic edit
such as adding `.git`: the project behind an old URL may have been deleted and
made anew, with its numbers starting over. The cost is duplicates rather than a
write to the wrong object. With `sync_merge_requests` on, the merge requests of
the remote whose branches are here are imported as new local ones, beside those
imported before, and open local ones are offered to it as new; a forge that
already has one open for those branches refuses, which is tried 5 times.
Releases are matched by tag again, without duplicates. Close the leftovers by
hand.

A mirror whose URL was changed by a version without this field keeps the links it
had then: change its URL once more (adding or removing `.git` is enough) to start
it over.

Writes to the record go through a get/modify/put loop with CAS
(`update_mirror`, `UPDATE_MAX_RETRIES = 8`). Error texts stored on the record
are capped at 500 characters (`cap_error`) because they are whatever the forge
said and are re-rendered on every settings load.

### 1.2 Directions `[V]`

`PushOnly`: nothing is ever written locally from the remote; the pull gate is
not even loaded. `PullOnly`: nothing is pushed. `Bidirectional`: both. The
direction also governs Track B: a `PullOnly` mirror never creates, patches,
merges or comments on the external side; a `PushOnly` one imports nothing.

### 1.3 When it runs `[V]`

| Trigger | Where | Notes |
|---|---|---|
| Periodic sweep | `engine::run_periodic_sync`, `SYNC_INTERVAL` = 15 min; up to `REPO_SYNC_CONCURRENCY` = 4 repos at once | also runs the publish sweep after each repo |
| Pre-serve | `gitquarry-server/src/mirror_sync.rs`, `MirrorExternalHook::sync_before_serving`, before every upload-pack/receive-pack | 5 s timeout (`SYNC_BEFORE_SERVE_TIMEOUT`), at most one per repo per 60 s (`MIN_INTERVAL_BETWEEN_SERVES`), in-process clock |
| "Sync now" | `engine::sync_one_mirror_now` | surfaces the error to the click instead of only logging |

A push to the repo does not trigger a sync by itself: the pre-receive hook is
a short-lived process, so the next read or write, or the periodic tick, picks
it up (comment in `mirror/hook.rs`). `[V]`

Locks: a whole sweep of one repo takes `mirror-sweep/<uid>` first
(`sweep_lock_key`), then each mirror's ref sync takes the repo's own lock
(`AppContext::open_mirror`) while it runs, always in that order. Mirrors of one
repo are synced sequentially, highest `sync_priority` first and equal
priorities by id (`engine::sort_by_sync_priority`, #298). A soft-deleted repo is skipped (its refs must not
be pushed to a third party after the owner deleted it), and one deleted while a
sync runs or waits its turn is noticed before the next write (§8.3), as is a
mirror changed meanwhile. `[V]`

Both the pre-serve hook and the periodic sweep call the same
`sync_repo_mirrors`, and each passes a `SyncTrigger` saying which of them
called (#328): `PreServe` from `mirror_sync.rs`, `Sweep` from the periodic
tick, `Manual` from `sync_one_mirror_now`. `SyncTrigger::may_change_history_or_delete`
is `false` only for `PreServe`; a step that moves a ref other than by
fast-forward, deletes one or syncs releases checks it and skips itself. Today
those steps are moving a tag (§2.5), propagating a deletion (§7.2) and
resolving a divergence by conflict level (§6.2). The sweep and "sync now"
take all three; the pre-serve sync none.

## 2. Today: ref sync

### 2.1 One sweep of one mirror `[V]` (`engine::sync_mirror_once`)

1. Check the mirror's host against the instance allowlist
   (`validate::check_host_allowed`; defaults to `github.com`, `gitlab.com`,
   `codeberg.org` plus whatever the admin adds). This is on the sync edge too,
   so narrowing the list stops mirrors stored before.
2. `git ls-remote --refs --end-of-options <url>` with the token passed out of
   band (§2.5). `--refs` drops the peeled `^{}` lines of annotated tags, which
   are not ref names.
3. Open the local bare mirror, compare object formats (§2.6), list local refs.
4. If the direction allows pulling, load the pull gate
   (`gitquarry_core::mirror::policy::InboundGate`): the repo's own push policy
   (protected refs, required signatures, blob ceiling, owner quota) has to
   apply to a pulled ref because it reaches S3 without passing through
   `receive-pack`. A gate that fails to load refuses pulls only, never pushes.
5. Build the set of refs: every `refs/heads/*` and `refs/tags/*` known to the
   local repo, the remote or `last_synced`; branches outside `branch_patterns`
   and tags outside `tag_patterns` are dropped (`deletion::in_scope`, the same
   test the deletion planner uses), and their entries are left as they are.
6. Per ref: skip the fetch when the ref is on one side only or both sides
   agree; otherwise `git fetch <url> <ref>` to bring the remote objects
   (needed even for a push-only mirror, because telling "local is ahead" from
   "diverged" needs both histories). Then plan, then act.
7. One ref failing records `RefSyncStatus::Error` and the sweep goes on. The
   outcome is returned as a `SyncReport` (`pushed`, `pulled`, `diverged`,
   `deleted`, `errors`), because `Err` cannot say "ran, but nothing moved".

### 2.2 Per-ref states

`ref_status` has three values and no more: `InSync`, `Diverged`, `Error`.
`DeletedOneSide` is an engine-internal action that is stored as `Diverged` (an
enum variant "for no behavioural difference" was rejected in the code); only
the `SyncReport` tells them apart, and only a divergence counts as a failure in
`failure_summary`, so somebody deleting a branch does not leave the mirror red.

### 2.3 The three-way comparison `[V]` (`plan_ref_sync`)

Inputs per ref: `local` sha, `remote` sha (each `None` if absent) and
`last_synced`.

| local | remote | last_synced | Action |
|---|---|---|---|
| present | absent | set | `DeletedOneSide`: left alone by the ref loop; the deletion phase that runs before it (§7.2) may propagate it |
| absent | present | set | `DeletedOneSide`: the same |
| present | absent | none | `Push` if the direction allows it |
| absent | present | none | `Pull` if the direction allows it |
| absent | absent | any | forget the entry in `last_synced` |
| equal | equal | differs or none | `Record` (store the sha) |
| differ | differ | any | a branch: ancestry decides: local is an ancestor of remote means `Pull` (if allowed), remote is an ancestor of local means `Push` (if allowed), neither means `Diverged`. A tag: §2.5 |

Two properties of the last row matter for branches:

- Ancestry decides, not "which side moved since `last_synced`". A side that went
  backwards (a force-push on the forge, a history rewrite here) is never
  replayed onto the other. Only a fast-forward syncs.
- `last_synced` is a tombstone in the table's first two rows: a ref missing on
  one side with a recorded sha once existed on both, so it was deleted.
  Re-creating it from the surviving side would undo the deletion on the next
  tick, forever, so the ref loop never does. Propagating the deletion is the
  deletion phase's (§7.2, #258), and only under `deletions` `Confirm` or
  `Auto`.

What the run learned of every ref (the sha both sides hold after a `Push`,
`Pull` or `Record`, a `Diverged` or `Error` status, an entry to forget) is
gathered in `ref_state::RefChanges` and written to the mirror's record in one
CAS after the ref loop, plus one more when conflicts were settled, and not at
all when nothing changed. A failure to record is only logged: it costs a
redundant `Record` next tick. The record is one object of at most 256 KiB:
entries that don't fit are left out and logged, statuses before shas, and 16 KiB
of it are never taken by refs so that `last_error` and the settings can still be
saved.

### 2.4 Pull and push mechanics `[V]`

- **Pull.** In the ref loop, `gate.check(...)` and a prepared-then-aborted
  `git update-ref` transaction (`git_remote::check_ref_update`), which refuses a
  name git wouldn't store. The refs that pass are written together after the
  loop by `pulled_refs::persist_pulled_refs`: one pack of what the manifest's
  tips don't reach, then one CAS of the manifest (8 attempts), then the bare
  repo, the owner's pack-bytes quota and, if a branch moved, the repo's
  last-push stamp (the default branch names it when several moved).
  Each attempt re-reads the manifest and leaves out, as an `Error` of that ref
  alone, one that no longer holds the sha the run planned against, one whose
  name can't coexist with another (`a` and `a/b`), one whose history is
  incomplete here, and the new refs, last first, that would take the manifest
  past its 256 KiB limit. A pulled branch becomes `HEAD` when it names no
  branch; a tag never does. A failed upload or manifest write fails every ref of the
  batch and moves none.
  The manifest goes before the bare repo: a ref moved only in the bare repo
  would look in sync to the next run, which would record it and never write it.
  Refs left in that state by an earlier version are found before the ref loop
  (`unsaved::take_back_unsaved_refs`: the bare repo differs both from the
  manifest it was last synced to and from the one the bucket holds, read past
  the cache, which doesn't know of a push for up to its TTL). First the
  `last_synced` of every mirror of the repo is corrected for all of them,
  whatever the mirror being synced tracks, or a ref would read as deleted here
  once a manifest write drops it: removed for a ref the bucket doesn't have, set
  to the manifest's sha when it named the unsaved one. Then the refs this mirror
  can pull again without losing a commit (the remote is at the same sha or, for
  a branch, ahead of it) are put back at the manifest's sha and pulled. The
  others are neither pushed nor recorded by the run; one the remote holds at
  another sha is reported `Diverged`. The next manifest write drops them from
  the bare repo, maybe the last place with their commits, so the run first keeps
  them as records of a deletion here (`deletion::keep_unsaved`, §8.1), never as
  refs, which a mirror would push. That includes the commits the remote has
  rewritten since, maybe to take a secret out: only a user restoring the record
  makes them a ref again. A branch the bucket has further ahead needs no record.
  A push, a commit through the API or a merge that comes before that run would
  drop them too. `AppContext::open_mirror`, which all three go through, first
  has them kept in the same way (`unsaved::keep_unsaved_refs`), also the ones
  the remote still has: nobody asks it then, and the next run pulls those as
  new. A write that goes straight to the manifest (a branch or tag deleted, a
  tag or release created, the default branch changed) calls
  `AppContext::keep_unsaved_refs` for the same. Only what this host's served
  mirror holds while the manifest hasn't changed can be told apart: not after a
  write from another host or from a `gitquarry` command.
- **Push.** `git push --end-of-options <url> <ref>:<ref>` with no force. The
  crate also has `push_atomic_to_remote_url` and `push_atomic_with_leases`
  (`--atomic` plus `--force-with-lease=<ref>:<expected>`, an empty expected
  meaning "must not exist"); the publish mirror uses them, and Track A uses the
  second to move a tag (§2.5).
  See [git-push](https://git-scm.com/docs/git-push).
- Every git call is bounded by `GIT_OP_TIMEOUT` (300 s) because it runs while the
  repo lock is held. This crate's run without the server account's user or
  system git config, or that of a checkout the server was started in (`isolate`:
  an empty `HOME`, plus the proxy/TLS variables); core's own on the served
  mirror still read the account's.
- Each git process that holds the remote's refs is stopped at 1 GiB of memory
  (over two million refs), with the whole run: a remote can list more of them
  than the memory of this server holds. `ls-remote` has it as a process limit; a
  fetch or a push is watched (`gitquarry_core::git::process_memory`, Linux
  only). The processes that read or write the pack are not held to it, because
  their need grows with the repo: `[mirrors] pack_max_memory_mib` sets a limit
  for each of them, and for the `pack-objects` that stores what was pulled in
  the bucket. There is none by default ([configuration.md](configuration.md)).
- External arguments go after `--end-of-options`.

### 2.5 Tags `[V]` (task #257, `plan_moved_tag`)

Tags have their own planning once both sides hold the tag at different
objects. A new tag (one side only, no `last_synced` entry) is pushed or pulled
as before, and one with a `last_synced` entry missing on one side is a
deletion, propagated or not by §7.2. Tags are compared by the
sha each side advertises (`for-each-ref` locally, `ls-remote --refs` on the
forge), so an annotated tag is compared by its tag object, never by the commit
it peels to. They are never ordered by ancestry.

| Objects on the two sides | `last_synced` (`S`) | Settings and trigger | Result |
|---|---|---|---|
| a tree or a blob on either side (`git cat-file -t <sha>^{}` is not `commit`) | any | any | `Diverged`, reason `NotACommit`; nothing moves |
| local moved, remote `== S` | set | `move_tags`, tag not protected, trigger not `PreServe`, direction pushes | remote moved with `push --atomic --force-with-lease=<ref>:<S>`; recorded `InSync` at the new sha |
| remote moved, local `== S` | set | the same, direction pulls | local moved: pull gate (`InboundGate`), then the manifest CAS refusing unless it still holds `S` (`persist_pulled_refs`, with the other pulls of the run), then the bare repo; recorded `InSync` |
| one side moved | set | `move_tags` off, protected tag, `PreServe`, or a direction that can't write the side still at `S` | `Diverged`, reason `TagMoved`; nothing moves, no push is attempted |
| both moved (neither `== S`) | set | any | `Diverged`, reason `TagMoved`; the `tags` conflict level may settle it after the ref loop (§6.2) |
| both present, different | none | any | `Diverged`, reason `TagMoved`: nothing tells which side moved; the `tags` conflict level may settle it (§6.2) |

- A tag moved forward used to plan a plain `Push`, which git refuses for an
  existing tag without force ([git-push](https://git-scm.com/docs/git-push)),
  so it was an `Error` on every tick. It is now a move or a `TagMoved`.
- A commit tagged again with another tag object (lightweight to annotated, or
  a new message) is a move like any other: ancestry used to call it a
  fast-forward, so `PushOnly` never synced it and left no state, and a
  direction that pulls replaced the local tag object silently.
- A tag on a tree or a blob used to make `merge-base` fail on every tick.
- The lease is the sha the run planned against: a forge whose tag moved after
  `ls-remote` refuses the push, and a manifest that changed refuses the local
  move. Either is an `Error` for that ref this run; the next run sees both
  sides moved.
- Protected tags are `RepoConfig::protected_tags`, read once per run and only
  when a move could happen; a read that fails moves no tag.
- Annotated and signed tags are transferred as objects, so a sha-preserving
  copy keeps the signature. A signature is never verified by the mirror.

### 2.6 Object format (sha1 / sha256, #252) `[V]`

`check_object_formats` runs before any fetch or push. A repo in sha256 against
a sha1 remote (or the reverse) is refused with a message that names both sides;
`last_error` says what to fix. The remote's format is read off the ids it
advertises; a remote with no refs shows none and is taken as sha1, since no
provider in `ExternalMirrorProvider` creates sha256 repositories by default.

### 2.7 Track B: merge requests `[V]` (`mr_sync/mod.rs`)

Runs right after Track A for the same mirror in `sync_repo_mirrors` and in
`sync_one_mirror_now`, never in parallel with it, because MR discovery assumes
the head and base branches are already pulled. Per pass:

- Build the `ForgeApi` for the provider (`build_forge`); `Other` has none and
  fails loudly on every tick.
- List remote MRs updated since the cursor (`mr_discovery_cursor`, held at the
  oldest MR whose import failed so a retry still sees it). A remote MR whose
  head or base branch is not in the local manifest (an MR from a fork) is
  skipped and counted.
- Discover in both directions and link them (`ExternalPrLink`); then per linked
  MR sync title, description and open/closed state (last-write-wins against
  `remote_updated_cursor`), propagate a merge, and sync comments.
- Anti-loop: remote comments are deduplicated by `synced_remote_comment_ids`;
  local comments are exported only when `origin.is_none()` and not already in
  `synced_local_comment_keys`. A line comment goes out with `path:line`
  prepended, since the API has nowhere to put a diff position. Imported
  authors are stored as `host/login`, which a local username can never equal
  (usernames cannot contain `/`).
- A local MR the forge keeps rejecting stops being retried after
  `MAX_MR_EXPORT_ATTEMPTS` = 5.

`ForgeApi` (`forge-clients/src/lib.rs`) is deliberately small: list, get,
create, update and accept a merge request, list and add comments.

### 2.8 Provider clients `[V]` (`gitquarry-forge-clients`)

| Provider tag | Client | API base | Auth header |
|---|---|---|---|
| `GitHub` | `GitHubForge` | `https://api.github.com`; `<scheme>://<host>/api/v3` for any other host (GitHub Enterprise Server) | `Authorization: Bearer`, `X-GitHub-Api-Version: 2022-11-28`, `User-Agent: gitquarry` |
| `GitLab` | `GitLabForge` | `<scheme>://<host>/api/v4`, project path percent-encoded (subgroups) | `PRIVATE-TOKEN` |
| `Codeberg` | `CodebergForge` | `<scheme>://<host>/api/v1` built from the mirror URL, so it already serves any Gitea or Forgejo host | `Authorization: token` |
| `Other` | none | none | none |

Common to all: 15 s total timeout, `redirect::Policy::none()` (an allowed host
must not be able to pick another destination with a 302), owner and repo
validated as a path segment (`check_path_segment`: ASCII alphanumerics, `.`,
`_`, `-`, never `.` or `..`) before they are spliced into a URL, listings
paginated at 100 per page with a 20-page cap. No retries, no rate-limit
handling, no conditional requests: a 403 or 429 is an error repeated on the
next tick. The clients only do merge requests today.

### 2.9 Token handling and redaction (#250) `[V]`

- The token is stored in the mirror object as a plain string (the sync loop
  needs it back on every tick, so it cannot be a hash). `s3db` seals every
  object at rest, which is the only protection the field has beyond that.
- `validate_mirror_token`: non-empty after trimming, at most 512 bytes, no
  control characters, none of `@ : /`, so it stays a bare secret that needs no
  escaping anywhere it is used.
- It reaches `git` through the environment variable `GITQUARRY_MIRROR_TOKEN`
  and a credential helper that echoes it, never through argv (readable by every
  local account through `/proc/<pid>/cmdline`) or through the URL.
  `remote_url` never carries a token.
- Redaction: `redact_url` strips `user:pass@` from every URL-shaped substring of
  a git error (it can appear twice, argv echo and stderr); `redact_secrets`
  additionally replaces every literal occurrence of the token with
  `<redacted>`, which catches a `remote:` line or an API error body quoting the
  `Authorization` header. It runs before any length cap so a cut cannot leave
  half a secret. The sweep applies it to everything it logs or stores
  (`engine::redacted`).
- The web UI never renders the token back: the field is a password input with a
  placeholder; an edit with an empty field keeps the stored token.

### 2.10 Host-change rule (#289) `[V]`

An edit that moves the mirror to another scheme, host or port while keeping the
stored token is refused (`domain::refuse_stored_token_on_new_host`, typed error
`HostChangedTokenRequired`, checked in `domain::update` against the stored
record, not trusted from the caller). The comparison is by value, so retyping
the same token is refused too; the user must give a new one. Path, query,
fragment and userinfo do not count; an absent port is read as the scheme's
default; anything unparseable counts as changed (`validate::credential_target_changed`).
Purpose: a credential issued for one forge never reaches another.

## 3. What is missing

| Object | Today | Gap |
|---|---|---|
| Tags | own planning (§2.5, #257): patterns, moves with a lease, re-tags, tree/blob tags; deletions as for branches (§7.2); conflict levels (§6.2, #298) | none |
| Deletions | refs: propagated in both directions under `Confirm`/`Auto`, recorded, kept by `repack` and restorable by command (§7.2, §8.1, #258, #286); releases under `Auto`, or once approved under `Confirm`, local ones to the trash (§9.5, #523) | settings UI, preview and a restore button in the tab (#261) |
| Divergence | the difference view (#295), a forced sync of one ref from the tab, recorded and restorable (§8.3, #296), and automatic conflict levels for branches and tags through the same path (§6.2, #298) | CLI (#297); release conflict levels (`releases`) done in M6b; the `assets` level is stored with no effect |
| Releases | local only (`ReleaseMeta`, assets, `releases/<tag>/`) | no remote counterpart, no link, no API client |
| Rate limits | none | a throttled forge fails every tick |
| Audit | `mirror.add/edit/delete` from the settings UI (`delete` with the number of records purged, §8.1); `mirror.deletion.*` for ref deletions (§7.2); `mirror.ref.force` and `mirror.ref.force.restored` (§8.3) | tag moves leave no trace (#260) |
| Orphan releases | deleting a tag leaves `releases/<tag>/` | the release stays listed without a tag; a new tag with that name inherits it (#275) |

## 4. Accepted design: data model (planned: task #256)

New fields on `ExternalMirror`, all `#[serde(default)]` and all off by default,
so an unchanged mirror behaves exactly as before. The exception, by the owner's
choice, is `release_trash_retention_days`, which purges unless set to 0.

| Field | Type | Default | Meaning |
|---|---|---|---|
| `tag_patterns` | set of globs | empty = every tag | same syntax as `branch_patterns` |
| `deletions` | enum `Off` / `Confirm` / `Auto` | `Off` | whether and how deletions are propagated (§7) |
| `move_tags` | bool | false | allow moving an existing, unprotected tag with a lease (§6) |
| `max_deletions_per_run` | number | 5 | per-run cap (§7); the effective cap is the smaller of this and 10 % of `last_synced` |
| `applied_retention_days` | number, 1-365 | 30 | days the record of an applied deletion is kept, restorable, with its objects kept by `repack` (§8.1, #286) `[V]` |
| `release_trash_retention_days` | number, 0-365 | 30 | days what this mirror deleted stays in the release trash before its bytes are purged; 0 = never (§8.2) `[V]` |
| `sync_releases` | bool | false | enables the release phase (§9; planned: task #266) |
| conflict policy per class | `ConflictPolicy` for branches, tags, releases, assets | `Manual` | level of automatic resolution (§6.2; model in #256, behaviour for branches and tags built in #298, releases in #520, assets stored with no effect) |
| `sync_priority` | number | 0 | orders mirrors of one repo and breaks ties (§6.2) |

`ConflictPolicy` levels: `Manual` (default), `LocalWins`, `RemoteWins`,
`NewestWins`.

**States use a reason map, not new enum variants** (owner's answer 4, #278).
`RefSyncStatus` and `ExternalMirrorProvider` gain no variants. Extra detail
(why a ref is `Diverged`: deleted on one side and modified on the other,
protected, over the cap, awaiting confirmation) goes in a separate
reason map next to `ref_status` (the name `ref_reason` is a placeholder;
#256 picks it). The reason is that an old binary reading a stored mirror with an unknown variant fails to deserialize it, loudly; with
fields it ignores them and keeps reading the mirror.

**Compatibility with older binaries.** An old binary ignores the unknown
fields and then drops them the next time it rewrites the mirror (it does so on
every tick: `update_mirror`). After rolling back, every new setting reads as
off: the safe direction, but silent. `remote_generation` is lost with them, so a
mirror whose URL had changed reads the links of its first remote again: before
rolling back, turn its merge request and release sync off, or delete it and add
it anew. The CHANGELOG records it. The change is an
additive `feat`, so it needs no breaking-version bump.

New entities, outside `ExternalMirror` (which already grows by per-ref maps):

- `repos/<uid>/mirrors/<id>/release-links` (`ExternalReleaseLink`, §9.1;
  planned: task #265), below `remotes/<generation>/` once the URL has changed.
- `repos/<uid>/mirrors/<id>/pending-deletions` (§7.3; planned: task #259).
- A trash for releases and assets (§8.2; planned: task #286) and
  `repos/<uid>/mirrors/<id>/forced-overwrites`, the log of forced overwrites
  (§8.3, built in #296).

All fall under `mirrors/` and so are classed as Entities by the backup
inventory (`backup/inventory.rs`); the test
`every_declared_storage_prefix_is_classified` must stay green and explicit cases
are added (planned: task #276). They use `Collection::new_owned(prefix)`, the
same way `mr_links_collection` does, because a per-repo collection cannot use
the literal that `#[entity(collection = "...")]` needs.

## 5. Accepted design: the three-way algorithm with tombstones (built: tasks #257, #258)

`last_synced` already is a tombstone: a ref with an entry that is missing on one
side was deleted there (§2.3). The change is to read it instead of only
refusing to act on it, and to give tags their own planning. Cases, with
`L`, `R` the current local and remote shas and `S` the `last_synced` sha:

| Situation | Result |
|---|---|
| `L` = `R` | record |
| only one side moved (`L != S`, `R == S` or the reverse) and it is a fast-forward | copy it over, as today |
| only one side moved and it is a branch rewrite | `Diverged`, as today (ancestry decides) |
| tag, only one side moved | built (§2.5): with `move_tags` and the tag unprotected: move the other side with `--force-with-lease=<ref>:<S>` remote, or by CAS of the manifest local; otherwise `Diverged` with a reason |
| tag, both moved, or the surviving side differs from `S` | built for "both moved" (§2.5): `Diverged` with a reason; never forced by the sweep |
| deleted on one side, surviving side `== S` | built (§7.2): deletion, if the mode allows and the direction allows that side |
| deleted on one side, surviving side `!= S` | built (§7.2): conflict (deleted versus modified), reason `DeleteConflict`; nothing is deleted |
| tag pointing at a non-commit | built (§2.5): compare by object id only, no `merge-base` |
| never in `last_synced` | new: create on the other side |

The lease is what makes a deletion or move safe under a race: the remote
refuses it if somebody moved the ref between `ls-remote` and the push
([git-push: --force-with-lease](https://git-scm.com/docs/git-push#Documentation/git-push.txt---force-with-leaseltrefnamegtltexpectgt)).
The helper `push_atomic_with_leases` already exists. Locally the equivalent is a
CAS of the manifest (the shape of `persist_pulled_refs`) that removes or
moves the ref only if it is still at `S`. Never `git push --mirror`.

Deletions and moves run only in the periodic sweep and in "sync now", never in
the 5-second pre-serve path. Tags are filtered by `tag_patterns` where
`ref_names` is built (built, #257).

After a propagation `RefChanges::forget` drops the entry. If the ref later reappears it
is "never synced" and is created again.

## 6. Accepted design: conflicts and their resolution

### 6.1 Rules (planned: tasks #257, #258)

A conflict is any case the table in §5 marks `Diverged` with a reason. It is
never resolved by the sweep unless the mirror's `ConflictPolicy` for that class
says so (§6.2). Branch protection is unconditional: a protected branch or tag
(`RepoConfig::protected_branches`/`protected_tags`), the branch `HEAD` points
at, and any ref outside `branch_patterns`/`tag_patterns` are never deleted,
moved or overwritten by a mirror. The pull direction already goes through the
repo's push policy (`InboundGate`), which refuses protected tags.

### 6.2 Resolution by priority level (#298) `[V]` (`conflict.rs`, `engine::sync_mirror_once`)

Levels per class (`ExternalMirror::on_diverge`, `access::OnDiverge`):
`Manual` (default), `LocalWins`, `RemoteWins`, `NewestWins`. Validation
(`validate_external_mirror`) refuses a level the direction can't write:
`LocalWins` needs push, `RemoteWins` pull, `NewestWins` bidirectional.

**`Manual`** changes nothing: no extra read, the ref is `Diverged` with the
reason the planner gave it (none for a branch, `TagMoved` for a tag), exactly
as before #298.

**Which refs a level settles.** Only under `SyncTrigger::Sweep` and
`SyncTrigger::Manual` ("sync now"), never `PreServe`: its 5 s bound could cut
a force half way, and a clone would be served while history is rewritten.
Of the refs the ref loop found diverged:

- a branch whose two tips are both present and neither is an ancestor of
  the other;
- a tag whose two sides are different objects that both peel to a commit,
  where neither side still holds `last_synced` (both moved, or no
  `last_synced`). A tag that moved on one side only is `move_tags`'s (§2.5)
  and stays `TagMoved`; a tag on a tree or a blob stays `NotACommit`.

`conflict::candidate` decides, while the ref loop still holds the repo's
lock and has both sides' objects (the loop's own prefetch). The winner:

- `LocalWins`: this repo's sha; `RemoteWins`: the forge's.
- `NewestWins` (`conflict::winner`, `git_remote::object_date`): the committer
  date of a commit, the tagger date of an annotated tag (the outermost tag
  object; a lightweight tag is its commit), read from the object header
  (`cat-file -p`, `committer`/`tagger` line, seconds). Equal seconds, a
  missing date (a tag object without a `tagger` line) or a date more than
  `conflict::MAX_FUTURE_SKEW` (10 min) ahead of the server's clock leave the
  ref `Diverged` as under `Manual`. The future bound is because both dates
  are the author's own clock: without it a commit dated next year wins every
  conflict until then.

**How it is applied.** After the ref loop, with the repo's lock released
(the force opens a `divergence::Workspace`, which takes it shared) and the
sweep lock still held by the caller, `conflict::resolve` reads once the
repo's protected refs, the manifest's `HEAD` and the mirror's
forced-overwrite records, then calls `force::apply_policy` per candidate in
ref order. That is `apply_force`'s body (§8.3) with:

- pins = the two shas the loop saw, so a side that moved since makes the
  workspace or the lease refuse, and the ref waits for the next run;
- actor `mirror:<id>`; `ForcedOverwrite::policy` = the level; audit
  `mirror.ref.force`, detail `<mirror id>: <side> <ref> <old> -> <new>
  (automatic: on divergence <level>)`;
- no `HEAD` confirmation, so the branch `HEAD` points at is refused.

The record, the pack of the remote's overwritten history (`LocalWins`), the
lease, the retention, `gitquarry repack` keeping the objects and the
restore button are those of §8.3. After a force the ref is `InSync` at the
winner's sha and listed in `SyncReport::resolved`.

**Never:**

- a protected branch or tag, or the branch `HEAD` points at: `Diverged`,
  reason `Protected`, checked before any fetch and again by the force;
- a divergence a user undid: a candidate whose loser and winner shas are
  exactly a `Restored` record's `overwritten_sha` and `written_sha` (same
  ref and side) is left `Diverged`, so the next run does not redo what the
  restore put back. This holds while the record is kept (the mirror's
  `applied_retention`);
- more than `force::MAX_FORCES_PER_WINDOW` (10) forces of the mirror in
  `FORCE_CAP_WINDOW` (24 h), user and automatic forces counted together.
  Once reached, the rest stay `Diverged` with their planner reason (no new
  `RefStatusReason`) and are listed in `SyncReport::resolutions_capped`;
  `failure_summary`, and so `last_error`, says the resolution was held back
  and names them.

A force that fails otherwise (the forge refuses the push, the repo's policy
refuses the sha here) is a per-ref `Error`. A failure to read the guards
resolves nothing that run.

**Releases** (#520, `releases/resolve.rs`). A release the release pass
plans `Conflict` (changed on both sides since its link, or on both sides
with no link and different) is settled by `on_diverge.releases`, in the same
pass, only from a fresh listing (`Remote::Listed`; after a 304 nothing
differs from the link, so nothing conflicts):

- `LocalWins` writes the forge, `RemoteWins` this repo; each only when the
  direction writes that side.
- `NewestWins` compares edit times when both sides have one:
  `ReleaseMeta::updated_at` (unix seconds, set by `ReleaseMeta::mark_edited`
  on create, on an edit that changes a field, and on a mirror's pull) against
  `RemoteRelease::updated_at`, which only the GitHub client fills (its
  release object's nullable `updated_at`; Gitea and GitLab releases have no
  such field). Otherwise it compares `ReleaseMeta::created_at` here against
  the forge's `published_at` (`created_at` for a draft), and then nothing is
  decided when either side is a copy a mirror made: a local release whose
  `created_by` is `mirror:<id>`, or a forge release this mirror pushed
  (`ExternalReleaseLink::remote_is_copy`, set by the create and cleared when
  the forge id changes). A copy's date is when it was copied, so it would
  otherwise always win; without edit times it decides only for releases
  created separately on each side. Either pair is parsed by
  `forge_clients::stamp::to_unix` where it is a string, and nothing is
  decided when the two are `RELEASE_DATE_TOLERANCE` (10 min) or less apart
  (two clocks), or when either is unreadable or more than
  `conflict::MAX_FUTURE_SKEW` ahead of this server's clock. `updated_at` is
  not in `ReleaseFields::digest`, so links recorded before it existed stay
  in sync.
- The forge side is read again by id (`ReleaseApi::get_release`) right
  before the `PATCH`, which takes no precondition on GitHub; a digest other
  than the listed one fails the tag for this pass ("edited on the forge
  during the sync") and nothing is written. Every edit of a forge release
  does this, not only a resolution. This repo's side is written with the
  etag it was read at.
- Before the overwrite, the losing version (title, notes, draft,
  prerelease, forge id for the forge's, time, level) is appended to
  `ExternalReleaseLink::overwritten`, at most `MAX_OVERWRITTEN` (3), oldest
  dropped, no duplicate of the newest entry. Putting it back is a one-sided
  edit by hand, which the next pass copies over as an ordinary update.
- Audited as `mirror.release.force`, actor `mirror:<id>`, detail `<mirror
  id>: release <tag> on <side> overwritten with the <winner> version
  (automatic: on divergence <level>)`. Listed in `ReleaseReport::resolved`;
  the release is `InSync` afterwards.

Unlike refs, a release overwrite has no `ForcedOverwrite` record, no
restore button and no share of `MAX_FORCES_PER_WINDOW`: its loss is
metadata, kept in the link.

**Assets.** Their level is stored and validated but has no effect until
assets sync (#271). The settings form says so next to its select.

**`sync_priority`** (0 to 100, default 50) orders the mirrors of one repo in
`sync_repo_mirrors`: highest first, equal priorities by id
(`engine::sort_by_sync_priority`). Each mirror sees what the ones before it
pulled, so when two mirrors disagree about a ref the higher one's view lands
here first and the lower one is compared against the result. It never
overwrites anything by itself.

**Visible state.** The mirror tab's list of forced overwrites shows each
automatic one with `mirror:<id>` and its level; the audit log has the entry
above.

## 7. Accepted design: deletion safety (built: tasks #258, #259; audit of moves: #260)

Deletion mode per mirror (`deletions`): `Off` (default, today's behaviour),
`Confirm`, `Auto`. Nothing is deleted unless the owner turned it on.

1. **Opt-in.** `Off` by default; the UI marks `Auto` with a clear warning.
2. **Direction.** A deletion on the remote needs `allows_push`; on our side
   needs `allows_pull`.
3. **`Confirm`.** The computed deletions are stored (`pending-deletions`, §4)
   with ref, side, expected sha and date; a repo Owner approves or discards them
   from the mirror tab (POST with CSRF); the next run applies each with a lease
   against the stored sha. An entry whose sha changed is dropped as stale.
4. **`Auto`.** Applies the deletion in the same run. Per the owner's answer 2
   (#278) it may delete our local tags and releases when the remote deleted
   them, **provided every such deletion is recoverable** (§8). The rule in
   `CLAUDE.md` that nothing real is deleted without asking is satisfied by the
   owner's explicit choice of `Auto` plus that recoverability, not by a prompt
   per deletion.
5. **Preview.** A public function returns what would be deleted without writing
   anything; the UI uses it.
6. **Per-run cap.** At most `max_deletions_per_run` (default 5) or 10 % of the
   entries in `last_synced`, the smaller. If more are due, none is applied and
   the mirror goes to an error state listing them.
7. **Circuit breaker.** A remote that advertises zero refs while `last_synced`
   is not empty (wrong URL, a just-created empty repo, a token that sees
   nothing) deletes nothing that run.
8. **Never**: protected refs, `HEAD`, refs outside the patterns, anything
   when the surviving side changed since `last_synced` (conflict).
9. **Audit.** Every deletion or move, in either direction, and every approval
   of the queue, calls `storage::audit::record` with actor `mirror:<id>` (or
   the approving user), actions `mirror.ref.delete`, `mirror.ref.move`,
   `mirror.release.delete`, target the repo, detail `ref, side, old sha to new
   sha`. The detail never carries the token or a credentialed URL.
10. **Release rule: the orphan rule (#275).** A tag cannot be deleted while its
    release exists; the release has to be deleted first. Applies to the web UI
    (`domain::repo::delete_tag`), the git push hook (`mirror/hook.rs`, which
    does not touch `releases/` today) and the mirror path alike. A remote tag
    deletion that would orphan a release is therefore a conflict, not a delete.

### 7.1 The library (#259) `[V]` (`deletion/`)

Points 3 (the queue), 5, 6, 7 and 8 as a library, which the sync calls since
#258 (§7.2).

- `deletion::plan_deletions` is pure: from the mirror, each side's refs,
  `RepoConfig` protection and the manifest's `HEAD` it returns the candidates
  (ref, side, sha in `last_synced`, class) and a decision: `Nothing`, `Queue`
  (`Confirm`), `Apply` (`Auto`) or `Blocked` (`RemoteEmpty` when the remote
  lists no branch or tag; `Capped` when the candidates exceed
  `ExternalMirror::deletion_cap`). The breakers come before the mode and apply
  to `Confirm` too. Refs that are not candidates carry a `RefStatusReason`
  (`Protected`, `DeleteConflict`, `DeletedOneSide`); refs outside the patterns
  are ignored.
- `deletion::record_pending` keeps `repos/<uid>/mirrors/<id>/pending-deletions`
  equal to the plan's candidates: one entry per side and ref (key `<side>-<hex
  of the ref>`), kept with its status while the sha is unchanged, re-queued as
  pending when it changes, removed when it is no longer a candidate; a
  blocked plan changes nothing.
- `deletion::approve` / `cancel` name the sha the user saw and refuse a
  re-planned entry; they audit `mirror.deletion.approved` /
  `mirror.deletion.cancelled` with the user as actor. `mirror.deletion.pending`
  is defined for the run that queues (#258, #260).
- `deletion::preview_deletions` reads the manifest, one `ls-remote` and the
  queue, and writes nothing. For a mirror that syncs releases it also lists the
  forge's (`releases::ReleaseDeletionPreview`): the releases and assets the run
  would delete or queue, judged by the pass's own code as a sweep would, and
  whether the first run, a mass vanish or the cap would hold them back.

### 7.2 Propagation in the sync (#258) `[V]` (`deletion/apply.rs`, `engine::sync_mirror_once`)

`deletion::run_deletions` runs once per run, before the ref loop, and only
when the trigger may delete (`SyncTrigger::Sweep` and `Manual`; never
`PreServe`) and `deletions` is not `Off`. With `Off` the phase doesn't run:
no extra read, no reason, the behaviour from before. Manual and Sweep do the
same.

0. A mirror's first such run deletes and queues nothing
   (`ExternalMirror::deletions_ready` is `false` on a record written before the
   field existed; `domain::create` sets it). A ref missing here may have been
   deleted or pulled by an earlier version and never stored, and nothing tells
   which, so the run drops every `last_synced` entry of a ref missing here
   (`engine::forget_refs_missing_here`): a mirror that pulls brings the ref back,
   a push-only one leaves it on the forge. A ref missing on the forge keeps its
   entry, and its deletion here is planned by the next run. Release deletions
   are held back too. The field is set after the run if its ref sync got to the
   end.
1. Read the repo config (protected refs) and the manifest (`HEAD`), and plan
   with the refs the run already listed (`plan_deletions`).
2. `Blocked(RemoteEmpty | Capped)`: nothing is applied or queued. The run's
   `SyncReport::deletions_blocked` names the breaker, what to do and every
   candidate (`<side> <ref>`); `failure_summary` returns it after any per-ref
   error, so it becomes `last_error`. One audit entry
   `mirror.deletion.blocked` per such run, actor `mirror:<id>`.
3. Otherwise `record_pending` reconciles the queue; each newly queued entry is
   audited `mirror.deletion.pending`, actor `mirror:<id>`.
4. Which candidates are applied:
   - a candidate whose queue entry a user cancelled: none, in any mode
     (reason `DeletedOneSide`) until it is planned at another sha;
   - `Auto` (`Apply`): every other candidate, decided by `mirror:<id>`;
   - `Confirm` (`Queue`): only those whose entry is `Approved` at the same
     side, ref and sha, decided by the approving user; the rest stay pending
     (reason `DeletionPending`, `SyncReport::deletions_pending`). An approval
     for another sha never applies: `record_pending` re-queues that entry as
     pending first.
5. Each, in ref order, one at a time:
   1. Write the applied record (§8.1). If that fails, the ref is not deleted.
   2. Remote side (needs `allows_push`): `git push --atomic
      --force-with-lease=<ref>:<last_synced> <url> :<ref>`
      ([git-push](https://git-scm.com/docs/git-push#Documentation/git-push.txt---force-with-leaseltrefnamegtltexpectgt)).
      Local side (needs `allows_pull`): `InboundGate::check_delete` (repo
      deleted or archived, protected branch or tag, `HEAD`), a tag with a
      release is refused (decision #278, #275), then the manifest CAS removes
      the ref only while it is still at `last_synced` and is not `HEAD` (8
      retries), then `update-ref -d` in the bare repo (best effort: the next
      `open_mirror` drops any ref the manifest lacks).
   3. Landed: `RefChanges::forget`, the queue entry is removed, and an audit entry
      `mirror.deletion.applied` with actor `mirror:<id>` (`Auto`) or the
      approving user (`Confirm`), target the repo's `full_name`, detail
      `<mirror id>: <side> <ref> at <sha>`.
   4. A push that failed may have landed with only its answer lost, so the
      forge's refs are listed again: without the ref there, it landed (3). If
      they can't be listed, or the push got no per-ref answer and the ref is at
      another sha, nobody can tell: the applied record stays, the ref is an
      `Error` and no later remote deletion of the run is tried.
   5. Not landed: the applied record is taken back. A lost lease (git's
      `stale info`, or the forge's ref transaction failing because the ref
      moved during the push) or a manifest no longer at the sha leaves the ref
      `Diverged` with reason `DeleteConflict`; the next run sees the conflict.
      A refusal or other failure is a per-ref `Error`; the other deletions go
      on. A failure with no per-ref answer from git (the forge unreachable)
      also stops every later remote deletion of the run.
6. The ref loop skips the refs the phase deleted or failed, and writes the
   phase's reason for every other ref deleted on one side. A pre-serve run
   keeps the reason the last planning run stored.

At most `deletion_cap()` deletions per run: the planner blocks above it, in
both modes. A ref deleted on both sides is forgotten, so a second run does
nothing. Every run that may delete also purges the applied and restored
records older than the mirror's retention (`purge_expired_applied`), whatever
the mode.

## 8. Accepted design: recoverability (refs built: tasks #286, #296; planned: #268)

Owner's answer 2: every deletion or overwrite made by a mirror can be undone.

### 8.1 Refs (record built in #258; repack, restore and retention in #286) `[V]`

Restoring a deleted tag or branch is recreating the ref at the sha it had when
it was deleted, on the side it was deleted from.

**The record.** Before any deletion the sync writes a `PendingDeletion` with
status `Applied` in the mirror's `pending-deletions` collection, under its
own name `applied-<side>-<hex of the ref>-<unix secs>` (so a ref deleted twice
keeps both records and the queue's one entry per side and ref is never
overwritten): `ref_name`, `side`, `class`, `expected_sha` (the `last_synced`
sha the ref still had), `created_at` (when it was applied), `decided_by`
(`mirror:<id>` for `Auto`, the approving user for `Confirm`) and
`decided_at`. `record_pending` never touches an applied or restored record.
A record of commits pulled and never stored (§2.4) has the same shape, with
`decided_by` = `mirror:<id>`. Its objects aren't in the bucket yet when it is
written, so `decided_at` stays empty, and the record not restorable, until
`force::keep_objects` has uploaded them; the next run completes one cut short.

**Retention.** `ExternalMirror::applied_retention_days` (1 to 365,
`#[serde(default)]`, `None` = `DEFAULT_APPLIED_RETENTION_DAYS` = 30, checked
by `validate_external_mirror`), read through
`ExternalMirror::applied_retention`. Every run that may delete purges the
`Applied` and `Restored` records whose `created_at` is older
(`purge_expired_applied`); a record without a readable date is kept. A record
is restorable (`deletion::restorable`) while it is `Applied`, within that
retention and not on a former remote (§1.1). An older binary ignores the field and drops it on its next rewrite
of the mirror, falling back to 30 days. The mirrors tab sets it, in each
mirror's sync settings; an empty field stores `None`.

**What holds the objects.** The repo's packs in the bucket
(`repos/<uid>/objects/pack/`). The sync never deletes or rewrites one, so a
deleted ref's commit stays readable there whether or not another ref still
reaches it. The bare repo under `mirrors_root` is a cache and holds nothing:
`mirror::sync_bare_repo_from_s3` deletes every local ref the manifest lacks,
including any hidden one, on the first `open_mirror` after the manifest
changes, and `mirror::gc` evicts the whole directory. A keep-ref in the bare
repo would therefore protect nothing, and one in the manifest would be served
to clients. For a deletion on the forge the objects are in this repo's packs
too, since the ref existed here at that sha.

**`gitquarry repack` keeps them.** `repack --apply` rebuilds a throwaway
mirror from the manifest's refs, runs `git repack -a -d`, which leaves out
every unreachable object ([git-repack](https://git-scm.com/docs/git-repack):
`-a` with `-d` drops what `git prune` would), and deletes the old packs. It
now takes a callback for the objects it must keep (`repack::KeptObject`); the
server wires it to `kept_objects`, which reads `deletion::restore_points`:
every `Applied` record within its mirror's retention, of every mirror of the repo. Read after the throwaway
mirror holds the manifest's refs: a deletion is recorded before the ref leaves
the manifest, so a ref deleted in between is in one of the two reads. Each
kept sha gets a ref `refs/gitquarry-keep/<n>` in the throwaway mirror only,
before `git repack`. Not `--keep-unreachable`: that keeps every unreachable
object of the repo (force-pushed-away history included) and packs it into the
new pack for good, so repacking would stop shrinking anything; a ref keeps
exactly the history a restore needs, for as long as its record. A record
whose sha or history is already missing (`git::objects_complete`) is logged
and skipped, never fatal; a record that can't be read fails the repack before
anything is deleted. A backup's retention reads the same records through
`kept_objects` before it deletes a pack this bucket no longer has
(`backup::still_needed`); one that can't be read keeps the repo's packs there.
Once the record expires (or is restored) the next repack
drops what only it reached.

Other paths that delete pack objects, checked for #286: `fsck --apply`
deletes only zero-byte folder placeholders; `publish-gc` deletes packs of a
publish mirror's own rewritten repo under `repos/<uid>/publish/`, never the
repo's; `mirror::gc` evicts the local cache only; `domain::repo::purge`
(`Remote::delete_all`) removes the whole repo, records included, after its
soft-delete grace; a repo copy strips `mirrors/` from the copy only
(`strip_uninheritable`); backup pruning deletes in the backup destination,
never in the live bucket. None drops a restorable ref's objects.

**Deleting a mirror** (#333, `domain::delete`). A mirror's records live
under its own prefix, `repos/<uid>/mirrors/<id>/` (`pending-deletions`,
`forced-overwrites`, `mr-links`, `release-links`, `remotes/`), apart from the mirror object
`repos/<uid>/mirrors/<id>.json`, so removing only the object used to leave
them in the bucket with nothing listing, purging or restoring them. Now the
deletion purges every object under that prefix (`s3db::payload::delete_prefix`,
s3db's archived copies and tombstones included), whatever collection it
belongs to, so a collection added there later goes too
(`tests/records/mirror_delete.rs`). The records go first and the mirror object after,
then the prefix is purged once more for a record a sync running meanwhile
wrote; a purge the bucket doesn't finish fails the deletion with the mirror
still listed, so it can be retried. While an `Applied` deletion record or an
`Applied` forced overwrite is within the retention (`deletion::restorable`,
`force::restorable`) the deletion needs `DeleteConfirmation::PurgeRestorable`;
without it, it fails with `RestorableRecords` carrying the counts
(`MirrorRecords`: `pending` queue entries, `restorable_deletions`,
`restorable_forces`, `total` entries) and deletes nothing. Queue entries,
restored or expired records and MR links restore nothing and are purged
without asking. The mirrors tab shows that refusal as a warning with the
counts and a confirmation button (`confirm_purge`), Owner tier and CSRF like
every action there, and audits `mirror.delete` with detail `<mirror id>:
purged N record(s) (D restorable deletion(s), F restorable forced
overwrite(s), P pending deletion(s))`. `gitquarry repack` reads restore
points only from the records of existing mirrors, so after the deletion it no
longer keeps their objects (`gitquarry-server/tests/mirror/mirror_force_repack.rs`).
A repo's soft deletion leaves its mirrors and records untouched, since
restoring the repo undoes it; its purge (`domain::repo::purge`, after the
grace or by an admin, both confirmed by typing the repo's name) removes the
whole `repos/<uid>/` prefix, records included, so it needs no confirmation of
its own per mirror.

**The token's archived copies** (#336). `Collection::delete` archives the
removed mirror object, forge token included, under
`repos/<uid>/mirrors/.history/<id>/`, outside the prefix above. Last in
`domain::delete`, `gitquarry_core::storage::history::forget_deleted_history`
(shared with user deletion and token revocation, #338) forgets the history of
every name there that is no longer a live mirror
(`Collection::forget_deleted_history`), so a copy an earlier deletion left,
before #336 or by a purge that failed, goes with the next deletion in the
repo. `publish::delete` does the same under `repos/<uid>/publish-mirrors/`
for both of a publish mirror's tokens. The history is listed again
afterwards, since a concurrent deletion may have archived another, and a copy
still there fails the deletion with the mirror already gone. The tombstone
under `.deleted/` keeps only dates and an etag, no token. Editing a mirror,
its token included, writes with plain `put`, which archives nothing, so a
replaced token leaves no copy (`tests/records/mirror_token_history.rs`).

**Restore** (`deletion::restore_deleted_ref`, `preview_restore`; module
`deletion/restore.rs`). The request names side and exact ref, and optionally
the sha; without it the newest restorable record of that side and ref is
used. `new_name` restores it under another name (`--as REF` in the CLI, a field
next to the button in the tab), for a record whose own name is taken again:
every check and write below is then made for that name, and the ref that has the
record's own, with what `last_synced` says of it, isn't touched. It is checked
by `validate_mirror_ref_name`, and a branch only comes back as a branch and a
tag as a tag, else `OtherKind`. Checks, all before writing, the same in the preview:

1. A restorable record exists, else `RestoreRefused::NoRecord`; and the repo
   is not archived, else `Archived`, for a deletion on either side.
2. The side's current ref: the manifest here, one `ls-remote` on the forge
   (under the instance's host allowlist). At the record's sha already: only
   the record is marked. At another sha: `RefExists`, nothing overwritten.
3. The sha and all it reaches are in the repo's packs (read through
   `open_mirror`, whose lock is held until the restore is written), else
   `ObjectsMissing`.
4. Here only: the repo's push policy as for a creation
   (`InboundGate::check` with no old sha: repo deleted or archived, owner
   over quota, required signatures, blob ceiling; protection allows a
   creation), else `Policy`.

Then here: the manifest CAS adds the ref only while the name is still free
(if `HEAD` is unset it points it at the ref, as a pull does), then
`update-ref` in the bare repo, best effort. On the forge: `git push --atomic
--force-with-lease=<ref>: <url> <sha>:<ref>`, whose empty lease means the
forge must have no such ref
([git-push](https://git-scm.com/docs/git-push#Documentation/git-push.txt---force-with-leaseltrefnamegtltexpectgt)),
with the token through the environment as for every push and every error
redacted; a ref created meanwhile makes the push fail and nothing is
overwritten. Afterwards the record becomes `Restored` (CAS, with
`restored_by`, `restored_at`), stays as history until its retention ends and
no longer keeps objects in `repack`; an audit entry
`mirror.deletion.restored` names the acting user, target the repo, detail
`<mirror id>: <side> <ref> at <sha>`, followed by ` as <new name>` if it was
restored under another.

**The tombstone after a restore.** The deletion already dropped the ref from
`last_synced`. The restore records the restored sha there only when both
sides then agree (checked for a remote-side restore against the manifest);
otherwise it forgets the ref (`RefChanges::forget`). Writing the sha with the other
side still lacking the ref would make the next run plan the very deletion
again. Forgotten, the next run sees a ref on one side with no `last_synced`
entry: not a deletion but a ref new to the other side, which goes the way
the direction allows. A tag deleted here because the forge deleted it and
then restored here is pushed back to the forge by a bidirectional mirror and
stays here only with a pull-only one; a branch restored on the forge is
pulled back here by a bidirectional mirror and stays on the forge only with a
push-only one. Either way no later run deletes it again
(`tests/engine/deletion_restore.rs`).

**Commands.** `gitquarry mirror deletions --repo OWNER/NAME [--mirror ID]`
lists each mirror's queue and records with their state (`pending`,
`approved`, `cancelled`, `restorable`, `restored`, `expired`).
`gitquarry mirror restore --repo OWNER/NAME --mirror ID --ref REF --side
local|remote [--expect SHA] [--as REF] [--apply]` restores (`--expect` names the record by its sha); without `--apply` it runs the preview. Both
open a throwaway local mirror, never the server's cache directory, refuse a
bucket above their reader floor (`migrations::ensure_readable`) and audit as
`operator`. The button in the mirrors tab is #261's.

The record of who and why is the applied record plus the audit entries
(§7.2).

### 8.2 Releases and assets (#510, plan M8)

A deletion by a mirror does not delete `releases/<tag>/`. As written this
was impossible: the assets are sealed with the S3 key as AAD, so moving one
would mean decrypting and re-sealing, and leaving it in place makes
`Remote::delete_release` (storage/remote.rs) erase it when another release
with the same tag is deleted. So: a `release-trash/` record in core holds the
metadata (`deleted_at`, `deleted_by = mirror:<id>`, reason) while the assets
stay sealed where they are, and `delete_release` respects a trashed tag
instead of sweeping it with the next deletion of the same tag. The web purge
button and `gitquarry mirror releases-trash purge` call `purge_trashed`. A
button and a command restore it (M10). The trash enters the backup inventory (M13); the sealed bytes count
against the owner's quota during retention — decision D1 of #510. A manual
delete by a user stays as today, with confirmation.

**Retention.** `ExternalMirror::release_trash_retention_days` (0 to 365,
`None` = `DEFAULT_RELEASE_TRASH_RETENTION_DAYS` = 30, 0 = never), read through
`ExternalMirror::release_trash_retention`. The runs that purge expired deletion
records (§8.1) also purge what the same mirror (`origin`) moved to the trash
longer ago (`deletion::release_trash_retention`), 50 records at most, audited
as `release.trash.purge` by `mirror:<id>`. Unlike §8.1's records these take the
bytes with them, so `Remote::purge_expired_trash` keeps every record in doubt:
status, origin and age are judged on the record that the claim's CAS replaces,
so a restore that lands first wins; a `Restored` or `Restoring` record is never
touched; and `deleted_at` must exist, agree with the second in the record's id
and not precede the release's or its assets' own dates, which is what a clock
that ran behind leaves. A clock that runs ahead can't be told apart and purges
early. An older binary drops the field on its next rewrite of the mirror, and
0 with it. The records of a removed mirror have no retention and stay.

### 8.3 Forced sync and overwrite record (#296) `[V]` (`force/`)

A user overwrites one side of a diverged ref from the mirrors tab (§10); the
module is `gitquarry_mirror_external::force`. A sync calls it only for a
conflict level other than `Manual` (§6.2, `force::apply_policy`), never under
the pre-serve trigger and never on the branch `HEAD` points at
(`tests/engine/force.rs`, `no_sync_trigger_forces_the_head_branch`;
`tests/engine/conflict_policy.rs`).

**Public API** (for the web, the CLI #297 and the conflict levels #298):
`preview_force(ctx, repo, mirror, &ForceRequest)` returns a `ForcePreview`
(the direction, the `divergence::Divergence` of both sides with each side's
first page of own commits, `is_head`; `overwritten_sha`, `written_sha`,
`lost_commits`); `apply_force(…, &ForceRequest, ForceConfirmation, actor)`
returns the `ForcedOverwrite` it recorded; `restore_overwritten(…,
ForceRestoreRequest, actor)` returns a `ForceRestorePlan`; `list_forced`,
`restorable`, `restore_points` and `remote_recovery_command` read the log.
`ForceRequest` is the ref (`divergence::MirrorRefName`), a `ForceDirection`
(`LocalWins` overwrites the remote, `RemoteWins` this repo), the `Pins` a
preview showed and the `DiffLimits`. Refusals are typed: `ForceRefused`
(`NotPreviewed`, `InSync`, `DirectionForbids`, `Protected`,
`HeadNeedsConfirmation`, `ConfirmationMismatch`, `Capped`, `Policy`,
`Archived`, `Deleted`, `MirrorChanged`),
`divergence::DivergenceRefused` (out of scope, a side missing, a side `Moved`
since the preview, fetch limits) and `ForceRestoreRefused` (`NoRecord`,
`Moved`, `ObjectsMissing`, `Policy`, `Archived`, `Deleted`, `MirrorChanged`).

**Archived repos.** Nothing is forced or restored on either side, the forge's
included: a force, its preview, a restore of an overwrite or of a deletion and
the conflict levels of a sync all refuse. The web answers 403 and shows none of
those buttons.

Nothing else is written to a remote either:

| Path | While the repo is archived |
|---|---|
| Periodic sweep, and the short sync before a clone, fetch or push is served | does nothing in either direction (refs, moved tags, deletions, merge requests, releases); `last_notice` says why, and no ref is marked |
| "Sync now", `gitquarry mirror sync` | refused (403 on the web, whose button is hidden) |
| Approving a queued deletion, of a ref or a release | refused; cancelling one is allowed |
| A deletion approved before archiving | stays approved, applied after unarchiving |
| Deletion preview | says that nothing is deleted, without asking the forge |
| Publish mirrors | [publish-mirror-concept.md](publish-mirror-concept.md) §4 |

A repo archived while a sync runs is noticed before each write, there or here,
past the read cache: the run stops there, what it had already written stands,
and what is left is no failure. Only a write already on its way still lands. A
config that can't be read stops the writes too. The first sync after
unarchiving carries on from there.

**Deleted repos.** `archived::allow_writes` and the checks of forces and
restores refuse a soft-deleted repo the same way, by uid and past the read
cache, before each write to the forge: refs, moved tags, deletions, merge
requests, comments, releases and assets. Each write to this repo asks the same
first (`MirrorWrites`, `Target::allow_local_write`): a sync already running when
the repo is deleted imports no further merge request, comment, release or asset,
pulls no ref, and purges nothing that expired. A sweep skips it and records nothing;
a sync already under way stops, and a "sync now", "publish now", force or
restore that was waiting for its turn is refused. Approved deletions stay
approved. Restoring the repo resumes its mirrors with the next sync; a purge
deletes them, and a new repo that takes the name has none of them.

**Mirrors changed meanwhile.** Whatever waits for its turn goes by the mirror as
it is stored when that turn comes, not as it was when it was asked for, and what
runs long compares the two again before each write to the forge, past the read
cache (`archived::MirrorWrites`), and before each one to this repo. It stops when the mirror was deleted or
disabled, or when its URL, token, provider, direction, patterns, deletions, tag
moves, conflict level or what it syncs changed (`still_ordered_by`), also when the
URL was changed back meanwhile (`remote_generation`); a label, a
priority or a retention stops nothing. What is left is no failure and the next
sync does it by the new settings. A "sync now" whose mirror was disabled while
it waited, a force and a restore are refused instead. A mirror that was disabled
already still syncs when asked to.

**Checks**, the same in the preview and the apply, before anything is
written: the ref in `branch_patterns`/`tag_patterns`; the mirror's direction
writes the overwritten side; the repo not archived nor deleted; not a protected branch or
tag
(`RepoConfig::protected_branches`/`protected_tags`), in either direction; at
most `MAX_FORCES_PER_WINDOW` (10) forces of the mirror in `FORCE_CAP_WINDOW`
(24 h), counted from the log; both sides present and different; with pins,
neither side moved from them; for `RemoteWins`, the repo's push policy
(`InboundGate::check`: deleted repo, quota, signatures, blob
ceiling). The apply also needs the pins, the full ref name typed exactly, and
for the branch `HEAD` points at a separate confirmation, and the mirror still as
it was asked with. It holds the repo's sweep lock (`engine::sweep_lock_key`)
throughout.

**Apply.** The remote ref is fetched into a `divergence::Workspace` (§10) and
everything happens from there; the served mirror is never written.

- `LocalWins`: a pack of what the remote sha reaches and no manifest ref does
  is uploaded to the repo's packs (counted in `pack_bytes`), so the
  overwritten remote history is in the bucket; then the record; then `git
  push --atomic --force-with-lease=<ref>:<remote pin> <url> <local
  pin>:<ref>`
  ([git-push](https://git-scm.com/docs/git-push#Documentation/git-push.txt---force-with-leaseltrefnamegtltexpectgt)).
  A lost lease (the forge moved after the fetch) removes the
  record and reports `Moved(Remote)`; the uploaded pack is then unreferenced
  until the next `repack` drops it.
- `RemoteWins`: the record, then `pulled_refs::persist_pulled_refs` from the
  workspace with the local pin as lease (pack upload, manifest CAS, quota,
  last push); a lost lease removes the record and reports `Moved(Local)`.

Afterwards `last_synced` holds the written sha and the ref is `InSync`;
audited as `mirror.ref.force`, actor the user, target the repo, detail
`<mirror id>: <side> <ref> <old> -> <new>` (no URL, no token).

**The record.** `ForcedOverwrite` in
`repos/<uid>/mirrors/<id>/forced-overwrites`, named
`<side>-<hex of the ref>-<unix secs>`: `ref_name`, `side` (the overwritten
one), `overwritten_sha`, `written_sha`, `created_at`, `forced_by`, `status`
(`applied`, `restored`), `restored_by`, `restored_at`, `remote_generation`. Kept for the mirror's
`applied_retention` (§8.1); the runs that purge expired deletion records
purge these too (`force::purge_expired`). `gitquarry repack` keeps the
`overwritten_sha` of every record not restored yet through the same
`refs/gitquarry-keep/<n>` callback as deletions (`kept_objects` chains
`force::restore_points` after `deletion::restore_points`).

**Restore** (the tab's button, `restore_overwritten`). Only while the
overwritten side still holds exactly `written_sha` (else `Moved`; at
`overwritten_sha` already, only the record is marked). The objects are read
from the served mirror after downloading any bucket pack it lacks (the
`LocalWins` backup pack changes no ref, so a mirror in line with the
manifest never fetched it). Here: `InboundGate::check`, then the manifest CAS
against `written_sha`; on the forge: `push --atomic
--force-with-lease=<ref>:<written sha>`. The record becomes `restored`, the
mirror forgets the ref (`RefChanges::forget`), so the next sync compares the two
sides without a remembered sha, and it is audited as
`mirror.ref.force.restored`. For a remote-side record the tab also shows the
same push as a command to run by hand from a clone that has the sha.

## 9. Accepted design: releases (planned: tasks #263-#266, #268, #271, #272-#274)

A new phase after the ref phase, active only with `sync_releases`, **only in the
periodic sweep and "sync now"**, never in the 5-second pre-serve path (the
release API calls are far too slow for it).

### 9.1 The link entity (planned: task #265)

`ExternalReleaseLink` per mirror, at
`repos/<uid>/mirrors/<id>/release-links/<key>`. The key is the tag hex-encoded
(decision 6, #278) so a tag containing `/` does not create sub-prefixes (the
same hazard #254 fixed for deletion: `releases/v1/` also holds `v1/rc1`). Fields:
tag, remote id (u64 on GitHub and Gitea, the tag itself on GitLab),
`local_digest` and `remote_digest` as of the last sync (title, notes, draft,
prerelease), asset map `filename -> {remote_id, sha256, size}` plus each
asset's own back-off, the list's `etag`, last error and attempts. Written by
CAS with retry, like `merge_mr_link`. **The link is the tombstone**: a release
missing on one side with a link was deleted there; without a link it is new.
The digest covers title, notes, draft and prerelease, so "changed since the
last sync" is a comparison, not a diff of fields (#510: there is no diff; the
three-way works on whole-release digests). The assets are not in it (#526):
they are compared per asset against the asset map (§9.3), so the digests
stored before assets were synced stay valid, and an asset that fails or waits
does not make its release's metadata a conflict.

### 9.2 Algorithm (planned: task #266)

Per tag, with local release (`Remote::get_release` / `list_release_tags`), remote
release (the list of §9.4) and link:

- Only releases whose tag exists on both sides after the ref phase. Otherwise
  status "tag not synced".
- In one side only, no link: create on the other (push by API; pull with
  `domain::release::create`).
- Both, digests: only one changed since the link: copy it over; both changed:
  conflict, nothing written (resolved by §6.2 if the level is set).
- Direction as for `mr_sync`.
- Drafts: a local draft or prerelease goes up as such when the forge can hold
  one; when it cannot (GitLab), the release is skipped on both sides
  (`ReleaseSkip::Unrepresentable`, in `releases/pass/mod.rs`) and nothing is
  written. A remote draft is imported only if the token can see it. Prerelease
  is copied where the forge has it. The notes are copied verbatim;
  `generate_release_notes` is never sent. `ReleaseMeta` has no "latest" flag
  and one is not invented; on GitHub, create with `make_latest: "legacy"` so
  back-filling old releases does not mark the oldest one as latest.
- Never send `target_commitish` (GitHub would create the tag from the default
  branch) or GitLab's `ref`: **create only if the tag already exists on the
  remote**.
- Deletions follow §7 and the rules of §9.5.

### 9.3 Assets (#526, plan M12) `[V]` (`releases/assets/`)

Built as described below, for a release on both sides once its metadata
synced. Per asset name, three-way against the link's asset map: the forge's
content is its `digest`, or, without one, the entry's sha256 while the forge
still holds the same asset id and size (GitHub never changes an asset's bytes
under one id); present on both sides with no entry and no digest, the forge's
bytes are downloaded only to compare. Each asset has its own back-off
(`ExternalReleaseAsset::{attempts, retry_after}`) and its own state in
`ExternalMirror::release_asset_status`, which holds only the assets not in
sync. A pass moves at most `MAX_ASSET_TRANSFERS_PER_PASS` (32) assets and
`MAX_ASSET_BYTES_PER_PASS` (4 GiB); the rest is "deferred" to the next pass.
An import is weighed against the owner's quota before the download and again
on the downloaded size before anything is stored, counting what the pass
already imported; over it, the asset is skipped with the state "over quota"
and retried by later passes. A local asset replaced by the forge's version
goes to the release trash (`Remote::trash_asset`); a deletion follows §9.5's
rules, cap included, shared with the release deletions of the run, and is
audited as `mirror.release.asset.delete`. If a replacement removes one side's
copy and then fails, the asset's entry is dropped so the next pass copies it
again instead of reading the gap as a deletion. Asset download redirects may
also reach the forge's own address when the mirror's host is an IP literal
the operator allowed: `RedirectPolicy`'s `allow_cidrs` is that address plus the
ranges `[mirrors.forges."<host>"] asset_trusted_cidrs` declares for the
mirror's own host (none by default; `docs/configuration.md`). A policy never
sees another forge's ranges (`config::AssetTrust::for_host`): the forge picks
the target, so a hostile one could otherwise have an internal answer stored as
an asset. For the same reason a size or digest mismatch is recorded without
the size or sha256 the body had, and one too long reads like one too short.
The `assets` level of `on_diverge` is stored but has no effect: a conflict on
an asset stays manual.

- Upload, download, list, delete without loading the file in memory
  ([GitHub REST: release assets](https://docs.github.com/en/rest/releases/assets)).
  Upload is a streaming body from a temp file with `Content-Length`, to the
  uploads host, **at a URL we build from our own API base** (`uploads.github.com`
  or the GHES equivalent), never from the `upload_url` the server returns, so a
  server cannot pick the destination.
- Download with `Accept: application/octet-stream`; the answer can be 200 or
  302. Redirects are followed **by hand**, at most 3, only to https on the
  default port and a DNS name (no IP literal, no `localhost`): GitHub's CDN
  hosts are not a fixed list, so any such host is accepted, but no hop carries
  the token. The client never follows redirects by itself (§2.8). A separate
  client without the 15 s total timeout, with connect and read timeouts and a
  per-transfer limit sized to the asset (`gitquarry_forge_clients::github`'s
  `assets` module).
- sha256 is computed while transferring. To the remote: download the sealed
  object to a temp file (`Remote::download_asset`; a decrypt failure is a hard
  error, nothing is uploaded), recompute, compare with `AssetMeta::sha256`
  *before* uploading. To local: compare with the remote `digest` when present,
  then `domain::release::add_asset`, which seals it and applies the local
  2 GiB cap (`MAX_ASSET_UPLOAD_BYTES`) and the owner's quota — the import must
  check the quota itself: `add_asset` does not (#510 finding 2). Imported
  signatures (`*.asc`) go in as ordinary assets; `add_asset` reads a whole
  file when it receives a signature, so the import path never passes a
  signature to it (#510 finding 3).
- Replacing an asset is delete then upload (both forges reject a duplicate name
  with 422). A 502 can leave an asset in `starter` state; it is deleted.
- Over 2 GiB or over 1000 assets per release
  ([about releases](https://docs.github.com/en/repositories/releasing-projects-on-github/about-releases)):
  status "not syncable", no retry.
- Signatures (`AssetMeta::signature`): uploaded as `<file>.asc` and imported
  without verifying (decision 7). Source archives the forge generates are not
  uploaded (decision 8), and the ones `generate_source_archives` makes locally
  are not either.
- Immutable releases on GitHub
  ([immutable releases](https://docs.github.com/en/code-security/supply-chain-security/understanding-your-software-supply-chain/immutable-releases)):
  a 422 on deleting an asset or the tag is a **permanent state**, not a retry.

### 9.4 HTTP layer: rate limits and ETags (planned: task #263)

A common layer in `gitquarry-forge-clients`, per the
[GitHub rate limits](https://docs.github.com/en/rest/using-the-rest-api/rate-limits-for-the-rest-api)
and [best practices](https://docs.github.com/en/rest/using-the-rest-api/best-practices-for-using-the-rest-api):
honour `retry-after`; if `x-ratelimit-remaining` is 0 wait for
`x-ratelimit-reset`, otherwise at least a minute; exponential backoff with an
attempt cap; requests in series per forge and token, across mirrors, and at least
1 s between ones that modify (an asset upload gives up its turn once it starts);
conditional GETs with `if-none-match` (an authenticated 304 does not count
against the primary limit). A wait never holds up other repos' sweeps beyond a
bound: if it would be longer, the work is postponed to the first tick after it
ends, with a stored status. `redirect::Policy::none()` stays. A `ReleaseApi` trait (planned:
task #264), separate from `ForgeApi`, carries list (paginated, with ETag), get
by tag, create, update, delete, per
[GitHub REST: releases](https://docs.github.com/en/rest/releases/releases); a
`RemoteRelease` type with id, tag, name, body, draft, prerelease, assets (id,
name, size, `digest`) and a stable digest for the three-way algorithm. Token
permissions: fine-grained token with "Contents: write" and "Metadata: read"
([permissions](https://docs.github.com/en/rest/authentication/permissions-required-for-fine-grained-personal-access-tokens)).

An ETag per list is only sound with a single page (#510: GitHub caps a list
at 100 releases with `per_page=100`): it is stored per mirror and only after
a full pass without errors; a multi-page list is treated as changed. The
pacing lives in a public `Pacing` (`ForgeHttp`, plan M1): at least 1 s
between writes, 60 s maximum wait for a rate limit, injected with
`GitHubForge::with_pacing` so tests can collapse it (decision D5).

### 9.5 Release deletions (#523, plan M9) `[V]` (`releases/delete.rs`)

Under the mirror's `deletions` mode, with no switch of its own (decision D4
of #510): a synced link and the release missing on one side means delete on
the other **only if it has not changed since the last sync** (digest equals
the link's, on the forge the same release id, and every asset it holds is one
the link recorded with the same content: `assets::{local_all_synced,
remote_all_synced}`); otherwise conflict and nothing is deleted. The link gains
no asset while the release is on one side only, so an approval never covers one
added after it. Tags outside the patterns, `Off`, or a direction that
can't write the surviving side leave it alone and say why.

- To the remote: `DELETE /releases/{id}` with the id the link recorded
  (this does not delete the tag; the tag follows its own rule of §7). Planned
  only from a fresh listing: a pass that may delete on the forge sends no
  `if-none-match`. The release is read once more right before, and one that
  changed since the listing is left for the next pass. A 422 (immutable release) is a lasting status, not a
  retry: sweeps don't ask again, a manual sync does.
- To local: `Remote::trash_release_at` (§8.2), never
  `domain::release::delete`, at the etag its digest was read from: a release
  edited here since is refused (`TrashRefusal::Changed`) and retried on the
  next pass. Restorable from the trash.
- A linked release missing from the forge's listing whose forge copy was last
  seen as a draft is never taken for deleted: GitHub lists drafts only to a
  token with push access. The link records the forge's draft flag
  (`remote_draft`) on every write; a link from before it knows the flag only
  when both digests agree (then it is the local one), and unknown counts as
  a draft. Status "missing from the forge's listing but last seen there as a
  draft".
- Shares the per-run cap with the ref phase of the same run (§7.6): more
  candidates than what is left blocks them all and is audited once
  (`mirror.deletion.blocked`). Each deletion is audited as
  `mirror.release.delete` with actor `mirror:<id>`.
- `Confirm` queues release and asset deletions in the queue of §7.3
  (`deletion::release_queue`, `releases::confirm`), as entries of kind
  `release` beside the refs': named `release-<side>-<hex tag>` and
  `asset-<side>-<hex tag>-<hex name>`, so a tag and its release never share
  an entry, and carrying the precondition the deletion was judged on (the
  local release's etag, the local asset's sha256, or the forge id) in place
  of a sha. Entries stored before carry no kind and load as refs; `gitquarry
  repack` and the ref restore read ref entries only. An entry is approved or
  discarded in the mirrors tab or with `gitquarry mirror approve|cancel
  --release TAG [--asset NAME] --expect VALUE`, audited as
  `mirror.deletion.approved`/`cancelled`; a later pass applies an approved
  one only while the judgement still yields the same precondition, as the
  approver, through `trash_release_at`/`trash_asset_at` at it (a release
  that moved on is refused there and queued afresh). A discarded entry holds
  under `Auto` too. Entries are kept while the pass doesn't reach their
  release, dropped once it judges no such deletion, and capped at
  `MAX_QUEUED_RELEASE_DELETIONS` (500) per mirror; the per-run cap and the
  circuit breaker below hold before anything is queued. Status "the
  deletion waits for approval in the mirror's queue".
- Circuit breaker: when at least 3 linked releases still held here, and more
  than half of the linked ones, are missing from one fresh listing, every
  release deletion of the pass is held back, reported and audited once like
  the cap (`releases::pass::mass_vanish`): a token that lost access or a
  forge answering an empty list looks like that, and the per-run cap alone
  would empty this side a cap at a time. Deleting the last release or two is
  ordinary and passes.

## 10. Accepted design: seeing and forcing a divergence (built: tasks #295, #296; planned: #297)

- **Diff view (#295), built `[V]`** (`divergence::Workspace`, web
  `repo_settings/mirror_diff.rs`). The remote ref is fetched to
  `refs/gitquarry-mirror/<id>/<ref>` (`divergence::private_ref`) in a bare repo
  of its own in a temporary directory, which borrows the served mirror's
  objects through `objects/info/alternates`; not in the served mirror, where
  `upload-pack` would advertise the ref (no `uploadpack.hideRefs` is set) and
  `sync_bare_repo_from_s3` would delete it on its next slow path. The served
  mirror's lock is held shared for the workspace's life; dropping the workspace
  deletes it, so retention is one request (or one CLI run) and nothing reaches
  the manifest, a push, a backup, the publish mirror or a repack (which builds
  its own throwaway mirror from the bucket). The fetch is
  `git_remote::fetch_untrusted` (no hooks, no tags, no submodules, fsck, no
  user or system config, only the transport the URL names, token in the
  environment) under `DiffLimits` (defaults: 256 MiB fetched, 120 s for
  `ls-remote` plus fetch, 50 commits per page and side, 300 files per side,
  512 KiB of one file's patch, no patch for a file over 5 MiB or binary).
  Computed: merge base (or the empty tree for unrelated histories),
  `rev-list --left-right --count` and each side's commits by
  `--left-only`/`--right-only` with `--skip`, `diff-tree -z --name-status` per
  side, one file's `diff-tree -p` with `--literal-pathspecs`; for tags, each
  side's kind (lightweight, annotated, signed by the presence of an armour
  block, not verified), target and message. The web action `view_mirror_diff`
  is a POST, Owner tier, CSRF; follow-ups carry the two shas shown and refuse
  if either side moved. Remote subjects, names, paths and tag text are
  escaped and never linked.
- **Forced sync (#296), built `[V]`** (`force/`, web
  `repo_settings/mirror_force.rs`). Under a difference panel, one button per
  side the mirror's direction can write (`preview_mirror_force`); the preview
  shows both shas, the direction, the commits the overwritten side loses and,
  for the default branch, a warning with its own checkbox; `apply_mirror_force`
  needs the ref's full name typed and carries the two shas shown, so a side
  that moved refuses; each mirror lists its forced overwrites with a
  `restore_mirror_force` button. All three are POST, Owner tier, CSRF. One ref
  per action, no "force all"; protected refs never; cap of 10 per mirror and
  24 h; audit and recovery per §8.3. Automatic resolution (§6.2, #298) goes
  through the same module and is listed with the same buttons. Adds no enum
  variants.
- **CLI (#297).** `gitquarry mirror diff --repo R --mirror M --ref REF` and
  `gitquarry mirror force --repo R --mirror M --ref REF --direction local|remote
  --apply`; without `--apply` it is a preview; the same confirmation, audit and
  recovery record; the same domain layer as the web.

## 11. Providers

| Provider | Refs (git) | Releases | Assets | Notes |
|---|---|---|---|---|
| GitHub (and GHES) | yes, today | planned: #264, #266 | planned: #270, #271 | first target; draft, prerelease, `make_latest`, immutable releases; limits 2 GiB and 1000 assets |
| Gitea / Forgejo | yes, today | planned: #272 | planned: #272 (multipart `/releases/{id}/assets`; depends on #271) | the `Codeberg` provider already serves any Gitea or Forgejo host; it is **relabelled in the UI** "Gitea/Forgejo (Codeberg)", no new variant (decision 10). Draft and prerelease exist. [Gitea API 1.22](https://docs.gitea.com/api/1.22/); Forgejo's API at the version Codeberg runs. Token scope `write:repository` |
| GitLab | yes, today | planned: #273 | links only | no draft, no prerelease: a local release that is a draft or a prerelease is skipped on both sides (`ReleaseSkip::Unrepresentable`, "the release is a draft or prerelease, which this forge's releases cannot hold"), not published and not edited. `GET/POST /projects/:id/releases`, `GET/PUT/DELETE .../releases/:tag_name`; deleting the release does not delete the tag; never send `ref`. Binaries need the generic package registry and are a separate task if the owner wants it (decision 9). Role Developer, scope `api`. [GitLab releases API](https://docs.gitlab.com/api/releases/) |
| Other, Bitbucket | yes, today | none | none | tags only. `sync_releases` is refused when saving, and a stored mirror that has it on reports "releases not supported by this provider" without failing the rest, unlike `mr_sync::build_forge`, which fails every tick (planned: task #274). Bitbucket has only a flat "Downloads" list without tags ([Bitbucket Cloud downloads](https://developer.atlassian.com/cloud/bitbucket/rest/api-group-downloads/)); it is not added as a provider (decision 11) |

## 12. Phases, tasks and dependencies

| Phase | Task | What | Depends on |
|---|---|---|---|
| 0 | #254 | release delete is exact (`v1` no longer deletes `v1/rc1`) | none; **already in this tree** (`Remote::delete_release` lists direct children of `assets/` only) |
| 0 | #255 | this document | #278 |
| 1 | #256 | new `ExternalMirror` fields (§4) | #278 |
| 1 | #257 | tag planning: move, re-tag, non-commit tags (§5); **built** (§2.5) | #256 |
| 1 | #259 | circuit breaker, pending queue, preview (§7) | #256 |
| 1 | #258 | propagate ref deletions, tombstone and lease (§5, §7) | #256, #257, #259 |
| 1 | #260 | audit for every deletion and move | #257, #258 |
| 1 | #261 | settings UI for tags and deletions | #256, #258, #259 |
| 1 | #262 | tag tests against bare repos | #257, #258, #259 |
| 1 | #275 | orphan rule: reject deleting a tag with a release (§7.10) | #254 |
| 1 | #286 | recoverable deletions: refs built (repack keeps, restore, retention, CLI); release trash with #268 | #254, #256, #259 |
| 1 | #295 | diff view of a diverged ref | #256, #257 |
| 1 | #296 | forced sync with preview, confirmation, recovery | #256, #257, #259, #295 |
| 1 | #297 | CLI `mirror diff` and `mirror force` | #295, #296 |
| 1 | #298 | conflict levels and `sync_priority` behaviour; **built** for branches and tags (§6.2) | #256, #296, #259 |
| 2 | #263 | HTTP layer: retries, rate limits, ETag | none |
| 2 | #264 | `ReleaseApi` and GitHub releases (no assets) | #263 |
| 2 | #267 | fake GitHub forge for tests | #264 |
| 2 | #265 | `ExternalReleaseLink` | #256 |
| 2 | #266 | release metadata sync engine | #264, #265, #257 (tests use #267) |
| 2 | #268 | propagate release deletions | #266, #259, #254, #260 |
| 2 | #269 | releases UI | #266, #261 |
| 3 | #270 | streaming asset transfer for GitHub | #264 |
| 3 | #271 | asset sync, sha256 both ways | #270, #266, #268 |
| 4 | #272 | Gitea/Forgejo | #266, #268, #271 for assets |
| 4 | #273 | GitLab, links only | #266, #268 |
| 4 | #274 | Other and Bitbucket: tags only | #266, #256 |
| all | #276 | backup inventory for the new prefixes | #259, #265 |
| all | #277 | user documentation and CHANGELOG | #255, #268, #271 |

Order of work: phase 1 refs (#256, then #257 and #259, then #258), the recovery
and force tasks alongside them, then releases (#263 first, it has no
dependency), then assets, then the other providers.

### Where the board and the code differ

- `sync_repo_mirrors` used to take no parameter telling the pre-serve hook from
  the periodic sweep. #328 added `SyncTrigger` (§1.3), which every entry point
  passes down to `sync_mirror_once`; tag moves (#257) already check it. `[V]`
- Line references in the board (`engine.rs:274-326`, `497-520`, `64-85`,
  `178-214`) are from an earlier tree; as of 2026-12-19 `RefAction` is at
  l.362, `plan_ref_sync` at l.420, the ref-set construction (the `wanted`
  filter inside `prefetch_remote_objects`) at l.1141-1155 and
  `sync_one_mirror_now` at l.236. #329 refreshed the board comments with
  these.
- #257 described the re-tag failure only for `PushOnly`; in a direction that
  allowed pulling the same case became a `Pull`. Both now follow the moved-side
  rule (§2.5).
- The source comments cited a section "Comentarios hacia adentro" of this document.
  This document covers the anti-loop rules in §2.7 but has no section by that
  name; #329 rewrote those comments to cite §2.7.
- The release work of #263–#277 was broken up again by #510 into fragments
  M0–M16 (board tasks #511–#530) after its design pass; §8.2, §9.1, §9.4, §13
  and §14 above already reflect those findings (the trash shaped as M8, the
  ETag-per-list limit, the `FakeGitHub` of M2a/M2b, D1–D5). The old tasks
  remain on the board as umbrella descriptions until each fragment lands.

## 13. Testing

- Refs and tags: local bare repos with `remote_url` rewritten to a path
  (`tests/engine/engine.rs`, helper `tick`), as today; tags lightweight, annotated and
  signed, created, moved, deleted on each side, in the three directions, with
  patterns, protected tags and the breaker (#262). The annotated tag object
  must arrive with the same sha, so a signature is preserved.
- REST: a stateful axum fake forge in the style of `FakeGitLab`
  (`tests/engine/mr_sync.rs`): releases (paginated with `Link`, ETag and 304, by tag,
  create, PATCH, DELETE), assets (upload route, 422 on duplicate name, download
  with a 302 to another host, `digest`), 403/429 with `retry-after` and
  `x-ratelimit-*`, and an "immutable release" mode that returns 422 (#267). Git
  stays a local bare repo. If the client needs a configurable API URL it comes
  from the mirror's URL (as `api_base_for` does), never by widening visibility
  for tests (`CLAUDE.md`, Tests).
  Built as `FakeGitHub` in `gitquarry-test-support` (#510 decision D2): one
  server answers both git smart-HTTP (a real bare repo, framed like
  `git-http-backend`, so `git push`/`fetch` work against `http://127.0.0.1`,
  which `check_authority` accepts where a local path is refused) and the
  `/api/v3` REST subset with bearer auth, `Link` pagination with absolute
  followable URLs, ETag, 422 on a missing tag or a duplicate asset name, 429
  with `retry-after` and `x-ratelimit-*`, staged failures (a next-upload 502),
  immutable-release 422s, a separate download host for the 302, and a request
  record the tests assert against. The mirror tests use `mirror_extra_hosts`
  with `http://127.0.0.1` as `mr_sync.rs` does.
- Per `CLAUDE.md`, every test lives in the crate's `tests/` and uses only the
  public API; no real forge in CI.
- Backup: explicit cases for the new prefixes in
  `crates/gitquarry-core/tests/backup/backup_inventory.rs` (#276). If the release links
  are lost in a restore, the next run sees every release as new, which is the
  safe side and is documented.

## 14. Not decided, not verified

Not decided:

- ~~Whether the trash counts against the owner's quota during retention
  (#286).~~ Decided by #510 (D1): yes, the sealed bytes stay in the bucket and
  count during retention.
- ~~Whether `domain::release::add_asset` checks the owner's quota.~~ #510
  found it does not; the import path of M12 must check before
  `add_asset` (`InboundGate` semantics as for a pulled ref).
- What becomes of the records of a removed mirror: `domain::delete` removes
  the mirror object only, so its `pending-deletions` (and `mr-links`) stay in
  the bucket, listed by no command, purged by no run and no longer kept by
  `repack` (§8.1).
- The exact "newest" date field for assets (#298); releases' are §6.2's.
- Whether release deletion has its own switch separate from `sync_releases`
  (#269 says "if the owner separates it").
- Whether GitLab binaries go through the generic package registry (a separate
  task, only if the owner asks for it).
- Whether `Auto` may later be restricted to refs only; today it covers refs and
  releases on both sides.

Not verified (nobody has run these against a real forge or at scale; the
kb #251 report's own "not verified" list is not stored on the board, so this is
rebuilt from the tasks and the code):

- How GitHub, GitLab and Gitea answer a tag moved with
  `--force-with-lease` (§2.5): the engine's tests run against a local bare
  repo only.
- That `--force-with-lease` and `--atomic` work as expected against each
  provider, including their tag refs, and that protected-tag settings on a
  forge produce a clear error.
- Whether a remote that rejects deleting its default branch, or a tag under a
  tag-protection rule, can be told from a lost lease.
- The GitHub release behaviours the design relies on: `make_latest: "legacy"`,
  no `target_commitish`, `GET .../releases/tags/{tag}` hiding drafts, an asset
  left in `starter` state after a 502, the digest field on assets, the 2 GiB and
  1000-asset limits. They are taken from the official pages linked above and
  not tested.
- That Gitea and Forgejo (the version Codeberg runs) expose an asset checksum;
  if not, verification is against the sha256 computed on download.
- GitLab: the permission level for creating a release, and that deleting a
  release leaves the tag.
- Rate-limit headers on GitHub Enterprise Server and on self-hosted Gitea.
- That the 5-second pre-serve path and the 15-minute sweep are enough for the
  release phase on a repo with many releases; no measurement exists.
- That a token stored by an old binary survives the rollback behaviour of §4 in
  a mixed-version deployment.
- That the private-namespace fetch of §10 cannot be abused to import an
  unbounded history (limits are specified, not measured).

## 15. Official documentation relied on

- [GitHub REST: releases](https://docs.github.com/en/rest/releases/releases)
- [GitHub REST: release assets](https://docs.github.com/en/rest/releases/assets)
- [GitHub REST: rate limits](https://docs.github.com/en/rest/using-the-rest-api/rate-limits-for-the-rest-api)
- [GitHub REST: best practices](https://docs.github.com/en/rest/using-the-rest-api/best-practices-for-using-the-rest-api)
- [GitHub: fine-grained token permissions](https://docs.github.com/en/rest/authentication/permissions-required-for-fine-grained-personal-access-tokens)
- [GitHub: about releases (limits)](https://docs.github.com/en/repositories/releasing-projects-on-github/about-releases)
- [GitHub: immutable releases](https://docs.github.com/en/code-security/supply-chain-security/understanding-your-software-supply-chain/immutable-releases)
- [git-push](https://git-scm.com/docs/git-push)
- [git-repack](https://git-scm.com/docs/git-repack)
- [GitLab releases API](https://docs.gitlab.com/api/releases/)
- [Gitea API 1.22](https://docs.gitea.com/api/1.22/)
- [Bitbucket Cloud downloads](https://developer.atlassian.com/cloud/bitbucket/rest/api-group-downloads/)

No official documentation was consulted again while writing this file: the
links come from the design report and the board tasks, and the statements
about the forges' behaviour are those of the report.
