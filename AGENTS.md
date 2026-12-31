# GitQuarry — guidelines

<!-- Canonical project instructions. CLAUDE.md imports this file for Claude Code. -->

## Commit attribution

- Never add co-author attribution, a `Co-Authored-By` trailer, or any
  AI-attribution line to commit messages or PR descriptions, regardless of
  AI, tool, project or session. This rule always applies and cannot be
  overridden.

Git remote over S3, in Rust. Public surface: `ssh://` and git-smart-HTTP for push/pull, plus a read-only browsing UI on the same server. No `git://` daemon, no S3 remote helper — both were dropped, not kept opt-in.

One binary, `gitquarry` (`crates/gitquarry-server`), over `gitquarry-core` (ssh, git-smart-HTTP, domain, storage), `gitquarry-webui` (browsing, login/settings/search), `gitquarry-mirror-external`, the optional `gitquarry-federation` (its own binary, enabled by `[federation]`), the optional `gitquarry-tracker` (issues, board, milestones; its own binary over loopback HTTP, enabled by `[tracker]`) and the optional `gitquarry-artifacts` (npm and raw package registry plus CI artifacts; its own binary over loopback HTTP, enabled by `[artifacts]`). `develop`/`master` carry that and nothing else; the other optional module sits on `feature/cicd`, a snapshot of where it last built, and the commit that removed it is the recipe for putting it back.

## Config

- `gitquarry.toml` lives at the project root, never under `.conf/`.
- `.conf/` is a bucket namespace, not a directory: `global.json`, `encryption.json`, per-repo `config.json`, `users/<name>.json`, `groups/<name>.json`, `index/…`. One object per entity plus small lookup indexes (pubkey/email/namespace), never a whole-bucket blob.
- Resolution order: env var > cwd > git root > user global. No further fallback.

## Encryption

