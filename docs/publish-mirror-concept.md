# Publish mirror — private work tree, public licensed repo

Scope: a one-way mirror that takes a **private** gitquarry repo and
publishes a **filtered** version of it to a public remote (a public repo on
this same instance, or an external forge through the machinery
`gitquarry-mirror-external` already has). The public side carries the
licensed source; the private side keeps the working environment —
deployment config, internal docs, customer fixtures, scratch dirs — and an
explicit path list says what never crosses.

**Status:** phases 0, 1 and 2 are built (`crates/gitquarry-mirror-external/src/publish/`);
phase 3 is not. §10 records where phase 2 departs from or settles what
this concept left open.

## 1. Why the existing mirror can't do this

`crate::engine::sync_mirror_once` mirrors *refs*: it compares
`git_remote::list_refs_with_sha` against `ls_remote_refs` and pushes the
sha. That is correct exactly when both sides are meant to hold the same
objects. Here they are not — the published commit must contain a *different
tree* from the private one, so there is no sha to push. Every commit has to
be rebuilt.

That single fact drives the whole design:

- A private sha never appears on the public side. There has to be a
  **mapping** private-sha → public-sha, persisted, or every publish
  rewrites from scratch.
- The filter is applied while **building** the tree, never as a post-hoc
  check on something already pushed. A blob that was excluded must never
  exist in a public object, not even unreferenced.
- Changing the filter changes every public sha downstream of the change.
  That is a history rewrite, and it needs to be a deliberate, confirmed,
  operator-level act — not a side effect of editing a text field.

## 2. The filter

Two sources, deliberately asymmetric:

| Source | Where | Can add exclusions | Can remove exclusions |
|---|---|---|---|
| Mirror config | `.conf/` entity, settings tab, repo-admin only | yes | yes |
| `.gitquarry/publish.toml` in the source ref | inside the repo | yes | **no** |

The in-repo file is convenient (a contributor adds `internal/` in the same
commit that creates it) but it is writable by anyone who can push to the
private repo. If it could *narrow* the exclusion set, one push would
publish everything. So the effective set is the **union**, and the
authoritative side is the bucket entity. Same shape as the instance-level
`mirror_allowed_hosts` overriding what a repo would like to do.

Filter shape:

```toml
# .gitquarry/publish.toml — additive only
exclude = ["deploy/**", "*.env", "fixtures/customers/**", "docs/internal/**"]
exclude_submodules = true          # gitlinks point at repos that may be private
strip_empty_dirs = true
```

Matching is `.gitignore` glob semantics against the full path from the tree
root, evaluated **per tree entry during the rewrite walk**, so a directory
that matches is pruned without ever reading its children — the excluded
blobs are never loaded, let alone written.

An **include allowlist** mode is the safer default for repos where the
public surface is small and known (`src/**`, `LICENSE`, `README.md`): with
`mode = "allowlist"` a new top-level directory is private until somebody
says otherwise, instead of public until somebody notices. Both modes ship;
allowlist is the recommended one and the one the UI offers first.

### Refs, not just paths

The same principle applies one level up. A publish mirror declares which
refs it publishes:

```toml
publish_branches = ["master", "release/*"]
publish_tags = ["v*"]
```

Everything else — `refs/merge-requests/*`, `refs/notes/*`, personal
branches, `refs/gitquarry/*` — is not published, ever, and is not
configurable to be. A branch name can itself be the leak
(`fix/acme-corp-outage`).

### Identities

A private instance often has internal emails on every commit. The mirror
carries an optional identity map, applied to author and committer:

```toml
[[identity]]
private = "ana@internal.corp"
public  = "ana@users.noreply.example.org"
name    = "Ana"
```

Unmapped identities are a policy choice per mirror: `passthrough` (default
for an internal-domain-is-fine repo) or `block` (refuse to publish a commit
whose author is not in the map). `block` is the right default for the
"public license, private company" case the module exists for.

Commit **messages** pass through verbatim. They can obviously leak, and no
regex fixes that honestly; the mirror runs the secret scan of §5 over
messages as well as content and reports, but a message is not silently
rewritten — a rewritten message that no longer matches the private one is
worse than a flagged one.

## 3. The rewrite

Deterministic, incremental, memoized. Walk the private commits reachable
from the published refs in topological order, skipping any already in the
mapping:

```
rewrite_commit(C):
    parents' = [ mapping[P] for P in parents(C) ]       # already rewritten
    tree'    = rewrite_tree(tree(C))                     # memoized by tree sha
    if tree' == tree(parents'[0]) and parents' collapses to one:
        mapping[C] = parents'[0]                         # commit touched only private paths
        return
    author'/committer' = identity_map(...)               # dates preserved verbatim
    mapping[C] = write_commit(tree', parents', message(C), author', committer')
```

