# Release compatibility: rolling updates, expand and contract (kb #302)

GitQuarry is upgraded by starting the new release next to the old one on the
same bucket, moving traffic, then stopping the old one (kb #294, decision
#327 D4: rolling by default, a declared stop when needed). For that window
both releases read and write the same data. This document is the rule that
keeps that safe, and the two places it is written down for machines: each
migration's `Phase` and each release's `compat:` line.

Code: `gitquarry_core::migrations` (module docs: expand and contract, reader
floor, data revisions per release), `gitquarry_core::migrations::compat`,
`gitquarry migrate`, `gitquarry release-compat`.

## The rule

1. **A new stored shape is read before it is written.** A new enum variant,
   a new field whose absence changes meaning, a new object format or prefix:
   release N learns to *read* it and never writes it; release N+1 starts
   writing it. A rollback from N+1 to N then lands on a binary that reads
   everything N+1 wrote, and during the N -> N+1 overlap the N processes
   read what N+1 writes. `Visibility::Unlisted` (0.7.0) broke this rule:
   0.7.0 read and wrote it in the same release, so 0.6.1 can't share a
   bucket with it.
2. **Every migration is classified** (`Migration::phase`, no default):
   - `Phase::Expand`: additive. The previous release keeps reading and
     writing correctly after it, and nothing it writes afterwards undoes it
     (an index entry, a field older binaries ignore, a reader floor that
     excludes no running binary).
   - `Phase::Contract`: changes or removes something the previous release
     reads or writes. A process of that release still serving would misread
     the new shape, or keep writing the old one after the migration was
     stamped as applied, and nothing would ever run it again.
3. **The server's startup runs only the rolling step** (`Step::Rolling`):
   pending migrations up to the first one that waits for the contract step.
   A contract migration waits unless its revision is at or below
   `PREVIOUS_RELEASE_REVISION` (the data revision of the release before this
   one): that release applied it at its own startup and never writes the
   shape it removed, so nothing a rolling update leaves running can undo it.
   Migrations after a waiting one wait too, expand ones included, because
   they are ordered. The server starts anyway and logs, as `gitquarry
   migrate` does: "N contract migration(s) pending: run
   `gitquarry migrate --contract --apply --previous-release-retired` once
   no process of the previous release remains, with this server and its
   modules stopped".
4. **The contract step is explicit**: `gitquarry migrate --contract` lists
   every pending migration and what it would change, writing nothing;
   `gitquarry migrate --contract --apply --previous-release-retired` applies
   them in order. Without `--previous-release-retired` it refuses before
   opening the bucket. Nothing in the bucket says which processes are
   alive (no registry, no lease yet; kb #316), so the flag is the operator's
   statement, after stopping every process of the previous release:
   servers, `pre-receive-hook`s of their mirrors and operator commands.
   This release's own server and modules have to be stopped too, for a
   minute before the command: `stored-formats` can't tell what a running
   one holds in its local spool, and stays incomplete. It then exits 1,
   and the audit entry says which migration was left.
   It is idempotent (each migration is, and a second run finds them
   stamped, except `stored-formats`, which looks for older formats every
   time) and never stamps a pass that didn't finish, as at startup.
5. **The reader floor** (`DataVersion::min_reader`, kb #301) is raised only
   through `raise_reader_floor`, before the write that needs it. A floor
   above `PREVIOUS_RELEASE_REVISION` is itself a contract change: a
   previous release that enforces the floor would refuse to start, and
   rollback to it stops being possible on that bucket. Nothing lowers the
   floor: a restore keeps the higher one of the bucket and the backup.
6. **`.conf/data-version.json` keeps its meaning.** `version` = every
   migration up to it is applied, so it stops below the first waiting one;
   a restore into a bucket in use keeps the lower one of the bucket and the
   backup, since it then holds the objects of both;
   `applied` stays an audit trail; pending contract migrations never block
   a start, and `ensure_readable` is unchanged.

## Classification of the existing migrations

| Revision | Name | Phase | Why |
|---|---|---|---|
| 1 | `group-members` (0.5.0) | Contract | Clears `Group` `owners`/`teams` after folding them into `members`; a 0.4.x process reads access only from those fields and keeps writing them after the stamp. At or below `PREVIOUS_RELEASE_REVISION` (3), so the startup still runs it: 0.5.0 and every later release apply it at their own startup, and on a fresh bucket it has nothing to fold. An upgrade from 0.4.x therefore needs every 0.4.x process stopped: a member or repo it takes out of a team while the migration runs can keep the access as an explicit grant ([From 0.4.x](operations.md#from-04x)). |
| 2 | `repo-permission-index` (0.6.0) | Expand | Only adds index entries for grants in `User::repos`. A grant 0.5.x writes after the stamp lands without its entry, but access is decided from `User::repos`; it is only hidden from the grid, as before. |
| 3 | `reader-floor` (0.7.0, the first release with the floor) | Expand | Raises `min_reader` to 3 only on a bucket that already holds an `Unlisted` repo (lazy). 0.6.1 ignores the field and every binary that enforces it is at revision 3 or later, so no running process is shut out. It does mark rollback to 0.6.1 as unsafe for the deploy script, which is the honest answer: 0.6.1 can't decode an `Unlisted` repo. |
| 4 | `stored-formats` (0.8.0) | Contract | Seals again the packs, LFS objects, release files and packages that 0.7.0 and earlier stored, in the format that binds each chunk to its stream, and gives each tombstone a key of its own (`s3db::compat`). 0.7.0 can't read the new format and keeps writing the old one. Optional in effect: 0.8.0 reads both, so a bucket works the same before and without it. An object of more than 64 MiB is rewritten through two files in the temp dir, each as large as it. The contract step runs it again on a bucket already past it that has older formats, as after restoring a backup of 0.7.0. At startup only on a bucket created by 0.8.0 or later, which has nothing to rewrite. |
| 5 | `token-permissions` (0.9.0) | Contract | Stores by permissions the API tokens that 0.8.0 and earlier stored by scope names. 0.8.0 takes such a token for one with no permissions, and writes it back without them the next time it is used. Optional in effect: 0.9.0 reads both forms, and a token may do the same before and after (`account:write` doesn't manage groups in 0.9.0, in either form). Each token is one conditional write, so a pass cut short is finished by the next. At startup only on a bucket no earlier release has served, such as a new one or an empty one a backup is restored into. |

A bucket that 0.7.0 has run on therefore has one contract migration pending
after the update to 0.8.0, and a fresh one has none. One that 0.8.0 has run on
has `token-permissions` pending after the update to 0.9.0, and so does a bucket
that a backup of 0.8.0 was restored into.

The floor of 0.8.0 is raised without that migration too: storing a pack, an LFS
object or a release file in the new format records floor 4 first, and so does a
server that starts with `[artifacts]`, whose module writes on its own. Until the
first of those, 0.7.0 can be started again on the bucket; from then on it refuses
to, and the way back is a replica or a copy of the bucket made by 0.7.0. A backup
of 0.8.0 to that replica, a scheduled one included, would raise its floor too, so
it fails with nothing written there unless it is run with
`gitquarry backup --raise-replica-floor`. See [Rollback blocked by the reader floor](self-update-concept.md#rollback-blocked-by-the-reader-floor).

The floor of 0.9.0 is raised without its migration too: making an API token, or
editing one, records floor 5 before the token is stored. So does the first question
asked on an issue, the first time logged on one or estimated for it, or the first
issue filed or marked as confidential, once the
tracker finds nothing else against it: a refused one raises nothing. Using a token
of 0.8.0, or renewing it with itself, leaves it in the form it had, and tokens for git over chosen repositories are stored as 0.8.0 does, so neither raises it. Editing any token
to expire sooner does, and so does renewing a token with another that expires:
0.8.0 would drop the date it can't be renewed past. Until the first API token is
made or edited, a question is asked on an issue, time is logged on one or estimated for it, an issue is made confidential, a token is made to expire sooner or renewed by another, or the
contract step runs on a bucket that has any, 0.8.0 can be started again on the
bucket; from then on it refuses to. The replica made by 0.8.0 is protected in
the same way as above, also from a token stored while a backup is under way:
that one is withheld and the backup reports it.

A change of the time estimate leaves a new kind of event on the issue. It is only ever
written after an estimate, so never below floor 5. A process of 0.8.0 that was already
running reads it as a change it can't name, as it does any kind it doesn't know: its page
says who changed the issue and when, and not what.

From 0.9.0 on, who follows an issue and what each account was told of are kept in
objects of their own (`repos/<uid>/issues/<n>/subscribers.json` and
`.conf/inbox/<uid>.json`). This raises no floor: 0.8.0 reads neither and its writes
leave them as they are. It tells nobody of anything, and an account it deletes leaves
its inbox behind, which no other account ever gets.

From 0.9.0 on, issues, merge requests, their comments, required reviewers and LFS
locks store the account behind each name. This raises no floor: 0.8.0 ignores it, and
goes by the name alone as it always did. What 0.8.0 writes or rewrites loses it, and
0.9.0 then treats that record as one from before.

From 0.9.0 on, whose a repo is comes from the owner in its config and not from its
name. Nothing new is stored, so this raises no floor either: 0.8.0 still lets
in whoever has the namespace, and a repo edited or renamed there on the web is given
to them, which 0.9.0 then goes by.

From 0.9.0 on an account stores when it was created, and one from before may store
since when an operator [vouches for it](operations.md#accounts-from-before-090). Neither
raises the floor: 0.8.0 ignores both, and drops them from an account it writes, as on a
change of password or a sign-in with a code. The account then counts again as one of
which nothing is known, which gives it less and nobody more. Vouch for it again once
no 0.8.0 process is left; a creation date lost that way is not recovered,
but can be vouched for.

From 0.9.0 on, a federation token stores the account that made it (`owner_uid`), and
opens nothing while its username is another account's. One stored without it, which is
every one made by 0.8.0 or earlier, **stops working in 0.9.0**: nothing says which
account made it. It stays in the list of tokens of its username, marked as no longer
working, until it is revoked, and has to be created again and given to whatever used
it. No migration fills the account in, since it could only guess it by the name. This
raises no floor: 0.8.0 ignores the field and lets a token of 0.9.0 in by the username
alone, as it does its own. It also drops the field from each token it lets in, which
0.9.0 then refuses.

A token with `account:write` manages its owner's groups in 0.8.0 and not in
0.9.0, which reads it as `groups:read` whether or not the migration has run.
Going back to 0.8.0 while that is still possible gives it that again. Builds
between the two stored such a token with `groups:write`, and the groups it was
over in the field `groups`; 0.9.0 stores them in `groups_in`, and takes a token
that has the old field for one that only reads them, on every read. Such a build
finds no groups in a token 0.9.0 has written.

## The `compat:` declaration

Every `tag-changelog/vX.Y.Z.md` from v0.7.0 on declares how it relates to
the release before it, in one line:

```
compat: rolling
```

or

```
compat: stop-the-world
```

- The line is exactly `compat: ` followed by `rolling` or `stop-the-world`
  (lowercase, one space, trailing whitespace ignored).
- It is the first non-blank line that isn't a Markdown heading: right under
  `# vX.Y.Z`. The reason goes in the paragraph after it.
- No other line of the file starts with `compat:`, not even an equal one.
- Checked by `crates/gitquarry-webui/tests/pages/webui_changelog.rs` for every
  release from v0.7.0 on, through `gitquarry_core::migrations::compat::declared`.

A release is **stop-the-world** when any of these holds against the
previous release, and **rolling** otherwise:

- It writes a stored shape the previous release can't read (rule 1 broken),
  or the previous release would misread one (an ignored field that changes
  meaning).
- It needs a contract migration applied before it serves, or ships one that
  waits and the next release depends on it being applied.
- It raises the reader floor above the previous release's data revision.
- It changes a wire contract the previous release speaks: `ssh`/HTTP git
  protocol behaviour clients depend on, or `WIRE_PROTOCOL_VERSION` and the
  loopback contracts between core and its modules (kb #315).

Declaring `stop-the-world` is never wrong, only slower; declaring `rolling`
wrongly is the failure this exists to prevent.

v0.7.0 declares `stop-the-world` against v0.6.1: 0.6.1 can't decode a
`RepoConfig` with `Visibility::Unlisted`, and it ignores
`PersonalAccessToken.api`, so it would accept an API token minted on 0.7.0
as a git token; it drops the tracker, board and mirror fields 0.7.0 adds
when it rewrites those objects and misreads the records under
`repos/<uid>/mirrors/<id>/`; core, `gitquarry-tracker` and
`gitquarry-artifacts` must also run the same release.

v0.8.0 declares `stop-the-world` against v0.7.0: it stores packs, LFS objects,
release files and packages in a format 0.7.0 can't read, so a fetch served by
0.7.0 after a push to 0.8.0 would fail.

v0.9.0 has to declare `stop-the-world` against v0.8.0: it stores API tokens in a
form that 0.8.0 reads as having no permissions and destroys when the token is
used. The reader floor stops 0.8.0 from starting on such a bucket, not a process
of it that was already running. The loopback contract with the modules changed
too (`WIRE_PROTOCOL_VERSION` 3; `gitquarry-artifacts` sends core the uid of the
account and that of the API token with every permission question, and `gitquarry-federation` that of the account
that made the token, or that asked for a fork), so a module of 0.8.0 is refused. `PREVIOUS_RELEASE_REVISION` goes to 4 when that
release is cut.

## `gitquarry release-compat`

For the deploy script (kb #309), which must not parse Markdown:

```
gitquarry release-compat tag-changelog/v0.8.0.md
```

| Exit | Meaning | stdout |
|---|---|---|
| 0 | valid declaration | `rolling` or `stop-the-world`, and a newline |
| 1 | file read; declaration missing, repeated, misplaced or with an unknown value | empty |
| 2 | bad arguments, or the file can't be read as UTF-8 | empty |

A one-line reason goes to stderr on 1 and 2. It needs neither a config nor
the bucket.

## Proposed CLAUDE.md addition (Versioning section)

For the owner to apply; not applied by kb #302.

```markdown
- Every release's `tag-changelog/vX.Y.Z.md` declares, as the first line
  under its title, `compat: rolling` or `compat: stop-the-world` against
  the previous release, with the reason in the next paragraph
  (`docs/release-compat.md`; checked by `webui_changelog.rs`, read by the
  deploy script through `gitquarry release-compat`). Stop-the-world when
  it writes a shape the previous release can't read, needs a contract
  migration, raises the reader floor above the previous release's data
  revision, or changes a wire contract.
- A new enum variant or stored format ships read-only first (release N
  reads it, never writes it) and is written from N+1.
- Every `Migration` declares its `Phase`: `Expand` if the previous release
  keeps reading and writing correctly after it, `Contract` otherwise.
  Contract migrations run only through `gitquarry migrate --contract
  --apply --previous-release-retired`. When cutting a release, set
  `PREVIOUS_RELEASE_REVISION` to the previous release's data revision.
```
