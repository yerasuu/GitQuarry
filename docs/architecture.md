# Architecture and project layout

The crates of the workspace and how branches carry the optional modules.

[Back to the README](../README.md)

## Request flow

```mermaid
flowchart LR
    git["git client"] -->|"ssh :2222"| core
    git -->|"smart-HTTP :8080"| core
    browser["browser"] -->|"web UI :8080"| core
    agent["gq, scripts, agents"] -->|"/_api/v1"| core
    subgraph server["gitquarry binary"]
        core["core: ssh, smart-HTTP, API"]
        web["webui"]
        mirror["external mirror engine"]
    end
    core --- web
    core --- mirror
    core -->|"loopback"| mods["gitquarry-tracker, gitquarry-artifacts, gitquarry-federation"]
    core -->|"sealed objects"| bucket[("S3, R2 or local bucket")]
    mirror -.-> forge["GitHub, GitLab, Codeberg"]
```

Core serves git over ssh and smart-HTTP by running the real `git upload-pack` and `receive-pack`. Everything written to the bucket is sealed first; the storage engine is `s3db`. The optional modules are separate processes that reach core only over loopback, which is why they must run the same release as core.

## Crates

| Crate | Role |
| --- | --- |
| `gitquarry-server` | The shipped `gitquarry` binary: CLI, setup wizard, wiring |
| `gitquarry-core` | ssh://, smart-HTTP, API, repo/user/group domain layer, git browsing, storage, crypto, auth |
| `gitquarry-domain` | Operator maintenance commands (`gitquarry <command>`) |
| `gitquarry-webui` | Browsing and management UI, login, settings, search |
| `gitquarry-wire` | Shared wire types |
| `gitquarry-auth-crypto` | Password hashing, TOTP, OIDC, WebAuthn (passkeys) |
| `gitquarry-gpg` | GPG key handling and signature verification |
| `gitquarry-i18n` | Locale catalog |
| `gitquarry-mirror-external` | External mirror sync engine |
| `gitquarry-forge-clients` | GitHub, GitLab and Codeberg API clients |
| `gitquarry-federation` | The optional `gitquarry-federation` binary and its library |
| `gitquarry-tracker` | The optional `gitquarry-tracker` binary (issues, boards, milestones) and its library |
| `gitquarry-artifacts` | The optional `gitquarry-artifacts` binary and its library |
| `gitquarry-cli` | The `gq` command-line client of `/_api/v1` (see above) |
| `gitquarry-test-support` | Shared fixtures for the integration tests (dev-only) |

The storage engine is [`s3db`](https://git.yerasuu.com/yerasuu/s3db), a
separate project consumed as a tag-pinned git dependency.

`develop` and `master` carry the core, external mirroring and the optional
federation, tracker and artifacts modules. The remaining optional module
lives on its own branch, a snapshot of the last state where it built:
`feature/cicd` (CI/CD runner and SDKs).
