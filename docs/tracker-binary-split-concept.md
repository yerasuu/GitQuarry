# `gitquarry-tracker` binary split

## Context

Builds on `docs/tracker-concept.md` (the tracker feature roadmap: workflow states,
sprints, hierarchy/dependencies, transition history, reporting, automation; its
Status section says which phases are built). That
doc is unaffected by this one — it stays scoped per-repo (no cross-repo/portfolio
boards, a call it makes explicitly) and every phase it describes is still built on
top of whatever shape lands here. This doc adds exactly one thing: moving
`gitquarry-tracker` out of the same process as `gitquarry-core`/`gitquarry-webui`
into its own binary, talking back only over loopback HTTP — the same posture
`gitquarry-ci` (`docs/ci-cd-concept.md` on the `feature/cicd` branch) and `gitquarry-federation`
(`docs/federation-binary-split-concept.md`) already have. Core stays fully usable
without it: a deploy that doesn't configure `[tracker]` just loses the tracker tab,
the same "`None` = feature fully off" pattern `federation`/`ci`/`artifacts` already
establish.

**This is not a latency win — today, in-process, is strictly faster.** The
justification is deploy-shape: independent versioning/scaling/restart of an
optional feature, generalizing the compile-time-optional posture
`gitquarry-tracker` already has (`feature = "tracker"`) to a runtime/deploy-time
one. Every repo page that shows an issue/PR count, and the issues/board/milestones
tabs themselves, now cost a loopback round trip that used to be a plain Rust
function call. Worth it only if the deploy flexibility matters to an operator more
than that latency — a call each deployment makes for itself by configuring
`[tracker]` or not, not one this doc makes for them.

Four things settled by inventorying `gitquarry-tracker`'s actual coupling to
`gitquarry-core` before drafting (not assumed; this is the pre-split inventory, with
the pre-split names such as `domain::pull_request`):

1. Tracker leans on core for: `AppContext`/`ResolvedRepo` (storage backend +
   cipher), storage primitives (`Backend`/`Cas`/`Uid`/`REPOS_PREFIX`/thread
   helpers/CAS-retry backoff), `auth::access::get_user` (assignee-exists check),
   `i18n::Locale` + a dozen `i18n::shared::*` error strings, `validate::validate_issue_title`,
   the in-process `RepoEvent` bus (both directions), and `domain::pull_request::get`
   + `closing_issue_numbers` (core's own PR domain layer, read for issue auto-close
   and board PR-card validation).
2. `RepoConfig.labels` was the *only* `RepoConfig` field tracker read when this was
   drafted — no `visibility`/`protected_branches`/anything else. Tracker now also reads
   the effective `workflow_states`, `issue_priorities` and `issue_kinds` (through
   `workflow_states(uid)` and `issue_fields(uid)`), still nothing else.
3. `gitquarry-webui` calls tracker's `domain::*` functions directly today, `ctx: &AppContext`
   passed straight through, zero serialization boundary. Permission checks
   (`require_manage_permission`, `effective_permission_for_user`) already happen
   in `webui` *before* calling into tracker — tracker's own domain functions never
   make an access decision themselves beyond a narrow author-only check on
   comment edit/delete. That division doesn't change here.
4. `gitquarry-federation`/`gitquarry-ci`'s existing `core_client.rs` files are the
   working template for "a split-out binary's outbound calls into core" — same
   `CoreClient { base_url, internal_token, http: reqwest::Client }` shape, every
   call carrying `X-Internal-Token` + `gitquarry_wire::WIRE_VERSION_HEADER`.

## Status

The split is implemented: `gitquarry-tracker` is its own binary, `gitquarry-webui`
reaches it through `ctx.tracker` (`webui/tracker_client.rs`), core serves tracker's
callbacks from `crates/gitquarry-core/src/tracker_api.rs`. The text below is the
original design; where the tree differs, the entries below say so. What changed
since it was written:

- Terminology: pull requests became merge requests, so the lookup is
  `GET /_internal/tracker/merge-request?uid=&number=` (`CoreClient::mr_summary`, answering
  `MergeRequestMeta`), not `/_internal/pull-requests?repo=&number=` / `pr_summary`, and a
  board card is `CardRef::MergeRequest`.
