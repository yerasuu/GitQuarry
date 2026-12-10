# Outbound git and TLS key exchange (kb #282)

Question: what TLS key exchange does the `git` binary that GitQuarry shells
out to negotiate in the deployment image (`deploy/Dockerfile`,
`debian:trixie-slim`)? Context: kb #253 / #292 (D2: post-quantum preferred,
never required).

## Where git speaks TLS

`gitquarry-mirror-external` (`src/git_remote.rs`: `ls-remote`, `fetch`,
`push` with a token fed by a credential helper) and the mirror/fork paths
in `gitquarry-core` run `Command::new("git")`. For an `https://` remote,
git execs `git-remote-https`, which uses libcurl. The TLS stack is whatever
that libcurl was built with; GitQuarry's rustls/aws-lc-rs provider
(`gitquarry_wire::tls`) is not involved.

## Finding

**Classical. The image's git does not offer X25519MLKEM768 and cannot be
configured to.** It offers only X25519 / P-256 / P-384 / P-521 / ffdhe.

Evidence, all run on 2026-12-10 in `docker.io/library/debian:trixie-slim`
(podman, host network) with `apt-get install git ca-certificates`, against a
local `openssl s_server` (OpenSSL 3.6.5, self-signed cert, `-tls1_3
-www -trace`, `GIT_SSL_NO_VERIFY=1` only for this test, no real server or
bucket touched):

| Fact | Value |
|---|---|
| git | 2.47.3 |
| `git-remote-https` links | `libcurl-gnutls.so.4`, `libgnutls.so.30` (`ldd`) |
| libcurl3t64-gnutls / libgnutls30t64 | 8.14.1-2+deb13u7 / 3.8.9-3+deb13u4 |
| `apt-cache depends git` | `Depends: libcurl3t64-gnutls` (the OpenSSL flavour, `libcurl4t64`, is not a dependency) |
| libgnutls links liboqs/leancrypto | no (`ldd` finds neither) |
| GnuTLS priority git used | `NORMAL:-ARCFOUR-128:-CTYPE-ALL:+CTYPE-X509:-VERS-SSL3.0` (`GIT_CURL_VERBOSE=1`) |
| Server `-groups X25519MLKEM768` only | git fails: `GnuTLS, handshake failed`; server: `no suitable key share` |
| Server `-groups X25519MLKEM768:X25519` | git succeeds. ClientHello `supported_groups`: secp256r1, secp384r1, secp521r1, x25519, ffdhe2048..8192 (no 4588); ServerHello `key_share`: `ecdh_x25519 (29)` |
| `/etc/gnutls/config` with `default-priority-string = NORMAL:+GROUP-X25519-MLKEM768` | `gnutls-cli` (3.8.9) answers `Syntax error at: +GROUP-X25519-MLKEM768`; git then fails with `SSL connect error` |
| Control: `curl` (libcurl4t64, OpenSSL 3.5.10) against the MLKEM-only server | HTTP 200; ClientHello offered `X25519MLKEM768 (4588)` first |

Reading: GnuTLS 3.8.8 added X25519MLKEM768 as experimental, and the
post-quantum code is only present when GnuTLS is built `--with-liboqs` (3.8.8)
or `--with-leancrypto` (3.8.9+); see its
[NEWS](https://gitlab.com/gnutls/gnutls/-/blob/master/NEWS). Debian's 3.8.9
build has neither, so the group does not exist in its priority grammar and no
system config can enable it. Exposure: the forge token (basic-auth password
from the credential helper) and the transferred repository content travel
under a classical key exchange, so a recorded session is harvest-now,
decrypt-later material. The token is revocable and the content is usually
already public or mirrored, which lowers but does not remove the concern.

Not run: the same test against a real forge; git built from source; any
non-Debian base image; an ssh remote against a real server. Local host git
(2.56.0 on this machine) links the OpenSSL libcurl, so it says nothing about
the image and was not used for any claim above.

## outbound ssh

OpenSSH client in trixie is 10.0p2 (`ssh -V` in the image). `ssh -G` shows
the default `KexAlgorithms` starting `mlkem768x25519-sha256,
sntrup761x25519-sha512,...` (read from the running image; matches the
[OpenSSH 10.0 release notes](https://www.openssh.org/releasenotes.html),
which make mlkem768x25519-sha256 the default). Post-quantum on the client
side; the remote server must support it too, otherwise ssh falls back to
curve25519. Negotiation against a real server was not run.

## Options

| Option | Works? | Cost |
|---|---|---|
| `/etc/gnutls/config` priority override | No. Group unknown to Debian's GnuTLS 3.8.9 (tested) | none, but useless |
| `http.sslBackend` / `GIT_SSL_BACKEND` | No effect: selects among backends compiled into libcurl, and `libcurl-gnutls` has only GnuTLS (read from [git-config](https://git-scm.com/docs/git-config) docs, not run) | none |
| Wait for a Debian GnuTLS built with leancrypto and a release that offers it by default | Unknown date; not in trixie | none, indefinite |
| Build git in the Dockerfile builder stage against `libcurl4-openssl-dev` (OpenSSL 3.5 in trixie offers X25519MLKEM768 first, shown by the curl control) and copy it into the runtime stage | Expected to work; not built here | we own git patching/CVE rebuilds; runtime needs `libcurl4t64` instead of the gnutls flavour |
| Different base whose packaged git uses OpenSSL libcurl (e.g. Fedora, Arch) | Not verified | loses Debian stable cadence and `%(signature:grade)` baseline checks; image size/ABI change |
| Forge calls through another transport | Partly: REST calls could use reqwest (rustls PQ) but smart-HTTP fetch/push needs `git-remote-https`; reimplementing it is out of scope | high |
| ssh remotes where the forge supports them | OpenSSH 10.0 is PQ by default | needs a deploy key per mirror and forge support; operator choice |
| Accept and document | Consistent with D2 | residual HNDL exposure of forge tokens |

## Recommendation

1. Record outbound git as classical in `docs/post-quantum.md` (done) and tell
   operators: prefer `ssh://` mirror remotes if the forge offers them, use
   narrowly scoped, short-lived forge tokens, rotate them.
2. Do not change the Dockerfile on a guess. Follow-up (one board task):
   prototype building git against OpenSSL libcurl in the builder stage,
   verify with the same `s_server -groups X25519MLKEM768` test (it must
   fail with the gnutls build and pass with the new one), and weigh the
   maintenance cost before adopting it. Per D2 the result is "preferred",
   never "required".
