# Tracker (issues + merge requests + board + milestones)

## Context

The webui's top-level "issues" tab was renamed **Tracker** — issues, pull
requests, board, and milestones already live one level down as
`project_subnav`'s four entries (`webui/page_chrome/`), and the group as a
whole is one "project management" concern, not four unrelated sections. This
doc plans closing the gap between that group and Jira/Azure Boards-level
project management, without adopting either's full complexity.

Two structural gaps block everything else:

1. **`IssueMeta.status` is a fixed `Open`/`Closed` enum.** There is no
   per-repo custom workflow (`To Do`/`In Progress`/`Review`/`Done`), so a
   board column can never represent a real status.
2. **The board is a shadow list, not a view.** `webui/repo/board/handlers.rs`
   moves a `BoardCard` between columns without ever touching the issue it
   points at — dragging a card to "Done" doesn't close the issue. Any
   sprint/backlog/automation work built on top of the board today would be
   built on top of state that silently disagrees with the issue itself.

Everything below is sequenced so Phase 0 fixes both before anything else
(sprints, dependencies, automation) is built on top of them.

## Status

Written as a plan; this section is what the tree implements now. Tracker code
lives in `crates/gitquarry-tracker` (its own binary, see
`docs/tracker-binary-split-concept.md`), the DTOs in `crates/gitquarry-wire/src/tracker.rs`,
the per-repo settings that tracker reads in `gitquarry-core`. The phase sections
below keep the original design text; each one opens with its own status line.

Built:

- **Phase 0** (workflow states), **Phase 1 partly** (bound board columns and the
  advisory WIP limit; no sprints, backlog or swimlanes), **Phase 2** (parent,
  dependencies, estimate), plus two things the plan never had: per-repo issue
  priorities and kinds, and `!N` merge request mentions.
- From Phase 5: bulk close/reopen (`/_issues/bulk`, `/_milestones/bulk`, at most
  `MAX_BULK_ITEMS = 100` rows), bulk label add/remove, assignee and milestone
  on issues, and a single `ISSUE_TEMPLATE.md`.
- The issue list filters by status, text, priority, kind, label, assignee,
  milestone and author (`none` where it applies), sorts newest, oldest,
  recently updated or by priority, and shows 25 issues a page with the total.

Not built (nothing in the tree, checked by grep for the names below):

- **Phase 3**: transition history (`IssueTransition` ring on `IssueMeta`),
  `counts_by_state`, burndown/cumulative-flow reports, saved filters. (The
  `IssueTransition` struct in `domain/board.rs` is unrelated: it reports the
  state change a card move caused, so webui can audit it.)
- **Phase 4**: automation (`AutomationRule`, the `RepoEvent` consumer). Tracker
  already forwards `IssueOpened`/`IssueClosed`/`IssueReopened` to core's bus
  (`POST /_internal/tracker/event`), so the source side exists; no tracker rule
  consumes it.
- **Phase 1 leftovers**: `MilestoneMeta.start_date`/`is_sprint`, the backlog view,
  swimlanes.
- **Phase 5 leftovers**: `.gitquarry/ISSUE_TEMPLATE/*.md`,
  multiple boards per repo, `board_managers`.
