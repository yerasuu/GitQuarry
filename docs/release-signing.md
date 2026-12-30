# Release signing and provenance (kb #307)

The self-deploy chain (kb #294) installs whatever release it is handed, so
the deploy must be able to tell a release the owner approved from one a
compromised CI, mirror or bucket produced. This document is the process,
what each piece proves, and what it leaves open.

Scripts: `scripts/deploy/make-provenance.sh`, `scripts/deploy/sign-release.sh`
(owner's machine), `scripts/deploy/verify-release.sh` (deploy target).
Signers: `deploy/release-signers`. Tested by
`crates/gitquarry-server/tests/mirror/release_verify.rs`.

Based on [git verify-tag](https://git-scm.com/docs/git-verify-tag),
[git config: gpg.ssh.allowedSignersFile, gpg.minTrustLevel](https://git-scm.com/docs/git-config)
and [ssh-keygen(1): -Y sign, -Y verify, -Y find-principals, ALLOWED SIGNERS](https://man.openbsd.org/ssh-keygen).

## The release dir

A release is one flat directory:

| File | Made by | Content |
| --- | --- | --- |
| artifacts (`gitquarry`, an image archive, an SBOM, ...) | the build | anything; names limited to `[A-Za-z0-9._+-]`, not starting with `.` or `-` |
| `provenance.txt` | `make-provenance.sh`, where the build ran | the record below |
| `SHA256SUMS` | `sign-release.sh` | `<sha256>  <name>` for every file above, in `sha256sum` format |
| `SHA256SUMS.sig` | `sign-release.sh` | the owner's `ssh-keygen -Y sign` of `SHA256SUMS`, namespace `gitquarry-release-vX.Y.Z` |

The `gq` client is published by another workflow, on its own time, and has its
own dir and its own signature, so that neither release waits for the other:

| File | Made by | Content |
| --- | --- | --- |
| `gq-X.Y.Z-<target>.tar.gz` | `gq-release.yml` | one binary per target |
| `gq-SHA256SUMS` | `gq-release.yml` | `<sha256>  <name>` for every tarball; signed as published |
| `gq-SHA256SUMS.sig` | `sign-release.sh --component gq` | the owner's signature of it, namespace `gitquarry-release-vX.Y.Z-gq` |

It has no provenance record: the signature ties the files to the version, and
the CI attestation, checked before signing, to the commit.

### Provenance record

`provenance.txt`, one `key: value` per line, each key exactly once:

```
format: gitquarry-provenance 1
tag: v0.8.0
commit: <40-hex sha the tag points at>
base-image: rust@sha256:<64 hex>
rustc: rustc 1.98.0 (... )
cargo-lock-sha256: <sha256 of Cargo.lock at that commit>
```

- `commit` and `cargo-lock-sha256` are read from the tag
  (`refs/tags/vX.Y.Z^{commit}`), never the working tree.
- `base-image` must be pinned by digest: `rust:1.98-bookworm` names whatever
  the registry serves today. Take it from the builder (`docker buildx` or
  `docker inspect --format '{{index .RepoDigests 0}}' rust:1.98-bookworm`).
- `rustc` defaults to the local `rustc --version`; pass the builder's with
  `--rustc` when the build ran in a container.
- `verify-release.sh` reads `format`, `tag` and `commit`; the other lines are
  the record a human or a rebuild compares against. A new key needs no new
  format; changing the meaning of one does (`format: gitquarry-provenance 2`).

## Process

1. **Tag.** The owner signs `vX.Y.Z` as today (CLAUDE.md, Versioning), with
   an SSH key listed in `deploy/release-signers`:
   `git -c gpg.format=ssh -c user.signingkey="$HOME/.ssh/release_key.pub" tag -s vX.Y.Z`.
2. **Build.** CI (or the owner) builds from the tag, writes the artifacts to
   a release dir and runs
   `make-provenance.sh --repo . --tag vX.Y.Z --base-image IMAGE@sha256:HEX --out DIR/provenance.txt`.
   CI may also publish a `SHA256SUMS`; it is not trusted, only compared.
3. **Approve.** The owner downloads the release and moves `gq`'s files to
   their own dir (`mkdir GQDIR && mv DIR/gq-* GQDIR/`), so that everything
   published is in one of the two; a `gq-*` file left in `DIR` is refused.
   On his own machine:
   ```sh
   scripts/deploy/sign-release.sh --release-dir DIR --tag vX.Y.Z --repo . \
       --key ~/.ssh/release_key --signers deploy/release-signers
   ```
   It refuses a `provenance.txt` for another tag, and a CI `SHA256SUMS` that
   doesn't list exactly the files there (`provenance.txt` aside, which CI
   doesn't publish yet); it writes `SHA256SUMS` and `SHA256SUMS.sig`
   and then runs `verify-release.sh` on the result, so a key missing from
   the list or a tag at the wrong commit shows up here, not at deploy time.
   Read `provenance.txt` before signing: the signature is the owner's word
   that this build came from that tag.
4. **Approve `gq`.** Once `gq-release` has finished, before or after step 3;
   if it failed, the server's signature doesn't wait for it. Check first that
   each tarball was built from the tag, then sign, and publish the signature:
   ```sh
   gh release download vX.Y.Z --repo yerasuu/GitQuarry --pattern 'gq-*' --dir GQDIR   # unless moved in step 3
   for f in GQDIR/gq-*.tar.gz; do
       gh attestation verify "$f" --repo yerasuu/GitQuarry \
           --signer-workflow yerasuu/GitQuarry/.github/workflows/gq-release.yml \
           --source-digest "$(git rev-parse 'vX.Y.Z^{commit}')" || break
   done
   scripts/deploy/sign-release.sh --component gq --release-dir GQDIR --tag vX.Y.Z --repo . \
       --key ~/.ssh/release_key --signers deploy/release-signers
   gh release upload vX.Y.Z --repo yerasuu/GitQuarry GQDIR/gq-SHA256SUMS.sig
   ```
   Don't sign if the loop stops on an error. The script refuses a missing
   `gq-SHA256SUMS`, one that doesn't list exactly the files there, and any
   file that isn't `gq-*`. If a re-run of the workflow publishes different
   files later, the old signature stops verifying: sign again.
5. **Deploy.** The target runs `verify-release.sh` before it stops, pulls,
   migrates or starts anything (contract below). Any failure aborts the
   deploy with the old release untouched.

## What `verify-release.sh` checks

In this order, stopping at the first failure:

1. **Tag.** `refs/tags/vX.Y.Z` exists in `--repo`, is an annotated tag whose
   object names `vX.Y.Z`, carries an SSH signature (a GPG one is refused:
   the deploy host's keyring is not the signers list), and `git verify-tag`
   accepts it with `gpg.ssh.allowedSignersFile` = the signers list,
   `gpg.minTrustLevel=fully` (a key outside the list is refused even on a
   git that would print "Good signature" for it) and `gpg.ssh.program` forced
   to `ssh-keygen`. The caller's and system git config are ignored.
2. **Sums signature.** `ssh-keygen -Y find-principals` finds the signer of
   `SHA256SUMS.sig` in the list, and `ssh-keygen -Y verify` accepts it in
   the namespace `gitquarry-release-vX.Y.Z`. The version is in the
   namespace, so the owner's signature of v0.7.0 never verifies as v0.8.0,
   even over identical bytes.
3. **Files.** `SHA256SUMS` is well formed (no duplicates, no paths), every
   listed file is a regular file with that hash, and the dir holds no file
   it doesn't list.
4. **Provenance.** `provenance.txt` is listed (so step 3 covered it), has
   exactly one `format`, `tag` and `commit`, its `tag` is `vX.Y.Z`, and the
   tag points at its `commit`.

With `--component gq` it checks the tag, `gq-SHA256SUMS` and the files the
same way, in the namespace `gitquarry-release-vX.Y.Z-gq`, and skips step 4.
It needs every `gq` file of the release; a user with one tarball follows
[the client's docs](cli.md) instead.

The script only reads: no fetch, no write outside its own temp dir.

## Contract for the deploy script (kb #309)

```sh
scripts/deploy/verify-release.sh --release-dir DIR --tag vX.Y.Z \
    --repo GITDIR --signers FILE
```

| Exit | Meaning | Output |
| --- | --- | --- |
| 0 | every check passed | stdout: `verify-release: OK vX.Y.Z commit <sha>` |
| 1 | a check failed; the deploy must abort | stderr: one line `verify-release: FAIL <reason>` |
| 2 | usage error (missing or malformed argument, missing tool); nothing was checked | stderr: one line |

- `--tag` must be `vMAJOR.MINOR.PATCH`.
- `--component` stays at its default, `server`: a deploy installs no `gq`, and
  a `gq-*` file in the release dir fails the verification.
- `--repo` is a git dir that already has the tag (the deploy fetches it
  first: `git fetch origin tag vX.Y.Z`); a relative `--signers` is resolved
  against the current directory.
- `--signers` must come from the **running** release's checkout or an
  operator-managed path, never from the release being installed: otherwise
  a release could add its own signer.
- Verify a copy only the deploy user can write (download into a fresh
  `mktemp -d`, verify, then install from that same dir): a file swapped
  between the check and its use is not covered.
- Needs a `git` that verifies SSH signatures (`gpg.format=ssh`), an
  `ssh-keygen` with `-Y find-principals` and `-Y verify`, and `sha256sum`
  or `shasum`. Tested with git 2.56 and OpenSSH 10.6.

## Trust model

- **Trusted:** the owner's release key, which lives on his machine (or a
  hardware token) and is never given to CI; the signers list on the target;
  `git`, `ssh-keygen` and the OS of the target.
- **Not trusted:** CI, its runners and secrets; the registry and the
  storage the release dir is downloaded from; the network; the git remote
  the tag is fetched from.
- **What follows:** a compromised CI can build anything and publish it, but
  it cannot produce a `SHA256SUMS.sig` that verifies, so it cannot deploy.
  It cannot move a release to another commit either: the tag is signed and
  must point at the commit the signed provenance names. Replaying an old,
  genuinely signed release under a new version fails the namespace. Serving
  an old release under its own version is a rollback, which the deploy
  decides with `gitquarry release-compat` (docs/release-compat.md), not this
  script.

## Key rotation

- **Add a key:** append its line to `deploy/release-signers`
  (`principal namespaces="git,gitquarry-release-v*" ssh-ed25519 AAAA...`),
  release it under a tag signed by a key already in the list; targets
  trust the new key once they run a release that carries the new list.
  Releasing with the new key before that fails verification on the targets.
- **Retire a key:** add the new key first (above), release, then remove the
  old line in a later release. Releases signed only by the old key stop
  verifying once the target runs that list.
- **Compromised key:** remove its line on every target by hand (the
  operator-managed copy), then release the updated list signed by the
  remaining key. The `valid-after`/`valid-before` options of the
  allowed-signers format can bound a key in time; for the sums signature
  `ssh-keygen -Y verify` checks them against the current time.

## Rebuilding a release

A release carries `gitquarry-X.Y.Z-vendor.tar.gz`: every dependency source
`Cargo.lock` pins, `s3db` included. With it and a checkout of the tag, a build
doesn't need crates.io. In the `rust:` image the
builder stage of `deploy/Dockerfile` names (the toolchain, C
compiler and libc are all part of the sha256):

```sh
mkdir -p target/vendor-bundle
tar -xzf gitquarry-X.Y.Z-vendor.tar.gz -C target/vendor-bundle
scripts/release-build.sh --vendor target/vendor-bundle
sha256sum target/release/gitquarry   # equals the one in the release tarball
```

The image builds from the same sources, given the builder's base image is
already present or pullable:

```sh
docker build -f deploy/Dockerfile \
    --build-context vendor=target/vendor-bundle \
    --build-arg SOURCE_DATE_EPOCH="$(git log -1 --format=%ct)" .
```

Its runtime stage still needs Debian's apt mirrors, and installs whatever they
serve that day, so the image digest is not reproducible; the binaries in it
are built from pinned inputs.

`scripts/check-reproducible.sh` builds twice and compares;
`--against DIR` compares one build with the binaries in `DIR`, such as an
unpacked release tarball. Without arguments it covers the server; add
`-p gitquarry-cli --target <target>` for `gq`. `scripts/vendor.sh DIR` makes the same bundle from
any checkout while the dependencies are still reachable.

`gq` is rebuilt the same way, from the same vendor archive (a release asset of
the server's workflow; `scripts/vendor.sh` remakes it):

```sh
scripts/release-build.sh --vendor target/vendor-bundle -p gitquarry-cli --target <target>
```

On Linux use the image above. On macOS and Windows the Xcode or MSVC version of
the CI runner is part of the sha256 and isn't pinned.

## Not covered

- **Rebuild on verify.** `verify-release.sh` does not rebuild the artifact
  to check it matches the commit; the owner's signature vouches for the
  build. The release workflow's `reproducible` job and the steps above are
  separate, manual evidence.
- **The owner's machine or key.** A stolen release key can sign anything.
  Keep it with a passphrase or on a hardware token (`ed25519-sk`).
- **Image digests at runtime.** An image archive is covered if it is a file
  of the release dir; pulling `image:tag` from a registry at deploy time is
  not. Load the verified archive, or pull by the digest it records.
- **Freshness.** An old valid release under its own tag verifies; refusing a
  downgrade is the deploy's rollback policy.
- **SBOM content.** The SBOM is signed like any artifact, not analysed.
- **Revocation lists.** No `gpg.ssh.revocationFile`; removing a key from the
  list is the revocation.
- **CI changes.** No workflow publishes a release dir yet; that is kb #309.