```
rewrite_tree(T):
    if T in tree_cache: return tree_cache[T]
    entries' = [ e for e in entries(T) if not excluded(path(e)) ]
    recurse into subtrees; drop the entry entirely if the subtree comes back empty
    tree_cache[T] = write_tree(entries')
```

Properties that matter:

- **Deterministic.** Author/committer identity *and timestamps* are
  preserved, so the same private history plus the same filter always
  produces the same public shas. Re-running publish after a restart, on
  another node, or after a bucket restore yields the identical result —
  which is what makes fast-forward-only pushing possible (§4).
- **Incremental.** The mapping is consulted first; a normal publish after a
  push rewrites only the new commits.
- **Cheap on trees.** `tree_cache` is keyed by the private tree sha, so an
  untouched subtree is rewritten once per epoch across the entire history.
- **Empty commits collapse.** A commit that only touched excluded paths
  maps onto its parent and never appears publicly. This is not cosmetic:
  without it, the public history is a stream of empty commits whose
  messages describe changes to files nobody can see.
- **Merges survive.** A merge whose mapped parents collapse to the same
  public commit is itself collapsed; otherwise it stays a merge.

### Mapping storage

At worst-case scale (a repo with ~1M commits) one s3db object per commit is
not acceptable. The mapping is sharded by the first byte of the private
sha: 256 objects per epoch, each a sorted `private_sha → public_sha` table,
loaded lazily and cached per publish run. 1M commits ≈ 4k entries/shard ≈
~330 KB/shard — a publish run touching one branch loads a handful of shards,
a full rewrite streams all 256 once.

`repos/<uid>/publish/<mirror_id>/<epoch>/map/<xx>` under the `Remote`
pattern, alongside the git data it describes, rather than as s3db entities:
it is bulk, immutable within an epoch, and never queried by anything but
sha.

The rewritten objects themselves live in a **separate bare repo** for the
mirror (`repos/<uid>/publish/<mirror_id>/<epoch>/objects/…`), not in the
private repo's object store. Mixing them would make a private repack think
public duplicates are worth keeping, and would put public objects one
`ls-remote` mistake away from the private path.

### Epochs

`filter_epoch: u32` on the mirror. Bumped whenever anything that changes
output changes: the exclude/include set, the identity map, the mode, the
empty-dir rule. A bump means:

1. The mapping and the publish repo for the old epoch are abandoned (kept
   until the next GC sweep, for rollback).
2. The full history is rewritten under the new epoch.
3. The push is a **force** push, and the UI says so, in those words, behind
   an explicit confirmation that names the consequence: everyone who cloned
   or forked the public repo has a history that no longer matches.

Without epochs, a one-character edit to a glob silently force-pushes a
different history over a public repo. That is the failure mode this whole
mechanism exists to prevent, so it gets a name, a counter, and a dialog.

## 4. Pushing

Reuses `git_remote::push_to_remote_url` and its credential handling —
`remote_url` + `token`, redaction on error, `--end-of-options` discipline —
unchanged. What differs:

- Push source is the publish repo, not the private mirror.
- **Fast-forward only** within an epoch. Determinism guarantees this holds;
  if a push is rejected as non-fast-forward, that is a *bug or an
  out-of-band edit on the public side*, and it is reported as an error, not
  papered over with `--force`. Force is reachable only through an epoch
  bump.
- Direction is `PushOnly`, structurally. There is no pull: a public commit
  has no private counterpart, and inventing one is §7.
- **An archived repo publishes nothing**, a confirmed epoch bump included. The
  sweep skips it and records nothing; "publish now" and `gitquarry
  publish-mirror publish` are refused. One archived while a run is under way is
  noticed right before the push, and that run is recorded as failed. The bump
  stays confirmed, and its force push happens after unarchiving. The same goes
  for a deleted repo until it is restored, also when it is deleted while
  "publish now" waits for its turn.
- **A run publishes by the mirror as it is stored when its turn comes**, not as
  it was when "publish now" was pressed: a path excluded while it waited is not
  published, and a mirror disabled or deleted while it waited publishes nothing.
  Any edit of the mirror while the run is under way (an exclusion added above
  all) is noticed right before the push: nothing is pushed, the run is recorded
  as failed, and the next one goes by the new settings. A history run asks before
  it stores its mapping too: one edited after that leaves the epoch mapped by the
  old filter, and the next run is refused until the epoch is bumped.

## 5. Gates before anything leaves

A publish run refuses, as a whole, before its first push, if any of these
fail. Partial publishes are not a thing — the push is the last step.

