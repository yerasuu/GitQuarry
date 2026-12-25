# Post-quantum threat model and deployment

What a quantum computer breaks in GitQuarry, what it does not, and what an
operator should configure. Decisions behind it: kb #292 (D1-D5).

## 1. Data at rest: no change needed

Everything uploaded is sealed with XChaCha20-Poly1305 under a random 256-bit
data key. That key is wrapped in `.conf/encryption.json` with a key derived
from the passphrase by Argon2id (memory-hard, per-bucket random salt). All of
it is symmetric: Shor's algorithm does not apply, and Grover's leaves about 128
bits of effective strength, which NIST IR 8547 counts as meeting post-quantum
category 1 ([NIST IR 8547](https://csrc.nist.gov/pubs/ir/8547/final), section
4.1.3). The bucket format does not change.

The weak point is the passphrase, not the cipher. Argon2id slows guessing but
cannot add entropy: use 6 or more random words (diceware style) or 20 or more
random characters from a password manager, never a phrase you chose by hand.

## 2. Data in transit: the real exposure

An adversary can record encrypted traffic today and decrypt it once a quantum
computer exists ("harvest now, decrypt later"). Classical key exchange (X25519,
P-256) is what falls; the hybrid X25519MLKEM768 group
([RFC 10024](https://www.rfc-editor.org/rfc/rfc10024)) protects against it.
Post-quantum key exchange is preferred, never required (D2): a peer without it
still connects with a classical group.

### Web UI and HTTP git (your reverse proxy)

The web server has no TLS of its own, so the TLS that browsers and git clients
see is your proxy's. Use a stack that offers X25519MLKEM768 by default, for
example OpenSSL 3.5 or later, whose default key shares and group list include
and prefer it ([OpenSSL 3.5 notes](https://openssl-library.org/news/openssl-3.5-notes/)).
Check what your proxy negotiates:

```sh
openssl s_client -groups X25519MLKEM768 -connect host:443 </dev/null 2>&1 | grep -i 'negotiated tls1.3 group'
```

It should read `Negotiated TLS1.3 group: X25519MLKEM768`. This needs an
OpenSSL 3.5 or later client. The client must offer the group too: a browser or
git client that does not will get a classical one.

### Outbound TLS (S3, OIDC, federation, forge APIs)

Every binary calls `gitquarry_wire::tls::install_crypto_provider` at startup:
rustls with aws-lc-rs as process default, which logs the key-exchange groups in
force (look for `rustls crypto provider installed` with `kx_groups`).
X25519MLKEM768 comes first and classical X25519, P-256 and P-384 follow. rustls
only prefers the hybrid when its `prefer-post-quantum` feature is on
([rustls defaults](https://docs.rs/rustls/0.23.46/rustls/manual/_05_defaults/index.html));
a test in `crates/gitquarry-server/tests/tls_key_exchange.rs` checks the OIDC
and reqwest clients negotiate it.

S3: AWS S3 supports hybrid post-quantum TLS on its endpoints except Multi-Region
Access Points ([AWS S3 post-quantum TLS](https://docs.aws.amazon.com/AmazonS3/latest/userguide/UsingEncryptionInTransit.PQ-TLS.html)).
CloudTrail records what was negotiated in `tlsDetails.keyExchange`
(`X25519MLKEM768` or a classical value); S3 server access logs do not. For any
other provider, check its documentation: GitQuarry offers the hybrid, the
provider decides whether to accept it.

### ssh

The ssh server (russh 0.63.3, default `Config`) offers `mlkem768x25519-sha256`
first ([RFC 10042](https://www.rfc-editor.org/rfc/rfc10042)). OpenSSH 10.0 and
later use it by default ([OpenSSH release notes](https://www.openssh.org/releasenotes.html));
9.x clients fall back to curve25519. A test in
`crates/gitquarry-core/tests/git/git_ssh_kex.rs` pins it. To check:

```sh
ssh -vv -p PORT git@host 2>&1 | grep 'kex: algorithm'
```

Expect `kex: algorithm: mlkem768x25519-sha256`.

### Not covered yet

- Federation peers: `http://` is still accepted for a peer's URL in this
  branch (`crates/gitquarry-federation/src/validate.rs`); peer tokens then
  travel in clear. Use `https://` peers only. Enforcing it is kb #288.
- Outbound git for mirrors and forks uses the system `git` and its libcurl, so
  what it negotiates depends on that machine's TLS library. In the Debian
  trixie image it is classical (GnuTLS 3.8.9 has no X25519MLKEM768); see
  [outbound-git-tls.md](outbound-git-tls.md) (kb #282). ssh remotes use
  OpenSSH 10.0, post-quantum by default.

## 3. Authenticity: classical today, matters later

ssh host and user keys, commit and tag signatures, passkeys and OIDC ID tokens
are signatures. A quantum computer can forge them only once it exists; recorded
traffic gains nothing. Git, GnuPG and WebAuthn have no post-quantum signature
support yet, so GitQuarry has none to offer. Upstream tracking: kb #283 (ssh),
#284 (passkeys, OIDC), #285 (OpenPGP). What you can do now: when support lands,
rotate to the new keys. RSA ssh user keys stay accepted for verification only
(decision #76, unchanged, D3): Ed25519 is no safer against Shor.

## 4. What GitQuarry deliberately does not do

- No hybrid layer on the symmetric envelope: it is already safe.
- No unaudited ML-KEM or ML-DSA crates for at-rest formats.
- No post-quantum requirement on ssh or TLS (D2): older clients and servers
  would break.
- No ML-KEM wrapping of the data key (D4, kb #287), unless a real case appears
  such as a replica or key custodian that must not know the passphrase.

The envelope header keeps the algorithm in its high nibble and `encryption.json`
carries `kdf_version`, so a future change is explicit and fails loudly on an
unknown code.

## 5. Checklist

| Item | Status | How to verify |
|---|---|---|
| At-rest sealing and key wrap | Safe, no change | Passphrase entropy: 6+ random words or 20+ random characters |
| Reverse proxy TLS | Your stack | `openssl s_client -groups X25519MLKEM768 -connect host:443`, read `Negotiated TLS1.3 group` |
| Outbound TLS (S3, OIDC, forges) | Hybrid preferred, classical fallback | Startup log `rustls crypto provider installed` |
| S3 provider | AWS: supported | CloudTrail `tlsDetails.keyExchange`; others: provider docs |
| ssh key exchange | `mlkem768x25519-sha256` first | `ssh -vv -p PORT git@host`, `kex: algorithm:` (OpenSSH 10+) |
| Federation peers | `http://` still accepted | Use `https://` URLs (kb #288) |
| Outbound git (mirrors, forks) | Classical in the image ([details](outbound-git-tls.md)) | `GIT_CURL_VERBOSE=1 git ls-remote` against `openssl s_server -groups X25519MLKEM768` fails |
| Signatures and keys | Classical, upstream-blocked | Rotate when support lands (kb #283-#285) |