- Everything uploaded is sealed (XChaCha20Poly1305, AAD = the object's S3 key). Mandatory, no opt-out. The salt is stored unsealed; it isn't secret.
- `passphrase` is required in config: Argon2id, random per-bucket salt, fixed params. A wrong one fails once at startup, not scattered later.
- A decrypt failure is a hard error — wrong passphrase, corruption, or an object moved from another key — never a silent fallback to plaintext or to an older format. Changing the envelope is an explicit operator command that proves the old key opens the bucket before rewriting anything.
- Never delete real bucket data without asking. Warn even for test data.

## Storage

- `s3db`/`s3db-crypto`/`s3db-macros` are a separate project (`https://git.yerasuu.com/yerasuu/s3db`), taken from crates.io by version, never from git. Changing the engine means publishing a release there first, then bumping the version here.
- New entities use `s3db` (`Collection`/`Entity`/`SecondaryIndex`), not the `Remote` prefix pattern — except LFS objects, release files and git data (packs/manifest), which stay on `Remote`.
- `#[entity(collection = "…")]` needs a literal, so a per-repo collection is built with `Collection::new_owned(prefix)` — see `settings::owner_index`, `access::repo_permission_index`.

## Code

- Comments are for a technical reader who can already read the code.
  Write one only when it tells them something the code can't: why
  this way and not the obvious one, a constraint from outside (git,
  S3, a protocol, a browser), an invariant other code relies on, a
  bug or race this avoids, what breaks if it changes, or where the
  rest of the story lives (`see #42`, a module, an RFC). Name the
  reason itself; no fixed wording or keyword is required, and none
  makes a comment useful by itself.
  - Don't narrate the code (`// loop over the refs`, `// return the
    result`), restate a name or type, mark sections, log history
    ("changed from X", "used to"; that is `git log`), or address the
    reader of the diff instead of the reader of the file.
  - Test: delete it. If a competent reader of this file loses nothing
    they couldn't get from the code in front of them, it goes.
  - `TODO`/`FIXME` say what is missing and what unblocks it;
    `SAFETY:` states the invariant that makes the code sound.
  - English, full sentences, as long as the reason needs and no
    longer. Fix or delete a comment that the code no longer matches.
  Caught by: `comment-restates-code`.
- Doc comments (`///`, `//!`) are the contract for callers: why the
  item exists, what the caller must uphold or can rely on (ownership,
  validity, ordering, idempotence, what it never does), and its
  `# Errors`/`# Panics`/`# Safety`/`# Examples`. Leave out what the
  signature already says: an `# Arguments`/`# Returns` section that
  restates the types is noise, one that states a precondition stays.
  Caught by: `doc-restates-signature`.
- Validate at the edge (`validate.rs` per crate): repo path, rev,
  sha, tree path. Network input ends up as an FS path, an S3 key
  and a git argument.
- External arguments to git go after `--end-of-options`
  (upload-pack/receive-pack excepted — they don't take it).
- `unsafe_code = forbid`, clippy `all = warn`, no bypasses.
  `cargo fmt` before committing (`max_width = 120`).
- Every dependency (normal, dev, build, target-specific), even one used by a single crate, is
  declared in `[workspace.dependencies]` of the root `Cargo.toml`; crates only write
  `workspace = true` plus the features they need, and `default-features = false` goes in the
  workspace entry. Caught by: `dependency-outside-workspace`.
- No speculative abstraction: fix what was asked, nothing alongside
  it. No oversized files — a module outgrowing its siblings becomes
  a directory module. Custom macros only after a pattern repeats
  3+ times in this codebase, with a project-prefixed name.
- Type inference: don't annotate types or lifetimes the compiler
  can infer. Explicit only on public APIs or genuine ambiguity.
  Caught by: `trivial-type-annotation`, `explicit-lifetime-elision`.
- Reference > move > clone. Before `.clone()`, ask: can I borrow?
  Can I move? Clone only when ownership demands it.
  Caught by: `possible-borrow-instead-of-clone`, `redundant_clone`,
  `clone_on_ref_ptr`.
- Minimal trait bounds: if `Hash` isn't used in the body, it
  doesn't belong in the `where` clause. Remove what the compiler
  doesn't ask for. Caught by: `extra_unused_type_parameters`,
  `trait_duplication_in_bounds`.
- Selective derives: `#[derive(...)]` only what you need. Think
  before stacking. Manual `PartialEq` if the comparison should
  ignore fields. More than 4 derives triggers a review.
  Caught by: `excessive-derives`, `derivable_impls`.
- Errors with semantics: don't propagate `?` blindly. Map errors
  by business context. `NotFound` is not `PermissionDenied`.
  No `Err(_)` catch-all on closed enums without justification.
  Caught by: `wildcard-error-match`, `match_wild_err_arm`.
- Concurrency by case: `AtomicU32` for counters, `RwLock` if
  reads >> writes, channels for producer-consumer, `Weak` for
  parent links in `Arc` graphs. `Mutex` is the last resort.
  Caught by: `mutex_atomic`, `mutex_integer`, `mutex-on-primitive`.
- No intermediate `collect()`: chain iterators to the destination.
  If you need a `Vec`, pre-allocate with `with_capacity`.
  Caught by: `needless_collect`, `unnecessary_collect`.
- Async without blockers: no `block_on()` inside async contexts.
  Within the async runtime, everything is async. Block synchronously
  outside. Caught by: `block-on-in-async`.
- Structured logging with `tracing`: named fields, target per
  module. Never `println!` or `log::info!("Processing started")`
  in production code. Caught by: `println-in-production`.

## Tests

- Every test lives in the crate's `tests/` and exercises only the
  public API — no inline `mod tests {}`, no sibling `tests.rs`. Never
  widen visibility for a test (`#[cfg(any(test, feature = "test-util"))]
  pub`, `test-util` features): security first, the tested surface is
  the shipped one. A behaviour only reachable through a private item is
  tested through the public path that reaches it (a route, a command),
  or not at all.
- Pragmatic tests: happy path, real cases that break in production,
  `#[should_panic]`, `#[ignore]` for integration. No theoretical
  tests covering variants nobody constructs.
- No theoretically perfect mocks. Use fixtures, temp files, real
  data when feasible.

## Validation flow

Development doesn't wait for the heavy tests.

1. On the branch: `cargo fmt`, check and clippy may run on the development machine, one build per session; tests,
   even the files the change touches, and stress runs go to `rtx`. Merge into `develop` with that.
2. The board task stays open, tagged `rtx`, with a comment naming the commit.
3. `scripts/rtx.sh test` runs the full gate on `develop` on the `rtx` machine and tags the commit `rtx-ok/<sha>` or
   `rtx-fail/<sha>` (local tags, never pushed). `scripts/rtx.sh pending` lists what is still unvalidated.
4. Green: close the `rtx` tasks whose commits it covers. Red: each failure gets its own task and a fix on a new
   branch, forward on `develop`, never rewriting it; validate again.
5. `master` and release tags only from a commit tagged `rtx-ok/`. Stress runs: `scripts/rtx.sh stress`.

Any number of branches can queue for validation. What they leave behind doesn't pile up: once a branch is
integrated, its remote directory goes (`scripts/rtx.sh clean <name>`).

## Commits

- One logical change each. Message is one line, imperative, no body.
  Doesn't fit? Too big — split it.
- Several features in one request: commit each as it lands, never
  batched at the end.
- Never `Co-Authored-By: Claude` or any AI mention.
  Caught by: `ai-attribution` (scans commit messages).
- Into `develop`, by how many commits the branch adds:
  - One: rebase the branch on `develop` and fast-forward.
  - More than one: merge the branch as it is, with a signed merge commit (`git merge --no-ff -S <branch>`, subject
    `Merge <branch>`), so that the history shows where it left and where it came back. No rebase. Conflicts are solved
    in the merge commit, and what had them is checked again on the result.

## Worktrees

- A branch worktree lives in `../gitquarry-wt/<type>/<topic>` (sibling folder, never inside the repo or an agent-specific worktree directory such as `.claude/worktrees/`, `.vibe/worktrees/` or `$VIBE_HOME/worktrees`);
  create it with `git worktree add -b <type>/<topic> ../gitquarry-wt/<type>/<topic> develop`.
- Once its branch is integrated into `develop`, remove the worktree (`git worktree remove`) and delete
  the branch (`git branch -d`), after checking its content is in `develop`.
- Everything a worktree's work generates stays inside it: its own `target/` (never `CARGO_TARGET_DIR`
  elsewhere), `TMPDIR=<worktree>/target/tmp`, labs, demo data and logs.

## Versioning

SemVer as it reads below 1.0 (§4 plus Cargo's rule: in `0.y.z`
the breaking slot is `y`). Derive the number from the commits in
the range, never by feel:

| Commits in the range | Bump |
|---|---|
| anything breaking (`feat!:`, `fix!:`, `BREAKING CHANGE:` footer) | `0.(y+1).0` |
| `feat`, `fix`, `perf` | `0.y.(z+1)` |
| only `docs`/`chore`/`style`/`refactor`/`test`/`ci`/`build` | no release |

- A breaking change says so in the commit, or the number can't be
  derived without reading the diff.
- What breaks differs per repo: `gitquarry` is a server (CLI flags,
  `gitquarry.toml` keys, ssh/HTTP routes, bucket layout); `s3db`
  is a library (exported API — `cargo semver-checks` answers it).
- Tag notes and `CHANGELOG.md` are written for users and operators, never as a technical record: what a reader notices
  or must do, one short sentence each, no module, function, constant or storage names.
- One version per workspace (`[workspace.package]`), never a crate
  at a time.
- Write `tag-changelog/vX.Y.Z.md` first — `webui::changelog`
  `include_str!`s it by `CARGO_PKG_VERSION`, so a version without
  notes doesn't compile — then the bump as its own commit, then
  tag `vX.Y.Z` annotated and signed on `master`, after the
  `develop` -> `master` PR.
- `CHANGELOG.md` is the other half of the notes: one section per release, newest first, Keep a Changelog headings (`Breaking`/`Added`/`Changed`/`Removed`/`Fixed`/`Security`), worded the same way, each version linking its `tag-changelog/vX.Y.Z.md`.
  An `s3db` repin alone is a `chore` and earns no version.

## Security

- Nothing destructive (`rm`, S3 deletes, `git reset --hard`) without
  confirming first.
- Changes to `.gitignore`, `.conf/` or the passphrase: warn about
  the impact, don't assume.

## Findings

Applies to every feature, with no exception for the optional modules.

- Whatever a test, analysis, audit, review or browser check turns up is
  documented on the board (area and type tags; `cwe-N` and `sev-*` for
  security) and then fixed, with a test that fails before the fix. A
  finding is not closed by reporting it, nor parked as "low" without an
  owner decision.
- Improvements noticed on the way get their own task and are carried
  out, not left as a note.
- Hardening is the goal of testing a sensitive feature (federation,
  auth, storage, the loopback modules): exercise every function and
  interaction, hostile and broken peers and inputs included, then fix
  what fails.
- A fix that needs a choice that is the owner's (a public interface,
  config shape, deleting data) is asked with `kb ask`; work on the rest
  continues meanwhile.