- Open board task: cross-repo references (#358).

## Design decisions (settled, not open)

| Question | Decision | Why |
|---|---|---|
| Workflow states | New `RepoConfig.workflow_states: Vec<WorkflowState> { id, name, terminal: bool }`, embedded directly in `RepoConfig` (`gitquarry-core/src/storage/entities.rs`; the `WorkflowState` type itself lives in `gitquarry-wire`, tracker reads the effective list over `GET /_internal/repos/workflow-states`) — same pattern `labels: Vec<Label>` already uses, not a new `s3db` entity. | A small, bounded, repo-scoped list with no independent lifecycle of its own — exactly the shape `Label` already established; a dedicated collection would be the wrong tool per `CLAUDE.md`'s own `s3db` guidance. |
| Issue status | `IssueMeta` gains `state: String`, a state id validated against the repo's workflow when written. `status: IssueStatus` was *not* turned into a string: it stays stored, kept in step with `state` by `IssueMeta::set_state` so an older tracker build still reads a correct open/closed, and `IssueMeta::status(&states)` derives it from the current state's `terminal` flag. An issue stored before `state` existed has it empty and `IssueMeta::state_id()` maps its old `status` onto the default pair; a state id the workflow no longer has reads as open. | Every existing consumer of open/closed (milestone `open_issues`/`closed_issues` counters, search filters, PR `closes #N` auto-close) keeps reading a boolean — they don't need to learn the full per-repo state set, only Phase 0's transition code does. |
| `domain::issue::close`/`reopen` | `transition(state, target, number, to_state, locale)` is added next to them, validated against the repo's configured states (an unknown state, or the state the issue is already in, is rejected; no state graph/edges in v1 — any state to any state is allowed, same "keep it simple until someone needs more" posture the rest of the domain layer follows). `close`/`reopen` stay, as thin callers that move an open issue to the repo's first terminal state / a closed one to its first non-terminal state, and still refuse an issue already in the status they would produce. | Existing callers (webui issue-detail close/reopen buttons, PR merge auto-close) don't need to change signature at the call site, only what state id gets passed. |
| Board ↔ workflow binding | `BoardColumn` gains `bound_state: Option<String>`. Moving a card whose `CardRef` is `Issue(n)` into a bound column, or adding one there, calls `domain::issue::transition` inside tracker's `domain::board` (`follow_bound_state`) before the board write; an unbound column, a bound state the workflow no longer has, or a `MergeRequest`/`Note` card behaves exactly as today. The webui layer records an `issue.transition` audit entry next to `board.move_card` when a move did transition the issue. Binding is checked against the workflow when set (`set_column_settings`). The two writes are two objects, so they are not atomic: a refused transition leaves the card where it was, a lost board CAS after a successful transition leaves the issue moved and the card not. | Makes the board a *view* over real issue state instead of a second, driftable copy of it — the core fix Phase 0 exists for. Opt-in per column (not forced) because a board is also used today for pure planning columns that don't map to a status. Drift is shown, not repaired: when an issue changes state elsewhere (its own page, a merge) its card stays in its column and the board view marks it with an "issue is in: <state>" warning badge; nothing moves cards on its own. Per-column `wip_limit` (1 to 999) is advisory: an over-limit column gets a danger badge and still accepts cards. |
| Sprint (not built) | No new entity. `MilestoneMeta` gains `start_date: String` (same free-text tolerance `due_date` already has) and `is_sprint: bool`. | A milestone is already "a bucket of issues with a due date and open/closed counters" — exactly what a sprint is. A parallel `Sprint` entity would need its own numbering counter and its own field on every `IssueMeta`, duplicating what `milestone: Option<u64>` already does. |
| Epic / hierarchy | `IssueMeta` gains `parent: Option<u64>` (an issue number in the same repo), stored on the child only; children are found through the issue index (below), or by scanning issues for it when the index can't answer, and the parent chain is walked to at most 32 levels because two concurrent edits can each pass the cycle check and close a loop. An "epic" is just an issue with children pointing at it — no separate `IssueType` enum in v1. | Mirrors how `milestone: Option<u64>` already resolves by number (`domain::milestone::get_milestone`); avoids a second hierarchy concept (issue type *and* parent link) when one field covers it. |
| Dependencies | `IssueMeta` gains `blocks: Vec<u64>` / `blocked_by: Vec<u64>` (up to 50 each), kept symmetric by writing the other issue's side too (`domain::issue::relations::edit_relations`, its own route `POST /_internal/issues/{number}/relations`, not part of `edit`). The mirror is a second write, so after a crash between the two the pair can disagree: readers take the union of both sides rather than trusting either. Self-references, duplicates and a number listed in both lists are refused. | Closes the gap `feature-compare.md` flags — today the only cross-issue relationship is the PR `closes #N` keyword at merge time. |
| Estimation | `IssueMeta` gains `estimate: Option<u32>` — unitless story points, not hours, at most 1000. | Deliberately *not* time: that is `time_estimate`, in minutes, next to the time logged on the issue. Points are enough to drive velocity/burndown in Phase 3. |
| Priority and kind (added after the plan) | `IssueMeta.priority`/`kind: Option<String>`, ids from per-repo `RepoConfig.issue_priorities`/`issue_kinds` (`IssueChoice { id, name, level }`, defaults in `gitquarry-wire`; list order is priority order, first highest). Checked against the effective lists when written, unless the issue already holds that id; an id dropped later reads bare and sorts as unset. A priority or kind some issue holds can't be dropped from the settings. A kind may have a `level` (1 the highest): a child's must be deeper than its parent's, checked only when a parent or a kind changes, so what is stored already stays and the issue page warns about it. Defaults: `epic` 1, `feature` 2, `task`/`issue`/`bug` 3, `subtask` 4; a list saved without levels has no rule. | Same shape as workflow states: ids stored on the issue, names free to rename, core owns the list and asks tracker which ids are in use. |
| `#N` vs `!N` | In an issue body `#N` mentions issue N and `!N` mentions merge request N; neither is a mention of the other kind. "Mentioned in" lists come from the issue index (newest 100 mentioning issues, then partial) or, when it can't answer, from a scan of issue bodies (newest 500 issues, then partial). Comments are never read for mentions, and a body counts its first 100 distinct numbers per sigil, on both paths. | One scanner, `gitquarry_wire::mentions`, shared with the markdown linker. |
| `@user` | On an issue (body, comments and their preview) `@name` links to `/_profile/<name>`, whether or not an account has that name: the link must not tell which names are taken. Names of letters, digits, `_`, `-` and `.` can be mentioned; a text counts its first 20 distinct ones. Merge requests, milestones and READMEs leave it as text. Whoever a text newly mentions is told of it (next row). | `gitquarry_wire::mentions::scan_user_mentions`. |
| Who is told of an issue (#1254) | Whoever a body or a comment newly mentions, whoever is newly assigned, whoever a question is put or passed on to, who asked it once it is answered (#1548), and on a new comment the author, the assignees and the subscribers; never the one who did it. Mentioning somebody who may read the issue, or commenting, subscribes them: `repos/<uid>/issues/<n>/subscribers.json`, at most 200 accounts by uid. An account may also subscribe or mute the issue itself, from its page, the API or `gq` (#1265): a mute, in the same object and at most 1000, leaves out the comments and nothing else, and taking part undoes neither. Core keeps one inbox per account, `.conf/inbox/<account uid>.json`: one notice per issue with ids, reason and date and no text, at most 200, dropping the read ones first. Who may read the issue is checked when the notice is stored and again when the inbox is listed or counted, so a notice goes with the access and comes back with it. A mention gives no access. | `domain::issue::{notices, subscription}` in tracker, `domain::inbox` in core. It runs after the write is answered, and nothing of it is answered: neither the answer nor how long it took tells whether a name has an account or may read the issue. A failure loses the notice, never the write. `/_notifications`, `GET /_api/v1/notifications` and `gq notifications` show the inbox, the last two narrowed to what the token may read. Every page counts what is unread for whoever is signed in: of the newest 30 alone, ten at a time and up to 9, so it costs one call to tracker for each repo among the ten newest, and a page waits a second for it at most. |
| Merge request mentions an issue | Creating or editing a merge request (web, API or federation) whose title or description newly mentions `#N` records a `referenced_by_merge_request` event on issue N, once per merge request. Core pushes it to `POST /_internal/tracker/merge-request-referenced` in the background, so with the tracker down the mention is lost, never the merge request. Merge requests imported by an external mirror record none: their numbers are the other forge's. The API timeline leaves the event out for a token that can't read the repo's merge requests. | `domain::merge_request::tracker_push`. |
| Issue index (added after the plan, #359) | A derived per-repo index of reverse links, described under "Issue index" below; `IssueMeta` stays the truth and every reader falls back to the scan when the index can't vouch for its answer. | An issue page and a relations save used to read every issue of the repo; with the index they read the issue, its entry and the issues it names. |
| Transition history (not built) | New `IssueTransition { at, from_state, to_state, by }`, appended to a bounded ring on `IssueMeta` (cap 50, oldest evicted — same shape `WebhookDelivery` already uses). | The one thing Phase 3's burndown/cycle-time charts need that nothing today records: *when* an issue moved between states, not just its current one. |
| Automation (not built) | New consumer of the internal `RepoEvent` bus `docs/webhooks-concept.md` Phase 1 already designs (`events::emit`), not a new event source. Rules v1: fixed trigger/action pairs (`pull_request.merged → transition issue to <state>`, `label added → move card to <column>`), not a generic rule DSL. | One event bus, three consumers (webhooks, CI, tracker automation) — building a second emission point here would repeat exactly the mistake that doc's Phase 1 comment already calls out. A fixed pair list ships something useful without a rule-engine design pass nobody's asked for yet. |
| Reporting (not built) | Computed from `IssueTransition` history + per-state counts (`MilestoneMeta.open_issues`/`closed_issues` generalized to per-state) on read. No separate analytics store/materialized view in v1. | Same "best-effort counter, self-heals" tolerance the codebase already applies to `open_issues`/`pack_bytes`/`fork_count` — a dashboard that's occasionally one issue stale is an acceptable trade against standing up a new storage concern. |

## Implementation

### Phase 0 — workflow states + status model rework (blocking) — built

- `gitquarry-wire/src/tracker.rs`: `WorkflowState { id, name, terminal }`, `default_workflow_states()` (`open` non-terminal, `closed` terminal; `OPEN_STATE_ID`/`CLOSED_STATE_ID`). `gitquarry-core/src/storage/entities.rs`: `RepoConfig.workflow_states`, empty until a repo edits its workflow, read through `effective_workflow_states()`, so an un-migrated repo behaves exactly as before.
- `gitquarry-tracker/src/storage/issues.rs`: `IssueMeta.state` added, `IssueStatus` kept and kept in sync (see the design table); `IssueMeta::state_id`/`is_open`/`status`/`set_state`.
- `gitquarry-tracker/src/domain/issue/mod.rs`: `transition`, with `close`/`reopen` as wrappers; `state_ids_in_use`.
- Migration: no `#[serde(alias)]` and no rewrite. A stored issue with an empty `state` is read through its `status`; every write sets `state`. No bulk migration command.
- Internal routes this added: core serves `GET /_internal/repos/workflow-states?uid=` (`gitquarry-core/src/tracker_api.rs`); tracker serves `POST /_internal/issues/{number}/transition` and `GET /_internal/issues/state-ids` (the ids some issue is in).
- Repo settings: a "workflow" page (`webui/repo_settings/workflow.rs`, logic in `gitquarry-core/src/domain/workflow.rs`) edited as text, one `id | name` or `id | name | terminal` line per state, in display order, at most 32, at least one terminal and one non-terminal. Add, rename and reorder are free; a state some issue is in can be neither dropped nor switched between terminal and non-terminal (checked with `state-ids`; without a tracker every current state counts as in use).

### Phase 1 — board becomes a real view + sprint/backlog — board half built, sprint/backlog not

Built:

- `gitquarry-tracker/src/storage/board.rs`: `BoardColumn.bound_state: Option<String>` and `wip_limit: Option<u32>`, both omitted from the stored JSON when `None`, so a board stored before them loads unchanged.
- The bound-column transition runs in `gitquarry-tracker/src/domain/board.rs` (`follow_bound_state`, from `move_card_to_column` and `add_card`), not in the webui handler: `webui/repo/board/handlers.rs` only forwards the move and writes the audit entries.
- `set_column_settings` (`POST /_internal/board/columns/{column_index}/settings`, webui `/_board/column_settings`) replaces both settings; the board view shows the bound state, the card count against the limit, and the drift badge described in the design table.
- A board never stored shows "To do", "In progress", "To review" (bound to `open`) and "Done" (bound to `closed`); it is stored on the first change, and a stored board is shown as it is, even with no columns.
- Columns can be added, renamed, reordered (left/right) and removed when empty; the same issue or merge request can be on a board once (a duplicate is refused, notes are not compared; boards that already hold duplicates still load).

Not built:

- `storage/milestones.rs`: `MilestoneMeta.start_date`, `is_sprint`.
- The backlog view and swimlanes.

### Phase 2 — hierarchy, dependencies, estimation — built

- `gitquarry-tracker/src/storage/issues.rs`: `parent`, `blocks`, `blocked_by`, `estimate`, skipped when empty so an issue that never used them is stored as before (a tracker build older than these fields reads such an issue but drops them when it rewrites it).
- `gitquarry-tracker/src/domain/issue/relations.rs`: `edit_relations` (route `POST /_internal/issues/{number}/relations`, webui `/_issues/relations`) validates that parent and dependency numbers are real issues of the same repo, refuses a parent cycle, and writes the mirror side of `blocks`/`blocked_by` (see the design table for the crash window and union-on-read). `relations` (`GET` on the same path) returns ancestors, children (at most 100, then partial) and both dependency lists.
- Issue page: parent breadcrumb, child list, blocked-by banner naming the blockers still open, estimate.
- `gitquarry-tracker/src/domain/issue/mentions.rs`: incoming `#N` mentions of an issue and `!N` mentions of a merge request (`GET /_internal/merge-requests/{number}/mentions`), shown on the issue and merge request pages.
- `gitquarry-tracker/src/storage/issue_index.rs`, `src/domain/issue/index.rs`: the issue index (see "Issue index" below); `relations`, `edit_relations` and `merge_request_mentions` read through it.
- Priority and kind: `edit` validates them against `RepoConfig.issue_priorities`/`issue_kinds` (core serves `GET /_internal/repos/issue-fields?uid=`; tracker serves `GET /_internal/issues/field-ids`, the ids some issue holds, for core's settings check). The issue list filters and sorts by them. `domain::issue::levels` holds a new parent or kind to the kinds' levels.
- Reopening or closing through a transition pushes `IssueClosed` (entering a terminal state) or `IssueReopened` (leaving one) to core only when the move crosses the open/closed line; core re-emits them as `IssueAction::Closed`/`Reopened`.

### Phase 3 — transition history + reporting (not built)

- `storage/issues.rs`: `IssueMeta.transitions: Vec<IssueTransition>` (capped ring), appended inside `domain::issue::transition`.
- `MilestoneMeta`: generalize `open_issues`/`closed_issues` to `counts_by_state: BTreeMap<String, u32>`, maintained the same incremental way the two existing counters already are.
- New sprint/milestone report view: burndown (remaining `estimate` sum over time, derived from transition timestamps crossing into a terminal state), simple cumulative-flow (count per state per day, computed from transition history on read — no background aggregation job in v1).
- Saved filters: a `SavedFilter { name, query }` list on the repo (embedded, `RepoConfig`-adjacent, same reasoning as `workflow_states`), `query` a small structured filter (status/assignee/label/milestone AND-only) — not a full JQL-style parser.

### Phase 4 — automation (not built)

- New automation consumer against core's `RepoEvent` bus (`docs/webhooks-concept.md` Phase 1). Since the binary split tracker is a separate process, so the consumer receives events forwarded over loopback rather than registering on `ctx.events` (`docs/tracker-binary-split-concept.md`).
- Fixed rule set v1: `AutomationRule { trigger: PrMerged | LabelAdded(String) | IssueTransitioned(String), action: TransitionIssue(String) | MoveCardToColumn(usize) }`, stored per repo (embedded list, same shape as `SavedFilter`).
- Settings UI: add/remove rules from the fixed trigger/action pairs above (dropdowns, not free text) — a v2 generic rule builder is explicitly deferred, see below.

### Phase 5 — bulk actions, templates, multi-board, per-board permissions (bulk actions and one issue template built)

- Bulk issue actions (multi-select on the issues list → close/reopen/label/assign N at once). Built: close/reopen for issues, milestones and merge requests; for issues also add/remove a label, set the assignee and set the milestone. Each field change is its own tracker call (`POST /_internal/issues/{number}/change`, `domain::issue::change`) that reads and writes the issue under one CAS, so it never overwrites a concurrent edit of another field; at most 8 issues are changed at once, an issue tracker refuses (closed milestone, unknown label, or an assignee with no grant on the repo) fails alone, and the list reports which issues weren't changed and why.
- Issue templates (`.gitquarry/ISSUE_TEMPLATE/*.md`, same discovery idea the PR-template gap already names in `feature-compare.md`). Built: the new-issue form lists the `.md` blobs of that directory on the default branch (`webui/repo/issues/templates.rs`) and `?view=new_issue&template=<id>` prefills the body from the one whose file stem is `<id>`, plus the title when the front matter has `title:`. The root `ISSUE_TEMPLATE.md` (`read_repo_template`) still prefills when no template is chosen.
  - Format: optional front matter between two `---` lines with only `name:`, `about:` and `title:` (one line each, optional quotes, capped at 80/200/120 characters; other keys are ignored), then the body. No YAML parsing. Without `name:` the file stem is the label.
  - Limits: ids match `[A-Za-z0-9._-]`, start alphanumeric, at most 64 characters, and must equal a listed file (no path is ever built from the query); only regular blobs up to 64 KiB, at most 20 templates; a repo with no default branch or no directory shows the form unchanged.
- Multiple named boards per repo (today one board per repo: `Board` is one object under `repos/<uid>/board`) (`Board` keyed by name instead of the current single implicit board) with independent column sets.
- Per-board manage permission (today board management is flat `Developer+` repo-wide) — a `board_managers: Vec<String>` override list, same shape `RepoConfig`'s other override lists already use.

### Subtasks and related issues

The issue page lists the direct children with their progress (closed of all,
and points when one has an estimate), and offers whoever can edit it two forms:
file a child (`/_issues/subtasks`, only with the kinds that may hang there) and
hang an existing issue (`/_issues/subtasks/add`, which writes the child and so
needs its edit permission too). Closing an issue with open children warns and
goes ahead; a parent is never closed or reopened by its children.

"Related to" has no effect on either issue. It is not in `IssueMeta`: each link
is one object, `repos/<uid>/issue-links/related/<a>-<b>` with the lower number
first, so making one is a single write and a view costs one listing of names.
At most 50 per issue. Below `Developer` both issues must be the actor's own and
unlocked. Both histories record it. The links are people's data: backups carry
them, and a fork doesn't take them.

### Merge requests linked to issues

A merge request can be linked to any number of issues, and an issue to any
number of merge requests, at most 50 on either side. Each link says whether
merging closes the issue:

| The merge request | The merge closes the issue |
|---|---|
| says `closes #N`, no link | yes |
| is linked, "close on merge" ticked | yes |
| is linked, unticked, even if it says `closes #N` | no |
| only mentions `#N` | no |
| any of these, into a branch outside `close_issues_on` | no |

A new link is ticked unless the issue's kind is of level 1 or 2 (an epic or a
feature) and the text doesn't close it. Its author or a `Developer` edits the
links on the merge request's page (`/_merges/issues/<repo>`), the API or `gq`,
until it is merged; core checks that, since it holds the merge request. Closing
it without merging closes nothing. An issue that is blocked or has open
children closes all the same, after a notice on the page. The merge never waits
for the tracker: if it is down then, nothing closes, as with `closes #N`.

Each link is one object, `repos/<uid>/issue-links/merge/<mr>-<issue>`, that
backups carry and forks don't take. A link that doesn't decrypt makes the merge
close nothing, rather than an issue somebody chose to keep open; one that
decrypts but can't be parsed only keeps its own issue open.

The release that brings the links both reads and writes them, which rule 1 of
[release-compat.md](release-compat.md) advises against. An older release
neither shows nor touches them, so going back loses none, but **a merge made
with the older release closes by `closes #N` alone**: it closes an issue that
was unticked and leaves open one that was only linked. Its tracker shows the
two events of the links as unknown changes.

### Issue index

Derived, never authoritative: `IssueMeta` is the truth, and the index only
answers when it can vouch for the answer. Everything lives under
`repos/<uid>/issue-index/`, sealed like every object, written with a plain CAS
`put` (no history), holding issue and merge request numbers only:

- `issues/<N>`: `IssueLinks` — `own` (what issue N itself says: parent,
  blocks, blocked_by, the `#` and `!` numbers its body mentions) and the
  reverse sets `children`, `listed_in_blocks`, `listed_in_blocked_by`,
  `mentioned_by`. An entry can exist for a number no issue has yet (a body
  mentions it first); an issue that names nothing needs no entry.
- `merge-requests/<N>`: `MergeRequestLinks.mentioned_by` (issues whose body
  mentions `!N`).
- `state/`: `built-v1` once a full rebuild finished, and one
  `pending-<millis>-<random>` marker per write in flight. A reader lists this
  prefix once per view; its size doesn't follow the number of issues.
  `gitquarry restore` leaves one for each repo whose issues it writes and never
  takes it out, so views scan until it is ten minutes old and then rebuild.
- `marked/<N>`: not part of the index. Issue N may have been made confidential
  after being public; it is never removed, and the index neither reads nor
  rebuilds it (`storage/issue_marks.rs`).

Writes: `create`, `edit` (only when the body's mentions change) and
`edit_relations` put a pending marker, write the issue, then reconcile each
issue they changed (the edited one and every issue whose mirror list was
rewritten): read the issue, diff its facts against `own`, add or remove it in
every entry the old or new facts name (each under `Collection::update`'s CAS
loop), CAS-write `own`, re-read the issue and repeat if it changed meanwhile.
The marker comes out only once every reconcile converged. A failed or
abandoned upkeep never fails the write.

Reads (`relations`, `edit_relations`, `merge_request_mentions`): trusted only
if `built-v1` is there and no marker is; then the issue's `own` must equal its
current facts, and every issue the entry names must still point back (and
read). Then a view reads the issue, its entry, the issues the entry names
(children capped at 100, mentions at 100, dependencies at 50 per side by the
edit caps) and the parent chain (at most 32) — the same count whatever the
size of the repo. Anything else falls back to the full scan for that view.

Self-healing: a reader that finds the index unbuilt, a marker older than ten
minutes, an `own` that disagrees with its issue, or a named issue that no
longer points back starts a background rebuild (one per repo per process; a
failed one is not retried for a minute). The rebuild un-marks `built`, scans,
rewrites every entry and drops the ones no longer implied, scans again, and
marks the index built (removing markers older than ten minutes at its start)
only if no issue's facts changed between the two scans; otherwise it leaves
the index unbuilt for the next view to retry.

Failure modes:

- A repo with no index (any repo from before it, or after a failed rebuild)
  answers every view by scan until the first rebuild finishes. Old repos need
  no migration.
- A crash between an issue write and its index update leaves the marker; views
  scan until the marker is ten minutes old and then rebuild.
- A write from a tracker build without the index (a rollback) leaves no marker.
  Views of the issue it changed notice, since `own` disagrees, and so does any
  view whose entry names an issue that no longer points back; but a link that
  build *added* to some other issue is missed in that issue's lists until one
  of those views triggers a rebuild. After rolling back and forward again,
  viewing the issues edited in between heals the index.
- A write whose issue put stalls for more than ten minutes and then lands after
  a rebuild already removed its marker can leave a stale entry with no marker;
  the checks above still catch it whenever a view reads the issues involved.
- The index never makes a view fail: an error reading it is logged and the
  view scans.
- An entry, or the marker naming the issues a partly built index leaves out,
  that decrypts but doesn't parse starts a rebuild, which replaces it. An error
  of the bucket starts none.
- One that doesn't decrypt is logged as an error and never deleted nor written
  over. Behind an entry, only the views that need it scan; behind a build
  marker, the whole index stays out of use until someone deals with the object.

## Explicitly out of scope

- **Timers and hours-vs-estimate burn** — time is logged by hand, as minutes on a day, and compared with the time estimate of the issue or the milestone; `estimate` (Phase 2) is points-only on purpose.
- **Cross-repo/org portfolio boards** — needs a cross-repo aggregation layer of its own; no current use case scoped.
- **Generic custom fields** (Jira's arbitrary field-configuration schemes) — `parent`/`blocks`/`estimate` cover the common case without a schema engine nobody's asked for.
- **Per-issue-type workflow schemes** — v1 is one workflow per repo, not "bugs use workflow A, stories use workflow B" (Jira's workflow scheme). Revisit only if a real repo hits the limitation.
- **Free-text/generic automation rule DSL** — Phase 4 ships a fixed trigger/action pair list; a full rule builder is a separate, larger design pass.

## Critical files (new/touched)

Built:

- `crates/gitquarry-wire/src/tracker.rs` (`WorkflowState`, `IssueChoice`, `IssueSummary`, relation/board/transition DTOs, `TrackerEventKind`)
- `crates/gitquarry-core/src/storage/entities.rs` (`RepoConfig.workflow_states`, `issue_priorities`, `issue_kinds`)
- `crates/gitquarry-core/src/domain/workflow.rs`, `domain/issue_fields.rs` (settings-side validation, in-use guards)
- `crates/gitquarry-core/src/tracker_api.rs` (what tracker asks core: labels, workflow states, issue fields, user exists, merge request lookup, event intake)
- `crates/gitquarry-tracker/src/storage/{issues,issue_index,board,milestones}.rs` (`IssueMeta`, the issue index, `BoardColumn.bound_state`/`wip_limit`)
- `crates/gitquarry-tracker/src/domain/issue/{mod,index,mentions}.rs`, `relations/{mod,view}.rs` (`transition`, index upkeep, mentions, relations)
- `crates/gitquarry-tracker/src/domain/board.rs` (`follow_bound_state`, column settings, rename, reorder, duplicate check)
- `crates/gitquarry-tracker/src/web/mod.rs` (the loopback routes)
- `crates/gitquarry-webui/src/webui/repo/board/{mod,handlers}.rs` (board view and forms, audit entries), `repo/issues/` (issue page, relations, bulk), `repo_settings/{workflow,issue_fields}.rs`, `tracker_client.rs`

Still to come (names are the plan's):

- `MilestoneMeta` fields and report view under `crates/gitquarry-webui/src/webui/repo/milestones/`; `counts_by_state` in `crates/gitquarry-tracker/src/domain/milestone.rs`
- the transition ring in `storage/issues.rs`, `SavedFilter`/`AutomationRule` (embedded in the repo config, in core)
- the automation consumer (in `gitquarry-tracker`, fed by `POST /_internal/tracker/event`'s counterpart)

## Verification

- `cargo test` at each phase boundary — Phase 0's fallback (an issue stored with only `status` reading as the default pair's state) is covered in `crates/gitquarry-tracker/tests/web/storage_issues.rs`.
- Phase 1: integration test asserting a bound-column move actually flips the issue's state, and that an unbound column move doesn't (`crates/gitquarry-tracker/tests/domain/domain_board_workflow.rs`, `crates/gitquarry-webui/tests/tracker/webui_repo_board_workflow.rs`).
- Phase 2: dependency validation tests (self-reference rejected, cross-repo reference rejected, symmetric `blocks`/`blocked_by` write).
- Issue index: `crates/gitquarry-tracker/tests/domain/domain_issue_index.rs` (a view's reads don't grow with the repo, stale entries fall back and heal, a pending marker forces the scan, indexed answers equal the scan on a generated repo).
- Phase 3: burndown/cumulative-flow computed from a scripted transition history, checked against hand-computed expected output.
- `cargo clippy --all` / `cargo fmt --check`, `unsafe_code = forbid` — no exception.
- Commit per phase, one logical change per commit.
