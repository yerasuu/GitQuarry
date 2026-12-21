# Object format (SHA-1 and SHA-256), TLS and post-quantum

Choosing a repo's object format, and the TLS and post-quantum notes. See also [post-quantum.md](post-quantum.md).

[Back to the README](../README.md)

A repo's hash algorithm is fixed when it is created, and a SHA-1 and a
SHA-256 repo can't push to or fetch from each other. New repos are SHA-1,
whatever `init.defaultObjectFormat` the server's git has (git 3.0 makes
SHA-256 its default). A repo whose bucket data is already SHA-256 stays
SHA-256: its local mirror is always rebuilt in the format of its stored refs
and packs. Pushing from a SHA-256 clone into a SHA-1 repo is refused by git
itself with `fatal: the receiving end does not support this repository's hash
algorithm`.

An external mirror between a SHA-256 repo and a SHA-1 target (an empty target
counts as SHA-1) never pushes or pulls: it records `this repo uses sha256
object format and <provider> only accepts sha1` as its error, shown in the
mirrors tab. Forge repos are SHA-1 unless created as SHA-256, which
[GitHub](https://blog.github.com/changelog/2026-12-03-sha-256-git-repositories-are-now-in-public-preview/)
offers as a preview,
[GitLab](https://about.gitlab.com/blog/gitlab-now-supports-sha256-repositories/)
as an experiment and [Forgejo](https://forgejo.org/2024-04-release-v7-0/) or
[Gitea](https://docs.gitea.com/administration/config-cheat-sheet/) per repo.

There is no in-place conversion. To turn a SHA-256 repo into SHA-1, rebuild
its history in a new repo:

```sh
git clone --mirror ssh://git@host:2222/owner/repo.git old.git   # stays sha256
git init --bare --object-format=sha1 new.git
git -C old.git fast-export --all --signed-tags=strip --signed-commits=strip \
    --tag-of-filtered-object=rewrite | git -C new.git fast-import
git -C new.git fsck --full
# create an empty repo on gitquarry, e.g. owner/repo-sha1, then:
git -C new.git push --mirror ssh://git@host:2222/owner/repo-sha1.git
```

`git clone` has no option to change the format; only
[`fast-export`](https://git-scm.com/docs/git-fast-export) piped into
[`fast-import`](https://git-scm.com/docs/git-fast-import) rewrites it. File
contents, authors, dates and messages are kept, but every commit and tag id
changes, so commit links, merge request heads, other clones and the external
mirrors' last-synced state all name ids the new repo doesn't have: everyone
re-clones. Commit and tag signatures are dropped (they signed the old ids) and
annotated tags come back unsigned. A repo with submodules can't be converted
this way: its gitlinks hold SHA-256 ids, which `fast-import` rejects in a
SHA-1 repo. Once the copy is checked, rename the old repo out of the way and
the new one into its name, then point the external mirror at a SHA-1 target.

## TLS and post-quantum

Outbound TLS (S3, OIDC, federation peers, forge APIs) runs on rustls with the
aws-lc-rs provider, which every binary installs as the process default at
startup and logs. It offers the hybrid X25519MLKEM768 key exchange
([RFC 10024](https://www.rfc-editor.org/rfc/rfc10024)) first and falls back to
classical X25519, P-256 and P-384 for servers without it; post-quantum is
preferred, never required. Inbound TLS is the reverse proxy's, so whether
browsers and git clients get a hybrid key exchange is the operator's choice
there.

The threat model, what to configure in the proxy and how to verify each hop are in
[post-quantum.md](post-quantum.md).