| Gate | What it checks |
|---|---|
| Filter audit | Walk every tree about to be pushed; assert no path matches the exclusion set. Catches a rewrite bug, not a config mistake. |
| Blob-set audit | The set of blob shas in the published trees must be disjoint from the set of blob shas reachable only from excluded paths. Catches the case where an excluded file was *also* committed somewhere public — the content leaks even though the path was filtered. |
| License gate | The published tree must contain a `LICENSE`/`COPYING` file, and if the mirror declares an SPDX id, it must match. This module exists to publish licensed source; publishing it unlicensed is the wrong default. |
| Secret scan | Regex + entropy over the published diff *and* commit messages. Findings block by default, with a per-finding allowlist keyed by (path, sha) so a false positive is dismissed once. |
| Identity gate | If `unmapped = "block"`, every author and committer in the published range resolves in the identity map. A snapshot commit carries no private identity, so there it requires the mirror's publisher instead. |
| Host gate | `validate::check_host_allowed` on `remote_url`, at save time and again at publish time — the existing rule, unchanged. |

A snapshot publishes one tree per branch, so its gates look at those trees
and not at the history that led to them; only the blob-set audit reads
history, to learn what was ever excluded. Where the preview is stricter than
the run: it gates a branch whose snapshot it believes unchanged (the run
skips it, but only after asking the remote), and it never passes a history
longer than `MAX_PREVIEW_COMMITS`. Of the public side it lists the refs
(`ls-remote`, behind the host gate) and nothing more: a ref somebody else
moved there, a published tag that would move within the epoch, a missing push token or a remote that doesn't answer keep it
from passing, and a published ref deleted there is named as one a run will
publish again.

The blob-set audit is the one that is easy to skip and expensive to miss.
Path filtering assumes the secret only ever lived at the excluded path. If
`deploy/prod.env` was once `prod.env` at the root, the *content* is already
in a public tree and the path glob says nothing about it.

## 6. Preview

Nobody should learn what their filter does by looking at the public repo.
Before a mirror can be enabled, the settings tab renders, for the head of
each publishable ref:

- the full list of paths that **will** be published, and the count of paths
  excluded, grouped by the rule that excluded them;
- history mode: the number of commits that collapse to nothing (a snapshot
  publishes one commit, or none when unchanged);
- every gate from §5, run in dry-run, with its findings. A snapshot
  mirror's are the ones its run applies, on the same inputs: the head tree
  of each published branch and the fixed snapshot message (not the private
  history or its messages), the blob-set audit against what every published
  branch's history excludes, and a configured publisher in place of the
  identity gate. Tags are listed and not gated, since a snapshot run
  doesn't publish them, and a mirror matching no branch doesn't pass;
- the resulting public head sha (deterministic, so this is the real one).

The same preview is available after the fact on any publish run, as the
audit record: epoch, refs, private head → public head, file counts, gate
results, duration. Reuses `access::cap_error`/`last_error`/`ref_status` for
the failure surface rather than inventing a parallel one.

## 7. Inbound (deferred)

The obvious next want: a PR on the public repo should become an MR on the
private one. It is tractable — take the public commit, map its parents back
through the inverse mapping, and rebuild the tree by overlaying the public
commit's changes onto the private parent's tree, touching only non-excluded
paths — but every case is a judgement call (the public author edited a file
that the private side moved; the public branch is based on a public commit
that collapsed; a public commit adds a path the filter excludes). It is a
separate feature with its own concept doc, not a phase of this one.

Until then, inbound is manual and honest: the mirror renders the public
commit as a patch, and a maintainer applies it privately.

## 8. Where the code goes

`gitquarry-mirror-external` already owns everything this needs: the
credentialed git remote, the host allowlist, the per-repo entity CRUD, the
sweep loop, the sweep lock, the `MirrorSyncHook` wiring in
`gitquarry-server`. A publish mirror is a second *kind* of mirror over the
same plumbing, not a second crate.

```
crates/gitquarry-mirror-external/src/publish/
    mod.rs        PublishMirror entity + CRUD (mirrors domain.rs's shape)
    filter.rs     glob set, union of config + in-repo file, allowlist/exclude modes
    rewrite.rs    rewrite_commit / rewrite_tree, tree_cache
    mapping.rs    sharded private→public map, epoch-scoped
    audit.rs      the §5 gates
    run.rs        one publish run: plan → rewrite → gate → push → record
```

The mirror engine was already at the size limit; `publish` starts as a
directory module for that reason. `git_remote.rs` gains the plumbing calls
the rewrite needs (`cat-file --batch`, `mktree`, `hash-object`,
`commit-tree`) — or the rewrite uses `gix` in-process if the subprocess
round-trips dominate on a large history; that is a measurement, not a
decision to make here.