- Core serves nine routes to tracker, all in `tracker_api.rs`: `/_internal/repos/labels`, `/_internal/repos/state`,
  `/_internal/repos/workflow-states`, `/_internal/repos/issue-fields`, `/_internal/repos/reader`,
  `/_internal/users/exists`, `/_internal/users/account`, `/_internal/tracker/merge-request` and
  `/_internal/tracker/event`. `internal_api.rs` holds none of them.
- Tracker refuses every write on an archived repo in one layer over its router (`web/archived.rs`), which asks core's
  `/_internal/repos/state` before the handler runs, so a new route is covered without doing anything. Core answers it
  past its cache. With no answer nothing is written (502). Only the two pushes about a merge request
  (`merge-request-merged`, `merge-request-referenced`) go round it, as they record a change that landed before the
  repo was archived.
- Every call `tracker_client` makes about a repo's issues, board or milestones also carries `?viewer=`, a
  `gitquarry_wire::tracker::Viewer` as JSON: the account the answer is for and whether it may see every
  confidential issue. Core decides it (`access::session_viewer` for a session, `api::tracker::token_viewer` for a
  token) and tracker filters with it, so no page does. Left out, it means what anybody may see; one that can't be
  read is a 400. An issue it may not see answers every route of its own, writes and thread included, as a number
  that was never filed; one that can't be parsed may be confidential, so only who sees every issue is told of it. The ids in use (`state-ids`, `field-ids`)
  take none, as they count every issue.
- A visible issue never names one the viewer may not see: links, ancestors, mentions, events and the issues of a merge
  request leave it out before any list is cut or counted, and its version is a digest of what is left. An edit keeps
  the links it left out. A dependency between a public issue and a confidential one is stored in the confidential one
  alone, so that nothing on the public one changes; a parent lives in the child, which is then written with neither a
  new `updated_at` nor an event.
- The board leaves out the card of an issue the viewer may not see, and every write works on what is left: the card's
  id names no card, positions, the 200 cards and "is the column empty" count the visible ones, and the hidden ones
  stay stored in their column. Removing a column that holds only hidden cards moves them to the nearest one left,
  without a transition of their issues; with no column left they go with it.
- The totals stored with a milestone count public issues alone, whoever writes them. With `?reconcile` the answer adds
  the confidential ones its viewer may see, without storing them. Whatever changes whether an issue is confidential
  has to move the stored totals with it, and whoever stores a total counted from a scan has to read the milestone
  before the issues and write it on that etag: a mark counts again once it has landed, which makes an older count fail.
- `gitquarry restore` writes issues without this binary, so it leaves the same note as a mark for each confidential one
  (`storage/issue_marks.rs`): a running tracker then stops answering with the public version it keeps in memory.
  It settles each issue against the live one (`gitquarry_core::backup::restore_issues`) before anything of its thread: one
  that is confidential now keeps its mark, `readers`, `assignees` and `assignee_uids`, and the milestones go back without counting it. So a
  change to what those fields mean, to how a milestone counts or to what tells an issue that can't be parsed has to be made there too.
- `IssueMeta.readers` holds the accounts of the author and the assignees of a confidential issue, as a name can pass to
  another account. Tracker resolves them through core when one is filed, marked or assigned (`domain/issue/write.rs`),
  and only for a viewer who sees every confidential issue. Tracker stores none while the bucket's reader floor admits a
  release that would show it: it refuses an otherwise good request with the code `reader_floor`, and core raises the
  floor and repeats it (`tracker_client::admitting_confidential`, for the API and the web forms alike). Marking moves the issue's dependencies into it, and no event of it is pushed
  to core while it is confidential.
- Taking the mark off publishes only what was confirmed (`domain/issue/publish.rs`). The version of a confidential issue
  is `<issue>.<thread>` for a viewer who may take the mark off, and that write is refused without it or if either half changed;
  other edits look at the first half. Comments and questions are objects of their own, so whoever writes one on a
  confidential issue stores it as `unsettled`, rewrites the issue unchanged, which fails any publication decided before,
  and then settles it. If the issue is public by then the entry is taken back. One left `unsettled` by a writer
  that died is only told to whoever sees every confidential issue until a publication confirms it.
- A process keeps a repo's issues in memory for up to 10 seconds (`web/listing.rs`), and another one on the bucket may
  mark an issue meanwhile. So whoever writes a confidential issue over a stored one first leaves an object named after
  its number in `repos/<uid>/issue-index/marked/` (`storage/issue_marks.rs`), and a kept listing is only answered from
  after listing those names and reading again the issues that are there and that it has as public, plus the
  confidential ones the viewer reads for being its author or assignee. If any of them changed, it reads every issue again.
