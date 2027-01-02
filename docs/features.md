# Features

The full feature list of GitQuarry as published in 0.7.0. The README carries the short version.

[Back to the README](../README.md)

- **Git hosting on object storage** — multi-repo, one repo per requested path
  under the bucket's `repos/` prefix. Real `git upload-pack`/`receive-pack`
  are exec'd, so protocol negotiation stays git's; concurrent pushes are
  resolved with compare-and-swap on the refs object. Git LFS (batch API,
  locks), instance-signed merge commits, CODEOWNERS.
- **Two transports, no surprises** — `ssh://` with pubkey auth and git
  smart-HTTP with basic auth, both on the same per-repo permission model.
  ssh takes post-quantum hybrid keys (`ssh-mldsa44-ed25519`, OpenSSH 10.6 or
  later) as user and host keys, next to the classical ones.
  There is no `git://` daemon and no direct-to-bucket remote helper.
- **Encrypted at rest, always** — XChaCha20Poly1305 under an Argon2id-derived
  per-bucket key. Mandatory, with no opt-out; the storage provider sees object
  names and nothing else. Deleting a user, revoking a personal or federation
  access token, or unlinking a peer credential also purges the sealed copy the
  storage keeps of the deleted record, so no password hash, TOTP seed or token
  outlives its deletion. Copies left by deletions made before that purge stay
  until the next deletion in the same collection (for peer credentials and
  mirrors, of the same user or repo); `gitquarry fsck --archived-credentials`
  counts them per collection without touching anything, and with `--apply`
  forgets them and counts again, exiting 1 if any copy is left.
- **Web UI** — summary, refs, tree, blob with syntax highlighting, log, commit
  diff, compare, blame, stats, activity feed, releases with assets, per-repo
  settings. Markdown with fenced highlighting and GitHub-style alerts, where
  `#N` links issue N and `!N` merge request N of the same repo (only
  `closes #N` closes anything on merge); Atom feeds and patch/rawdiff/snapshot
  exports; light/dark themes; English and Spanish. Server-rendered, with
  JavaScript as progressive enhancement only. `[web] enabled = false` turns it
  off and leaves git, the API and the server's commands.