Triggers are the ones that already exist: the periodic sweep
(`run_periodic_sync`), the pre-serve hook
(`mirror::sync_external_before_serving`), and a "publish now" button
matching `sync_one_mirror_now`'s contract of surfacing the error to the
click instead of only to stderr.

## 9. Phases

| Phase | Delivers | Why this order |
|---|---|---|
| 0 | Filter + preview + gates, no push at all | The filter is the whole risk surface. Ship it observable before it can write anywhere. |
| 1 | Snapshot publish: one commit per publish onto a public branch, no history | Exercises rewrite_tree, the gates and the push path end to end, always fast-forward, no mapping, no epochs. Useful on its own for a repo that only wants releases public. |
| 2 | Full history rewrite: mapping, epochs, incremental, tags | The real feature. |
| 3 | Inbound (§7) | Separate concept doc. |

Phase 1 is deliberately not thrown away at Phase 2: it stays as a mirror
`mode`, because "publish the tree, not the history" is the correct answer
for a repo whose private history is itself the sensitive part.

## 10. Phase 2 as built

- **Mode.** `PublishMode::History` beside `Snapshot`, which stays.
  `publish_tags` is read only in history mode.
- **One filter per run.** The entity's filter joined with the
  `.gitquarry/publish.toml` of every published ref's head (union, so still
  additive only). Per-ref filters would map one private commit to two
  public ones.
- **Tree cache key.** `(path, private tree)`, not the tree alone: an
  anchored pattern excludes a subtree at one path and not another.
- **Mapping.** `repos/<uid>/publish/<mirror_id>/<epoch>/map/<xx>`, 256
  sealed shards, each a sorted binary table. The value is the public
  commit *and its tree* (zeros when the commit and its ancestors collapsed
  away), so a run decides whether a new commit collapses without reading
  its parent back. Shards are found with one LIST and loaded on demand;
  writes are CAS-merged, and a key stored with a different value within an
  epoch is a hard error (inputs changed without a bump).
- **Excluded-blob set.** `<epoch>/excluded/<xx>`, same layout, no value:
  every blob the epoch has seen at an excluded path. An incremental run
  only walks its new commits, and without this set the blob-set audit
  would forget what earlier history excluded (note #46). The reverse case,
  content excluded now that an earlier run already published, is caught
  by finding the blob in the publish repo.
- **Publish repo.** Packs under `<epoch>/objects/pack/` through the same
  `Remote::upload_pack`/`download_pack` as a repo's own packs, one pack
  per run holding exactly the objects that run wrote. Each run starts from
  a fresh `git init` and downloads the epoch's packs; there is no local
  cache to go stale, and a node with no local state computes and pushes
  the same ids. No `refs.json` is written there, so the repo listing never
  takes it for a repo.
- **Incremental.** A run starts from what is new since the private ref
  values the epoch last published (`PublishLog::heads[..].private`). A
  commit whose parent is neither new nor mapped makes the run start again
  from the root, so a lost mapping entry costs time, never correctness. A
  run whose private refs, public refs and settings are all as recorded is
  decided from the manifest and the log alone.
- **Epoch rule.** `publish::update` refuses an output change (mode,
  filter, identity map) on a history mirror that has published unless
  `filter_epoch` moves by exactly one (`epoch::EpochBumpRequired`). A run
  records a fingerprint of its inputs per epoch and refuses within the
  same epoch when they differ, which also covers an in-repo filter change.
  A new epoch rewrites from the root into a new mapping and publish repo;
  the old ones stay until a GC sweep.
- **Pushing.** Atomic. Within an epoch: plain push, after checking the new
  head fast-forwards the recorded one; a non-fast-forward is an error. New
  epoch: `--force-with-lease=<ref>:<recorded value>` on every ref this
  mirror pushed before. A public ref at a value this mirror never pushed
  is never built on or forced over, in either case.
- **Order.** Gates and the leak check run on the objects written into the
  publish repo; then the pack, the excluded set and the mapping are
  stored, then the push. The bucket never describes an object it lacks.
- **Annotated tags.** Rewritten: `object` names the public commit, the
  tagger goes through the identity map (and the identity gate), the
  message passes through and is secret-scanned, the signature is dropped
  because it signed the private object.
- **Lock.** The private repo's (normally shared) lock is held from the
  plan to the last object written into the publish repo; the pack
  download happens before it, uploads and the push after it.
- **`git` versus `gix`.** Subprocess `git` (`cat-file --batch`,
  `hash-object -w --stdin-paths`, `pack-objects`), ids computed in
  process. Measured on a synthetic 10,001-commit history (two files per
  commit across 50 directories, one of them excluded), release build:
  13.3 s for the first full publish, 1.6 s for a one-commit incremental
  one. `gix` is not added.