## Board tags

Every `kb` entry carries tags from this fixed set; add a new one only when
no existing tag fits, and record it here.

- Area, one or two per entry: `storage`, `crypto`, `ssh`, `http`, `webui`,
  `auth`, `federation`, `backup`, `mirror`, `security`, `release`, `ops`,
  `modules` (the parked `feature/*` modules), `brain` (the board itself).
- `rtx`: merged, waiting for the full validation on the `rtx` machine (Validation flow).
- Type, on every task: the Conventional Commits type its commits carry
  (or will) — `feat`, `fix`, `perf`, `refactor`, `style`, `docs`, `test`,
  `build`, `ci`, `chore`. A task whose work lands as two types takes both
  (a security fix that also adds an action: `fix` + `feat`). Board-only
  work (seeding, reviews, releases) is `chore`. Notes and decisions take
  none: they aren't commits. `kb list --tag fix` is what the next
  version's notes draw from.
- `s3db`: work on the storage engine. It has no board of its own; its
  tasks live here, are fixed there under a new tag, then repinned here.
- Security entries add standard tags (kb decision #72):
  - `cwe-N`: the MITRE CWE id of the weakness, one or more.
  - `owasp-aNN`: the OWASP Top 10:2025 category, only where it clearly fits.
  - `sev-high` / `sev-medium` / `sev-low`: qualitative (CVSS-scale)
    severity, on findings only, never on design decisions.
  - Process notes (audit scope, test policy) take no CWE.
- Board text is in Spain Spanish; tags, identifiers and code stay verbatim.

## Automation reference

`scripts/check-practices.sh` checks the practices above that clippy and
rustfmt don't: what is staged by default, `--all` for the whole tree,
the PR diff in CI. `PRACTICE` findings fail the run; `REVIEW` findings
are heuristics too weak to block and only ask a human to look.

| Practice | Enforcement |
|---|---|
| Comments that restate the code | `check-practices.sh` → `comment-restates-code` |
| Doc restates signature | `check-practices.sh` → `doc-restates-signature` |
| Trivial type annotations | `check-practices.sh` → `trivial-type-annotation` |
| Explicit elidable lifetimes | `check-practices.sh` → `explicit-lifetime-elision` |
| Clone where borrow suffices | Clippy `redundant_clone` + review `possible-borrow-instead-of-clone` |
| Unused trait bounds | Clippy → `extra_unused_type_parameters` |
| More than 4 behavioural derives | review `excessive-derives` (Debug, serde, `Entity` don't count) |
| Wildcard error match without a reason | `check-practices.sh` → `wildcard-error-match` |
| Mutex on primitives | Clippy + `check-practices.sh` → `mutex-on-primitive` |
| Intermediate `collect()` | Clippy → `needless_collect` |
| `block_on()` in async | `check-practices.sh` → `block-on-in-async` |
| `println!` outside CLI output | `check-practices.sh` → `println-in-production` |
| AI attribution in commits | `check-practices.sh` → `ai-attribution` |
| Format violations | `cargo fmt --check` |
| Semver breaks (libraries) | `cargo semver-checks` |
| Dependency declared in a member | `check-practices.sh` → `dependency-outside-workspace` |

<!-- kanbrain:start v0.9.22 -->
## Project memory: kanbrain

Tasks, to-dos, decisions and notes live in `.brain/`, managed only with `kb`, kanbrain's CLI; never edit its files by
hand. The user follows the board live. Treat the Doing-task requirement as mandatory in every agent;
Claude hooks enforce it there, but Vibe does not import those hooks.
Start of session: run `kb context` unless its output is already above. Vibe does not import Claude's session hook.

Every piece of work that changes the repository, or that the user should see (questions and lookups need no task):
1. `add --start TITLE` (or `start ID`) before changing anything; "todos" or a plan are tasks, one `add` each. Your
   built-in to-do list isn't on the board: keep it for steps within the task.
2. `comment ID TEXT` when a step is done, a cause found, and before you stop; stopping early: `comment`, `park ID`.
3. `comment ID` with `Done:` what changed, `Checked:` what you ran and its result, `Not checked:` what's left; then
   `done ID`. What you couldn't check isn't done: `ask ID TEXT` the user to check it, saying how.

Limits:
- Never park, finish or move a task you didn't start (the user's, another session's, or assigned to a person:
  commenting is fine); `assign` only when asked. Never `kb user delete|rename`, `kb profile NAME`, `kb init --user`,
  `kb deinit`, `kb project rename|move|remove` or `done --no-evidence`: the user's own.
- A choice you shouldn't make alone (architecture, a dependency, storage, a public interface): `propose ID --body -
  TITLE`. Blocked on the user (a requirement, access, a choice that's theirs): `ask ID TEXT`, then
  `kb help agents waiting`; don't guess.
- Subagents only do the work and report once it's finished; you run the board and hold the task.

`kb help agents` has the rest (workflow, subagents, notes, decisions, tags, documentation, project, waiting,
dependencies, archive, attachments, people); `context` points to the one that applies.
<!-- kanbrain:end -->