- A write of a question carries who makes it with their uid, apart from the `Viewer`, which names nobody for a token
  that may not see confidential issues. `GET /_internal/questions` gives pages of at most 100 and reads about a
  thousand questions for one: where a page ends is never decided by a question its viewer may not see. With `dry_run` a
  write is checked and not stored. Asking goes through the same `reader_floor` refusal as a confidential issue.
- Time on issues (`GET|POST /_internal/issues/{n}/time`, `POST .../time/{id}/edit` and `.../delete`) is one object per
  entry in `repos/<uid>/issue-time/`, whose key starts with the number of its issue. A write carries the uid of who
  makes it, like one of a question, and a read carries its reader's in `time`: whoever sees the issue gets its total,
  and an entry of somebody else is only listed for a moderator and is otherwise as missing as one that doesn't exist.
  The first entry and the first time estimate go through the `reader_floor` refusal too.
- What an account chose to be told of an issue (`GET|POST /_internal/issues/{n}/subscription`) is found by its uid, sent
  apart from the `Viewer` for the same reason: in `account` to read it, in the body to write it. Nothing answers who else
  follows the issue. The uids that muted it go to core with each notice, as a recipient may come without one.
- A change of the time estimate is an event of the issue's thread, `time_estimate_changed`, read under the rule of the
  entries: `GET /_internal/issues/{n}/events` takes the same `time`, and leaves it out for whoever is neither a
  moderator nor the one who made it, and for a read that doesn't say whose it is. An event holds a name and no uid, so it
  is somebody's own only if their account had that name before the event. The estimate itself is on the issue, for
  whoever sees it.
- The time totals of milestones are computed when a read asks for them with `time_totals`, from the issues its viewer
  sees: a stored one could only be right for one viewer. Nothing in the answer tells that other issues exist. What each
  issue adds up to is kept with the listing of `web/listing.rs`, so for up to 10 seconds, and dropped with it by any
  write of this process.