- **Merge requests** — reviews, inline comments, required reviewers, merge /
  squash / rebase / fast-forward, and conflict reports that hand you the
  commands to resolve locally. With the tracker on, a merged MR closes the
  issues its title or description names (`closes #N`, `fixes #N`,
  `resolves #N`) only when it merges into the default branch, as on GitHub;
  the repo's settings (required reviewers page) can make a merge into any
  branch close them too. A merge request can also be linked to issues by hand,
  each with whether the merge closes it; that choice stands above the text, and
  the link shows on both pages. A guest's approval doesn't count for them. A
  required reviewer who loses access to the repo, or is left as a guest,
  still blocks its merges: the refusal and that page
  (`?view=settings_reviewers`, open to the repo's owners and maintainers) name
  them, and removing them from the list lifts the block. The refusal also
  names whoever `CODEOWNERS` asks for without having access: grant it or
  change the file. A new account with the name of a deleted required reviewer
  doesn't approve in its place until the name is taken off the list and added
  again. `CODEOWNERS` only has names: change it when one of its people leaves.
- **Authors and deleted accounts** — what an author may do with no other role
  (edit or close an issue or a merge request, ask on an issue, edit
  or delete a comment, release an LFS lock without forcing it) belongs to the
  account, not to its name, so whoever takes the name of a deleted account
  gets none of it. What was written before 0.9.0 recorded only the name: it is
  the author's if their account is known to be older, and accounts created
  before 0.9.0 have no known date, so their authors need a developer to edit
  or close those, and nobody can edit those comments, only a developer delete them,
  until an operator [vouches for the account](operations.md#accounts-from-before-090).
- **Repos and deleted accounts** — a repo belongs to the account or group on
  record as its owner, not to whoever has the name before the `/`, so an
  account or group that takes the name of a deleted one gets none of its
  repos: not through git, the API or the web. Editing or renaming a repo
  doesn't change whose it is. Deleting a subgroup gives its repos to the group
  it was in. A few repos have no owner on record (made by very old versions, or
  given a new config with `recreate-repo-config`): such a repo is its
  namespace's account's only if that account is known to be older or was vouched for, and never a
  group's. Otherwise only admins and people given access to the repo itself
  reach it, until an admin gives it to whoever has the name with
  [`gitquarry repo move OWNER/NAME OWNER/NAME`](operations.md).
  `gitquarry repos list --no-owner` lists them.
- **Accounts and permissions** — SSH keys, password and OIDC login, passkeys
  (a physical security key, or the device, a password manager or wallet, or
  a phone) to sign in alone or in place of the code, TOTP two-factor with
  recovery codes, personal access tokens, GPG keys, groups with direct
  members and nested subgroups, a five-tier permission ladder
  (guest/reporter/developer/maintainer/owner), and public/limited/private/
  unlisted repo visibility. Setting a password or 2FA, adding a key or a
  passkey, removing a passkey and changing the primary email in the web ask to
  confirm who is there: with the password or a 2FA code, or, for an account
  with neither, with a passkey or a new sign-in through OIDC. So does an
  administrator on `/_users`, with their own, to add a user or to change
  anyone's password, 2FA, email, SSH keys, permissions or administrator and
  moderator flags, or to delete a user or a group, and so does whoever gives or takes away a role in a group, changes a
  permission on a repo or changes the instance's OIDC provider, its
  backup settings or the instances it is linked to (banning one isn't asked), or starts a backup. On a repo it is
  also asked to change its visibility, unarchive it (its mirrors resume; archiving
  it isn't asked), delete it, restore it or purge it once deleted, move it, add or edit a webhook, rotate its
  secret or redeliver, and to add, edit or run a mirror or a publish mirror or
  force a mirror's ref; deleting any of them isn't. A 2FA code works
  once, for signing in or for confirming. An account with
  none of them gets its first password from an administrator. An unlisted repo is left out of the index,
  search, profiles, group pages and federation, and its pages carry
  `noindex`, but anyone with its URL can read and clone it without signing
  in: its name can be guessed, so it is not a secret. A repo set to unlisted
  can't be read by an earlier version (its config fails to load), so set it
  back to another visibility before downgrading.
- **Repo management** — create, fork, star, watch, topics, archive, transfer
  between namespaces (the former address redirects readers to the new one, raw
  files, atom feeds and API lookups included, and refuses pushes, except an
  owner's push that may create a repo there), protected branches and tags,
  signed-commit enforcement, default-branch selection, and instance-wide search
  over filenames and commit messages.
- **External mirrors** — push to, pull from or sync both ways with GitHub,
  GitLab or Codeberg, optionally limited to branches matching glob patterns,
  with two-way merge request sync. Pulled refs pass the same checks as a
  push.
- **Federation (optional)** — a separate `gitquarry-federation` process for
  peer discovery, browsing and forking repos from other instances,
  cross-instance merge requests and fine-grained tokens.
- **Issues, boards and milestones (optional)** — a separate
  `gitquarry-tracker` process behind the repo pages, enabled by `[tracker]`.
  An issue page lists its subtasks with their progress, and the issues that
  block it or are related to it. An issue can be confidential: only the repo's
  developers, its author and its assignees see it. Whoever files it ticks a box;
  afterwards a developer changes it from the issue page, which first says what
  that shows or can't take back. From the issue page its author, its assignees
  and developers ask one person a question, who answers it there; open ones are
  marked in the list and on the board, and the list filters those put to you.
  Whoever is mentioned, assigned, asked or answered, or follows an issue, is
  told of it on a page of notifications, with a count in the header; each issue
  can be subscribed to or muted.
  Changing milestones, the board or other people's issues takes developer on the
  repo: an instance admin without it gets a 403 and isn't shown the forms, but may give
  themselves the role in the repo's settings.
- **Package registry (optional)** — a separate `gitquarry-artifacts` process
  serving raw files and an npm registry at `/_packages/<namespace>/...`, with
  per-owner quotas, deletes (`npm unpublish` or the API) and token scopes,
  enabled by `[artifacts]`.
- **Ops** — audit log, over the API too, `/_healthz`, `/_readyz` and `/_metrics`, server settings editable
  from the UI with conflict detection, scheduled backups (bucket replica plus
  config snapshots), automatic data migrations, idle- and size-based mirror
  eviction, graceful shutdown.

Storage drivers: S3, Cloudflare R2 and a local filesystem directory.
