//! What `gitquarry token --help` says.

pub(super) const USAGE: &str = "\
usage:
  gitquarry token create --user NAME --label TEXT [--repo OWNER/NAME:PERMISSION]...
                         [--group NAMESPACE:PERMISSION]... [--path OWNER/NAME:PATH]...
                         [--permission RESOURCE:LEVEL]... [--use USE]
                         [--create-in NAMESPACE]... [--add-created]
                         [--packages-in NAMESPACE]... [--packages-anywhere]
                         [--groups-in GROUP]... [--groups-anywhere]
                         [--expires-days N | --no-expiry] [--bucket NAME]
                         (--out FILE | --copy | --show)
  gitquarry token edit UID --user NAME [--label TEXT] [--repo OWNER/NAME:PERMISSION]...
                       [--group NAMESPACE:PERMISSION]... [--add-group NAMESPACE:PERMISSION]...
                       [--path OWNER/NAME:PATH]... [--whole-repo OWNER/NAME]...
                       [--permission RESOURCE:LEVEL]... [--remove-permission RESOURCE:LEVEL]...
                       [--create-in NAMESPACE]... [--add-created]
                       [--packages-in NAMESPACE]... [--packages-anywhere]
                       [--groups-in GROUP]... [--groups-anywhere]
                       [--expires-days N | --no-expiry] [--yes] [--bucket NAME]
  gitquarry token renew UID --user NAME [--expires-days N] [--bucket NAME]
  gitquarry token list --user NAME [--bucket NAME]
  gitquarry token revoke UID --user NAME [--bucket NAME]
Each of them also takes [--config PATH].

Manages an account's personal access tokens, as its own /_account/pat page
does. `create` gives the token out only this once, to where --out, --copy or
--show says, and creates nothing without one of them. `edit` and `renew` keep
the token itself, so what uses it goes on working.

Without --permission or --use it is a git token, for clone and push over HTTP;
with them, an API token, for gq, /_api/v1 and /_packages. A token gives no more
than the account has: it only closes things off. The permissions, where `write`
includes `read`:
  on the repos of --repo and --group
    contents:read, contents:write              code and history; commits
    refs:write                                 create and delete branches and tags
    merge_requests:read, merge_requests:write  read; open, comment and review
    merge:write                                merge
    releases:read, releases:write              download; publish and delete
    issues:read, issues:write                  issues, board and milestones
    confidential_issues:read,                  with issues: the confidential ones too;
      confidential_issues:write                  change them
    fork:write                                 fork
    settings:write                             description, visibility, archived
    rules:write                                default branch, protections, reviewers, topics
    tracker_settings:write                     labels, board columns; with issues:write and
                                               confidential_issues:write: states, priorities, kinds
    webhooks:read, webhooks:write              list; delete
    members:read, members:write                who was given access; up to developer
  held where told below
    repo:create                                create empty repos
    packages:read, packages:write              download; publish and delete
    groups:read, groups:write                  see; manage subgroups and members
  on the account
    profile:read, profile:write                profile and preferences
    tokens:read, tokens:write                  list; revoke, renew and edit
  on the instance, only for an instance admin's token
    admin_users:read, admin_users:write
    admin_groups:read, admin_groups:write
    admin_tokens:read, admin_tokens:write
    admin_audit:read

--repo names a repo the account can open and the most the token may do in
it: reporter to read, developer to read and write, maintainer or owner for
its settings too. --group does the same for every repo of a group or of the
account's own namespace, those to come and those of subgroups included. A git
token needs at least one of them, and so does a permission on repos, unless the
token only works on the repos it creates (--add-created).

--path confines an API token to part of a repo also named with --repo: a
directory and all it holds, or one file, from the repo's root and with no
leading /. Without it the token reaches the whole repo.

--create-in keeps repo:create to one of those namespaces, by name: the
account's own, or a group with those inside it. Repeat it for more; without it
all of them count, those to come included. --add-created lets the token add the
repos it creates or forks to itself ('gq token add-repo').

--packages-in keeps the packages permissions to one of those namespaces, by
name: the account's own, or a group it is a member of with those inside it.
--packages-anywhere holds them over all of them instead, those to come
included. --groups-in and --groups-anywhere say the same of the groups
permissions. A permission of these needs one or the other.

--use fills in the permissions of a usual token, and takes no --permission.
Where it holds them is still to be said:
  clone     git token to clone and push (--repo or --group, developer)
  ci        git token to clone only (--repo or --group, reporter)
  gq        gq or an agent: contents, merge requests and issues
  create    create repos, and nothing else
  agent     an agent that creates repos and works on them; also agent-create
  packages  publish packages (--packages-in)
  review    read code and review
  release   publish releases

A token lives 90 days unless told otherwise, or 30 with settings:write,
repo:create, groups:write, confidential_issues or an admin_* one, and never
longer than `[api]` allows: max_token_lifetime_days (365),
max_sensitive_token_lifetime_days (90) with the first four, and
max_admin_token_lifetime_days (30) with admin_*.
--no-expiry needs the first set to 0, and none of those permissions.

An account has at most 100 tokens: `create` is refused until one is revoked. An
expired one counts too, until the server deletes it 90 days after it expired.

`edit` changes what is given and leaves the rest. Any --repo, --group or
--permission takes the place of all the token has of that kind; --add-group
adds one, and --remove-permission takes a resource off, both levels of it. A
permission the token already has stays held where it was; one it gets needs to
be told where, as in `create`. --path takes the place of a repo's own paths,
and --whole-repo lifts them. --expires-days counts from now, up to the same
maxima, and never goes past max_token_lifetime_days after the token was
created. A token that already lasts longer than its maximum keeps its expiry
until an edit gives it more, which brings the expiry forward. A git token
stays one, and an expired token can't be edited. An edit that gives the token
more than it has, or more time, needs --yes: whoever may have copied it gets
that too.

`renew` sets the expiry to N days from now (default as for a new token), under
the same maxima and never past the token's creation plus its maximum, nor past
a date an earlier edit cut it to. An expired token is never renewed, nor one
with admin_* permissions whose owner isn't an instance admin any more.

--scope NAME takes the names of releases up to 0.8.0 (repo:read, repo:write,
repo:merge, repo:admin, tracker:read, tracker:write, account:read,
account:write, admin:read, admin:write, packages:*, repo:create) instead of
--permission, with a warning. It goes away in 0.10.0.

Examples (each `create` also takes --out FILE, --copy or --show):
  clone and push
    gitquarry token create --user alice --label laptop --repo alice/proj:developer
  read-only CI
    gitquarry token create --user alice --label ci --use ci --repo alice/proj:reporter
  only create repos, naming none
    gitquarry token create --user alice --label new --permission repo:create
  create repos in one group only
    gitquarry token create --user alice --label new --permission repo:create \\
      --create-in team
  an agent on a whole group, its future repos included
    gitquarry token create --user alice --label agent --group team:developer \\
      --permission contents:write --permission issues:write
  review two repos
    gitquarry token create --user alice --label review --repo team/web:reporter \\
      --permission contents:read --permission merge_requests:write
  publish one group's packages
    gitquarry token create --user alice --label npm --permission packages:write \\
      --packages-in team
  an agent that creates its own repos and works on them
    gitquarry token create --user alice --label agent --use agent-create
  take a permission off, then let it read a group too
    gitquarry token edit UID --user alice --remove-permission contents:write
    gitquarry token edit UID --user alice --add-group team:reporter --yes
  renew it
    gitquarry token renew UID --user alice";
