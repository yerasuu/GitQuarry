# Artifacts (`gitquarry-artifacts` binary)

## Context

`gitquarry-artifacts` is the optional package registry: raw files and npm
packages in one content-addressed blob store, as a process of its own. It
follows the shape of `gitquarry-federation` and `gitquarry-tracker`: a lib plus
a bin, its own config file, its own storage backend and cipher on the same
bucket and passphrase as core, and core reached only over loopback HTTP.
`develop` and `master` carry it, enabled by `[artifacts]` in `gitquarry.toml`
and shipped as 0.7.0 (kb #233, which changes #24 for this module only).

It is also meant to hold CI build artifacts, but the CI runner (`gitquarry-ci`)
is not on this branch: `feature/cicd` stays parked, so nothing hands artifacts
over yet. This document says what is built and what is not.

## Architecture

```
npm / curl / browser ──> core public port ──/_packages/<ns>/...──> gitquarry-artifacts (loopback `listen`)
                          (webui::artifacts_proxy)                          │
                                ▲                                           │ POST /_internal/artifacts/namespace-permission
                                └──────── core `internal_bind` (artifacts_api) <──┘
                                                                    both sides: the shared `internal_token`
                                                    storage: the bucket core uses, prefix `artifacts/`
```

| Piece | Where | What it does |
|---|---|---|
| Binary and library | `crates/gitquarry-artifacts` | `config`, `core_client`, `state`, `validate`, `domain::package`, `storage::{blob,cas,package,quota,record}`, `web::{raw,npm,caller,error,files,idle_body}`. |
| Config | `gitquarry-artifacts.toml` (`gitquarry-artifacts.toml.example`) | Resolved `GITQUARRY_ARTIFACTS_CONFIG` > cwd > git root > user config dir; never merged with another file. Storage keys, `passphrase` (the bucket's), `listen` (must be loopback), `core_internal_url`, `internal_token`, and the limits below. |
| Core side of the link | `[artifacts]` in `gitquarry.toml` (`config::ArtifactsSection`) | `internal_bind`, `internal_token`, `artifacts_url`. Absent means off: `/_packages/*` answers 503 `artifacts_unavailable`. |
| Public surface | `gitquarry-webui` `webui::artifacts_proxy` | `/_packages/{*rest}` on the one public port; authenticates, drops client copies of the identity headers, forwards segment by segment (`webui::loopback_url`), streams bodies both ways with a 300 s idle timeout. |
| Permission lookup | `gitquarry-core` `artifacts_api` | `POST /_internal/artifacts/namespace-permission` answers yes or no through `access::effective_namespace_permission_for_user`; artifacts never sees a user's permission. |
| Wire types | `gitquarry-wire::artifacts` | `NamespaceOwner`, `PermissionLevel`, request and response of the permission call, and the header names. |

Artifacts opens no public port and authenticates nobody itself: it trusts the
identity headers only on a request that carries the internal token
(`web` module doc). The headers are `x-gitquarry-caller` (username; absent is
anonymous), `x-gitquarry-owner` (`user:<uid>` or `group:<uid>`),
`x-gitquarry-namespace` (the namespace's name, canonically percent-encoded;
required on publishes) and `x-gitquarry-npm-registry-url` (base for tarball
URLs). Core and artifacts must run the same release.

## Public surface

`/_packages/<namespace>/<format>/...`, `<namespace>` a username or a group
(a nested group's `/` as `%2F`):

- `raw`: `GET`/`HEAD`/`PUT /raw/<name>/<version>/<filename>`, optional
  `x-checksum-sha256`.
- `npm`: `GET`/`PUT /npm/<name>` (packument, `npm publish`) and
  `GET`/`HEAD /npm/<name>/-/<filename>` (tarball). A scoped name is the one
  segment `@scope%2fname`; `Accept: application/vnd.npm.install-v1+json` gets
  the abbreviated packument.

Versions are immutable. No route deletes a package or a version yet; the
storage layer can delete a package (its version records go, no quota is
refunded) and blobs are never deleted.

## Authorization

- Credential (decision #197): an API personal access token from
  `/_account/pat`, as `Authorization: Bearer`, with `packages:read` (download)
  or `packages:write` (publish, implies read). The token names no repo. A
  browser session counts when the request has no `Authorization`. Basic
  credentials are not taken.
- Effective permission is the lower of the token's ceiling
  (`ApiPrincipal::packages_ceiling`) and the owner's own tier over the
  namespace: `Reporter` to download, `Developer` to publish. A user is `Owner`
  of their own namespace; over a group, the highest role in its ancestor chain.
  There is no default-permission fallback and no admin bypass.
- A package belongs to the namespace (a user or a group, `OwnerRef`), not to a
  repo. Names are unique per format and the first namespace to publish one
  owns it (`package_name_taken`, 409).
- npm scope = namespace (rule of kb #229, recorded in #233): `@alice/x` is
  published only through `/_packages/alice/npm/`, else 403 `scope_mismatch`.
  The match is exact, so a nested group or a name with uppercase letters
  publishes unscoped names only. A scoped package that already belongs to the
  caller's namespace keeps taking versions.
- Anonymous requests get 401, downloads of public packages included. The
  owner's decision (#197) is to allow anonymous reads of public packages only;
  that needs a package visibility, which does not exist yet.

## Storage

| Prefix | Content | Backup class |
|---|---|---|
| `artifacts/blobs/<sha256>` | Stream-sealed, content-addressed blob; sha256 re-checked on upload, download and dedup | `Lfs` |
| `artifacts/pkg/<format>/meta`, `.../tags`, `.../<name>/versions` | Package, dist-tag and version records (`s3db` collections) | `Entities` |
| `artifacts/quota/usage/<owner>`, `artifacts/quota/charges/<sha256>/<owner>` | Per-owner byte counter and per-blob charge marker | `Entities` |

New entities use `s3db` (`Collection::new_owned`); the blobs use
`Backend::put_stream`/`get_stream` with `Cipher::seal_stream`/`open_stream`.
Writes to a contended record go through compare-and-swap with bounded retries;
exhausted, the answer is `busy`.

## Limits

All in `gitquarry-artifacts.toml`, checked against a range at startup:

| Key | Default | Range |
|---|---|---|
| `max_blob_bytes` | 256 MiB | 1 MiB to 4 GiB |
| `quota_bytes` (per owner: unique blobs plus every version record) | 10 GiB | 1 MiB to 1 PiB |
| `max_versions_per_package` | 1000 | 1 to 10000 |
| `max_packument_bytes` | 64 MiB | 1 MiB to 4 GiB |
| `max_concurrent_downloads` | 16 | 1 to 1024 |
| `max_concurrent_publishes` | 4 | 1 to 1024 |
| `download_idle_timeout_secs` | 60 | 1 to 3600 |
| `core_timeout_secs` | 10 | 1 to 300 |
| `core_connect_timeout_secs` | 3 | 1 to 60 |

Downloads and publishes work through `TMPDIR`, up to about twice
`max_blob_bytes` each, so the two concurrency limits bound that disk; a
request past either is refused at once with 503 `busy` and `Retry-After`.
Errors are `{"code", "message", "hint"}`; the codes are listed in
`tag-changelog/v0.7.0.md`.

## Phases

| Phase | State |
|---|---|
| Crate, config, `core_client`, state | Done |
| Storage and domain foundation: blobs, packages, versions, quota, atomic publish | Done |
| `raw` and `npm` routes behind core's namespace permission | Done |
| Core side: `[artifacts]`, `/_internal/artifacts/*`, `/_packages/*` proxy, `packages:*` scopes | Done |
| Backup inventory classes for `artifacts/*` (kb note #28) | Done |
| Audit (#207) and its fixes: backslash traversal in the proxies, version records in the quota, packument bounds, scope = namespace, transfer concurrency and idle timeout | Done |
| Anonymous reads of public packages | Not done: needs package visibility |
| `/_api/v1/packages` JSON endpoints (list, versions, delete, usage) | Decided (#205), not implemented; they would add per-token limits and the OpenAPI entry on the `/_api/v1` platform, under the same `packages:*` scopes |
| Halving a download's temporary disk (#234) | Not done: needs an s3db reader/writer variant of `Backend::get_stream` and `Cipher::open_stream`, tagged in s3db and repinned here |
| CI artifacts handoff | Not done: `gitquarry-ci` is not on `develop` (`feature/cicd` is parked), so no job uploads artifacts here |
| Other ecosystems (Docker/OCI, Maven, PyPI, Helm, NuGet), package visibility, federation read-only browsing | Not designed beyond a sketch; each would be a new format next to `raw` and `npm` |

## Verification

- `cargo test -p gitquarry-artifacts -p gitquarry-webui -p gitquarry-wire`:
  publish, dedup of identical bytes, download, quota, version cap, scope rule
  and permission denial, with a fake core in the tests.
- Live: `npm publish` and `npm install` with a real npm client through core's
  proxy (audit #207).
- `cargo clippy --all`, `cargo fmt --check`, `scripts/check-practices.sh`;
  `unsafe_code = forbid`.