- The merge push (core to tracker, `POST /_internal/tracker/merge-request-merged`, a
  `MergeRequestMergedNotification { repo_uid, mr_number, actor, title, description }`, `actor`
  being who merged) is sent only when core decided the merge closes issues (`closes_issues` in
  `domain/merge_request/mod.rs`: core holds the repo config and the head); tracker closes the
  issues of the `closes #N` it parses in the text it receives, with what the links of the merge
  request say above it ([tracker-concept.md](tracker-concept.md#merge-requests-linked-to-issues)). Each issue it closes gets `closed_by = "!N"`, the close reason
  `MergeRequest { number }` and one `ClosedByMergeRequest` event by `actor` on its event thread;
  it no longer leaves a comment.
- Every loopback request that changes an issue names its actor: the username core took from the
  authenticated session, never from a field the browser sent. That is `CreateIssueRequest`,
  `EditIssueRequest`, `IssueChangeRequest { actor, change: IssueFieldChange }`,
  `EditIssueRelationsRequest`, `CloseIssueRequest`, `ReopenIssueRequest`,
  `TransitionIssueRequest`, the three comment requests, `AddBoardCardRequest` and
  `MoveBoardCardRequest` (a card entering a bound column moves its issue), plus the merge push
  above. Tracker checks it with core's username rules (`validate::validate_actor`: 1 to 128
  bytes, not blank, no control characters, `/` or `\`) and answers 400 for a malformed one and
  422 for a missing one, before anything is read or written. It is recorded on the issue's event
  thread (`issues/<N>/events`) and, for a close by hand or a transition into a terminal state,
  as `closed_by`.
- That change broke the loopback contract on purpose in 0.8.0: an `IssueChangeRequest` used to
  be the bare `{op, value}` operation, and edit, reopen, transition, relations and card moves carried
  no actor. A 0.8 tracker refuses a 0.7 core's edits, field changes, reopens, transitions,
  relation edits, card moves and merge pushes (422, no actor), and a 0.7 tracker
  refuses a 0.8 core's field changes and records nobody for the rest, so core and tracker are
  upgraded together, never one at a time.
- Tracker's own events are `IssueOpened`, `IssueClosed` and `IssueReopened`
  (`TrackerEventKind`), pushed on `POST /_internal/tracker/event`.
- `gitquarry-core`'s `tracker` feature is a dependency-free behaviour flag (core never links
  tracker); the `gitquarry-webui` and `gitquarry-server` `tracker` features turn it on.
- The `[tracker]` section is `config::TrackerSection { internal_bind, internal_token,
  internal_token_previous, tracker_url, allow_non_loopback }`; tracker's own file is `gitquarry-tracker.toml`
  (`GITQUARRY_TRACKER_CONFIG`), keys `listen`, `core_internal_url`, `internal_token`,
  `internal_token_previous`, `allow_non_loopback`, `shutdown_grace_secs` plus the bucket and
  `passphrase`. `allow_non_loopback` exposes plain HTTP that carries `internal_token`: it needs a
  private network or TLS ([configuration.md](configuration.md)).

## Design decisions (settled, not open)

| Question | Decision | Why |
|---|---|---|
| Where does it live | New binary `gitquarry-tracker`, same optional/separately-deployed posture as `gitquarry-ci`/`gitquarry-federation` — core stays fully usable without it. | Consistent with the project's established third/fourth-process precedent; no new architectural shape invented. |
| Config | `gitquarry-tracker.toml`, same env>cwd>gitroot>userglobal resolution as `gitquarry-ci.toml`/`gitquarry-federation.toml`, never merged with `gitquarry.toml`. | Matches the existing two-and-three-binary precedent exactly. |
| Storage | Own `s3db` bootstrap against the *same* bucket, own prefix (`repos/<uid>/{issues,board,milestones}` — unchanged paths, just written by a different process now). `REPOS_PREFIX` becomes a small locally-duplicated `&str` constant in `gitquarry-tracker` (it must stay byte-identical to core's own, but it's a single fixed literal, never going to drift — not worth a shared crate for one string). | Same "own bucket access, own prefix" pattern `gitquarry-ci`'s `ci/<repo-uid>/...` and `gitquarry-federation`'s peer/token namespaces already established. |
| IPC | Bidirectional loopback, same shared `internal_token` secret. **webui → tracker**: issue/board/milestone CRUD + reads — core/webui is the caller here, never a browser directly, so this is closer in shape to `gitquarry-ci`'s narrow `core_client.rs` than to `federation_proxy.rs`'s browser-facing byte-proxy. **tracker → core**: `repo_labels(uid)`, `workflow_states(uid)`, `issue_fields(uid)`, `user_exists(username)`, `mr_summary(uid, number)` and `push_event` (all new `/_internal/*` endpoints in `tracker_api.rs`; none reused). **core → tracker**: an MR-merge notification push, mirroring `gitquarry-ci`'s own "core calls out to CI's loopback to push trigger events" leg (documented there as "not used yet" — this split is the first thing that actually exercises that shape). | Every direction is a variant already proven somewhere in this codebase; no new IPC shape invented, just a fourth user of the existing one. |
| Auth model | Tracker itself has **zero session/CSRF concept** — every call arrives from `webui` (still same-process as core) carrying the already-decided actor's username as plain request data, e.g. `{"actor": "alice", "title": "...", ...}`. `webui` keeps doing its own permission check in-process exactly as today, unchanged; tracker trusts the call because only `internal_token`-holding core ever reaches it, same posture `gitquarry-ci`'s loopback API already has. | Simpler than `federation_proxy.rs`'s cookie/CSRF-header-assertion dance, which exists specifically because federation's *own* routes are ultimately driven by a real browser request forwarded through core. Tracker never renders anything a browser sees directly (see next row) — it's pure backend-to-backend RPC with an already-authorized caller, same shape `domain::issue::create(ctx, resolved, title, body, &me.username)` already has today (`me.username` is already just a plain string argument). |
| Rendering | Stays in `gitquarry-webui`. Tracker is purely a JSON data + domain-logic API; it never produces HTML. `webui`'s existing `maud` render functions (`webui/repo/{issues,board,milestones}`) barely change — they already just read plain struct fields, now populated from a deserialized wire DTO instead of a direct storage read. | Avoids a second rendering/CSS/theme system the way `gitquarry-federation`'s remote-peer-browsing proxy has to have (that case is *literally* rendering another instance's own page) — this is the same instance's own feature, it should keep one visual system, not two. |
| Wire types | New `gitquarry-wire::tracker` module: read DTOs (`IssueSummary`, `BoardStateDto`, `MilestoneSummaryDto`, ...) and write DTOs (`CreateIssueRequest`, `EditIssueRequest`, `TransitionIssueRequest`, ...) — minimal, only what actually crosses the `webui ↔ tracker` boundary. | Same "only types genuinely crossing 2+ boundaries" rule `gitquarry-wire`'s own doc comment already states; matches how `gitquarry-wire::pipeline` was scoped for the CI SDK split. |
| `closing_issue_numbers` | Reimplemented directly inside `gitquarry-tracker` (a small, pure text-parsing function — no I/O, a handful of lines) rather than shared. | Same "cheap to duplicate a few lines, not worth a shared crate" reasoning `gitquarry-graph-validate`'s design explicitly rejected for the *DFS cycle check* (non-trivial enough to justify a crate) — `closing_issue_numbers` is far simpler than that DFS and doesn't clear the same bar. |
| Error message catalog | Tracker gets its own small `i18n` module (same `msg!`-macro shape core's `i18n` already uses, En/Es), covering only the dozen or so strings tracker's domain layer actually emits today (`unknown_label`, `unknown_assignee`, `issue_not_found`, ...) — copied once, not imported from core. | Depending on `gitquarry-core`'s whole `i18n` module just for a dozen strings would reintroduce exactly the dependency this split exists to sever; duplicating a small, stable message list is cheap and matches the `closing_issue_numbers` reasoning above. |
| Events (tracker → core) | Tracker's own domain events (issue opened/closed/reopened) get forwarded to core via a new inbound `POST /_internal/tracker/event`, which core's own `EventBus` re-emits — core's bus stays the *single* source of truth for "one event source, many consumers" (webhooks, future automation), exactly the principle the Phase 0 of `docs/ci-cd-concept.md` (on `feature/cicd`) states for push events. | Keeps the "one event bus" invariant intact across the split instead of tracker growing its own parallel event source that webhooks/automation would then have to special-case. |
| Events (core → tracker) | Core's MR-merge code path gains a call through `AppContext.tracker` (if configured), POSTing `{repo_uid, mr_number, title, description}` to tracker's loopback (only when the merge closes issues; see Status) — tracker's issue-auto-close logic still fires, just via a pushed notification instead of an in-process bus subscription. | Same shape as `gitquarry-ci`'s own (currently unused) core→ci trigger-push leg — the split is what finally gives that shape a real second user. |
| `tracker-concept.md` Phase 4 interaction | Its "automation" phase still works exactly as designed (fixed trigger/action pairs), but its *mechanism* updates from "register directly on `ctx.events`" to "receive events forwarded over the loopback push above" once implemented after this split lands. Not rewritten here — just flagged as the one adjustment Phase 4's implementer needs to make. | Keeps this doc scoped to the split itself, per the explicit choice not to revisit `tracker-concept.md`'s own content. |

## Structure once split

```
crates/gitquarry-tracker/
├── Cargo.toml            (drops gitquarry-core dependency entirely; gains gitquarry-wire)
├── src/
│   ├── main.rs
│   ├── config.rs         (Config: bucket backend, passphrase, listen, core_internal_url, internal_token)
│   ├── state.rs          (TrackerState: backend, cipher, core: CoreClient — mirrors gitquarry-ci::state)
│   ├── core_client.rs     (repo_labels, workflow_states, issue_fields, user_exists, mr_summary, push_event — mirrors gitquarry-ci/federation's own)
│   ├── i18n.rs            (tracker's own small En/Es message catalog)
│   ├── web/mod.rs         (loopback routes: issues/board/milestones CRUD + the /_internal/tracker/event push-out and merge-request-merged push-in)
│   ├── domain/{issue/,board.rs,milestone.rs}   (issue/ is a directory module: mod.rs, relations.rs, mentions.rs; backend/cipher-direct + core_client-backed)
│   └── storage/{issues,board,milestones,thread}.rs (unchanged storage shape, local REPOS_PREFIX const)

crates/gitquarry-wire/src/tracker.rs   (new: IssueSummary/BoardStateDto/MilestoneSummaryDto + request DTOs)

crates/gitquarry-core/src/
├── app.rs                (new AppContext.tracker: Option<TrackerLink>, mirrors FederationLink/CiLink)
├── config/mod.rs          (new TrackerSection)
└── tracker_api.rs         (new: /_internal/repos/{labels,workflow-states,issue-fields}, /_internal/users/exists,
                             /_internal/tracker/{merge-request,event})

crates/gitquarry-webui/src/webui/repo/{issues,board,milestones}/
└── handlers.rs            (gitquarry_tracker::domain::* calls replaced by ctx.tracker HTTP calls;
                             render functions (the html! {} bodies) untouched)
```

## Implementation

### Phase 1 — `gitquarry-tracker` skeleton (binary)

- New crate becomes bin+lib, mirroring `gitquarry-ci`'s exact shape: `main.rs`/`config.rs`/`state.rs`/`core_client.rs`/`web/mod.rs`, guarded loopback server, `internal_token`-checked.
- Own `s3db` bootstrap against the same bucket as core, using the new local `REPOS_PREFIX` const.
- `core_client.rs`: `repo_labels(uid)`, `user_exists(username)`, `mr_summary(uid, number)` (later also `workflow_states`, `issue_fields`, `push_event`).
- Core side: `config::TrackerSection` (mirrors `CiSection`/`FederationSection`), `AppContext.tracker: Option<TrackerLink>`, wired the same way `federation`/`ci` already are in `app.rs`.

### Phase 2 — new/reused core `/_internal/*` endpoints

- `GET /_internal/repos/labels?uid=` → `RepoConfig.labels` (new; `RepoSummary` deliberately not extended with this — federation's public listing doesn't need it).
- `GET /_internal/users/exists?username=&uid=` → `{ "exists": bool }` (with `uid`, true only for an account holding a grant on that repo, so an unknown account and one with no grant answer alike; `access::holds_repo_grant`).
- `GET /_internal/users/account?username=` → `{ "account": { "uid", "created_at" } | null }`: the account that has the name now, for `IssueMeta.readers`. `created_at` is absent for an account from before `User.created_at`.
- `GET /_internal/tracker/merge-request?uid=&number=` → new, uid-keyed and not visibility-filtered (an internal trusted caller); returns the merge request's metadata, input for both the auto-close text parse and the board MR-card existence check. (An earlier draft reused a `/_internal/pull-requests?repo=&number=` route; the tree has none.)
- `POST /_internal/tracker/event`: tracker's own outbound event push, re-emitted onto core's `EventBus`.
- `POST /_internal/tracker/notices`: whom a write on an issue concerns, confidential ones included, with who may read it. Core tells those who may and answers which, for tracker to subscribe the mentioned ones; that answer goes no further. Apart from `event`, whose consumers are the webhooks.
- Core's existing MR-merge code path (`domain/merge_request/mod.rs`) gains an `if let Some(tracker) = ctx.tracker` push to tracker's loopback, only when the merge closes issues.

### Phase 3 — `gitquarry-wire::tracker` DTOs

- Read shapes: `IssueSummary`, `BoardCardDto`/`CardRefDto`, `MilestoneSummaryDto` — same fields `IssueMeta`/`BoardCard`/`MilestoneMeta` already expose to `webui` today, just as a wire-crossing type instead of an in-process one.
- Write shapes: `CreateIssueRequest`/`EditIssueRequest`/`TransitionRequest`/board add-card/move-card/milestone create-edit requests — each carrying the already-decided `actor: String` field per the auth-model decision above.

### Phase 4 — move domain + storage logic into the tracker binary

- `domain/{issue,board,milestone}` and `storage/{issues,board,milestones}.rs` move largely as-is, with these substitutions at every call site:
  - `AppContext`/`ResolvedRepo` params → tracker's own `TrackerState` (direct `backend`/`cipher`, no core dependency).
  - `access::get_user(...)` (assignee-exists check) → `core_client.user_exists(username)`.
  - `target.remote.get_repo_config().await?.labels` (label validation) → `core_client.repo_labels(uid)`.
  - `gitquarry_core::i18n::shared::*` calls → tracker's own new `i18n.rs` catalog.
  - `gitquarry_core::domain::pull_request::get`/`closing_issue_numbers` → `core_client.mr_summary(...)` + the small reimplemented parser.
  - `gitquarry_core::events::emit`/`ctx.events.register` → the `POST /_internal/tracker/event` push-out / the PR-merge push-in handler.
- `web/mod.rs` gains the actual loopback routes: list/get/create/edit/transition/comment for issues, add/move/remove-card for the board, create/edit/close for milestones.

### Phase 5 — `gitquarry-webui` becomes a thin HTTP client of tracker

- `webui/repo/{issues,board,milestones}/handlers.rs`: every `gitquarry_tracker::domain::*` call replaced by a call through `ctx.tracker` using the Phase 3 DTOs — same shape `webui` already uses for `ctx.federation`/`ctx.ci`. Render functions (the `html! {}` bodies) stay untouched; they already only read plain struct fields.
- `webui/repo/merges/mod.rs`'s existing cross-read (pulling the milestone list into the merge request view's dropdown) becomes another `ctx.tracker` call alongside the others.
- The compile-time-optional posture stays: a minimal build can still compile `webui/repo/{issues,board,milestones}` out entirely via `feature = "tracker"`, which now also gates `AppContext.tracker`/`TrackerLink` — mirroring exactly how the `federation`/`ci` features already gate their own `AppContext` fields. The existing `gitquarry-core/tracker` feature (today apparently a near-no-op passthrough, per the coupling inventory — core has no tracker-specific code of its own beyond what the split removes) gets re-examined during implementation for whether it still does anything at all.

### Phase 6 — migration / operational

- No in-process fallback is kept once this lands — same precedent `gitquarry-ci`/`gitquarry-federation` already set: once split, it's split. A deploy not wanting a fourth process simply doesn't configure `[tracker]` and loses the tab entirely.
- `deploy/docker-compose.yml` gains an optional `tracker` service block once the other split binaries (`ci`/`federation`/`artifacts`) have their own — none of the three do yet as of this doc, so there's no existing block to mirror; revisit this phase once one of them does.

## Explicitly out of scope

- Every `tracker-concept.md` feature phase (workflow states, sprints, hierarchy/dependencies, estimation, transition history, reporting, automation) — unaffected, still designed/built against whatever shape lands here, not revisited by this doc.
- Cross-repo/portfolio boards — `tracker-concept.md` already scopes this out explicitly; this doc doesn't reopen that call.
- Any change to `gitquarry-ci`/`gitquarry-federation`/`gitquarry-artifacts`'s own IPC shape — this doc only adds a fourth instance of the already-established pattern, no changes to the other three.

## Critical files (new/touched)

- `crates/gitquarry-tracker/{Cargo.toml,src/{main,config,state,core_client,i18n}.rs}` (rewritten: binary, no `gitquarry-core` dependency)
- `crates/gitquarry-tracker/src/{domain,storage}/{issue,board,milestone}*.rs` (touched: core-coupling substitutions per Phase 4)
- `crates/gitquarry-tracker/src/web/mod.rs` (new: loopback routes)
- `crates/gitquarry-wire/src/tracker.rs` (new: read/write DTOs)
- `crates/gitquarry-core/src/app.rs` (new `AppContext.tracker: Option<TrackerLink>`)
- `crates/gitquarry-core/src/config/mod.rs` (new `TrackerSection`)
- `crates/gitquarry-core/src/tracker_api.rs` (new `/_internal/repos/labels`, `/_internal/users/exists`, `/_internal/tracker/event`, plus the ones listed under Status)
- `crates/gitquarry-core/src/domain/merge_request/mod.rs` (MR-merge push-out call site)
- `crates/gitquarry-webui/src/webui/repo/{issues,board,milestones}/handlers.rs` (touched: HTTP calls replacing direct domain calls)
- `crates/gitquarry-webui/src/webui/repo/merges/mod.rs` (touched: milestone cross-read becomes a `ctx.tracker` call)

## Verification

- `cargo test` at each phase boundary — `gitquarry-tracker`'s own domain/storage tests move with it (now against a local `backend`/`cipher` fixture instead of a `gitquarry-core` `AppContext` one); `webui`'s existing tracker-page tests get a fake-tracker-loopback fixture, same pattern this session's `gitquarry-ci` work used (`tests/graph.rs`'s `fake_core` helper — a tiny `axum` stand-in bound to `127.0.0.1:0`).
- `cargo clippy --all` / `cargo fmt --check`, `unsafe_code = forbid` — no exception for the new crate shape.
- Manual: deploy with `[tracker]` unconfigured → confirm the tracker tab/nav entry disappears entirely, everything else (git, PRs, CI, artifacts) unaffected. Deploy with `[tracker]` configured → confirm issue create/edit/transition, board card move, milestone create, and PR-merge auto-close all still work end to end through the new loopback hop.
- Commit per phase, one logical change per commit — same criterion `docs/ci-cd-concept.md` and the SDK design doc (both on `feature/cicd`) already follow.
