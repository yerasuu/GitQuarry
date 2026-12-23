# Build context must be the repo root, not this directory (COPY below needs
# Cargo.toml/Cargo.lock/crates/LICENSE/tag-changelog from there):
# docker build -f deploy/Dockerfile .
#
# Both base images are pinned by the digest of their multi-arch index, so a tag
# that moves can't change what a given commit builds; Dependabot moves digest
# and tag together. The builder line is also the image the release binaries are
# built in, and its Rust version must equal `rust-version` in Cargo.toml
# (scripts/check-toolchain.sh). The apt packages of the runtime stage are not pinned, so
# the image digest is not reproducible.

# Empty by default. `--build-context vendor=DIR`, DIR made by scripts/vendor.sh
# or unpacked from a release's vendor archive, replaces it, and the build then
# runs offline from those sources.
FROM scratch AS vendor

FROM rust:1.98-bookworm@sha256:93ce27a88655056a51dbdd8f5f2d7ddc071c7b0070fb288a37b5a285fc83971e AS builder

# Linker hardening, checked on the result by scripts/check-hardening.sh in the
# release workflow: full RELRO (`-z relro -z now`) and a non-executable stack,
# spelled out although rustc defaults to both on linux-gnu, so a toolchain
# change can't drop one silently. PIE is rustc's default here and is checked,
# not forced: `-C relocation-model=pie` also reaches the cdylibs some
# dependencies build (crc-fast) and fails their link (R_X86_64_TPOFF32 with
# -shared). The remaps keep the builder's paths out of panic messages and the
# same on every build. Builder stage only: none of it reaches the runtime
# image.
ENV RUSTFLAGS="-C link-arg=-Wl,-z,relro,-z,now -C link-arg=-Wl,-z,noexecstack --remap-path-prefix=/usr/src/gitquarry=/build --remap-path-prefix=/usr/local/cargo=/cargo --remap-path-prefix=/usr/src/vendor/vendor=/vendor"
# The release workflow passes the tag commit's time; build scripts that stamp
# a date read it instead of the clock.
ARG SOURCE_DATE_EPOCH
# Where to fetch the `s3db` git dependency from when Cargo's own URL
# (git.yerasuu.com) is not reachable from the build, as from GitHub's runners;
# the release workflow passes its public mirror. Cargo.lock pins the commit,
# so a mirror that lacks it fails the build instead of changing the code.
ARG S3DB_MIRROR
# Cargo's built-in git client may ignore `url.*.insteadOf`; the git CLI does
# not (the repo's `.cargo/config.toml` is not copied into this stage).
ENV CARGO_NET_GIT_FETCH_WITH_CLI=true

WORKDIR /usr/src/gitquarry
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
# `webui`'s licence and changelog pages `include_str!` these two from the
# repo root at compile time, so the build fails outright without them —
# they are not runtime assets.
COPY LICENSE ./
COPY tag-changelog ./tag-changelog
COPY --from=vendor / /usr/src/vendor/

# The shipped bin package is still named `gitquarry`, but it now lives in
# `crates/gitquarry-server` — `gitquarry-core` went lib-only when the webui
# crate split out (docs/webui-crate-split-concept.md), so the bin crate is
# the one place depending on both `gitquarry-core` and `gitquarry-webui`.
#
# The optional modules ship in the same image: a release is one image holding
# the core and the module binaries built from the same tree, so a colour never
# mixes versions (the wire version is compared for equality). A module only
# runs if its `[tracker]`/`[artifacts]`/`[federation]` section is configured
# and a process for it is started. A shared --target-dir reuses the
# dependency builds between the four installs.
RUN if [ -f /usr/src/vendor/.cargo/config.toml ]; then \
        set -- --offline --config /usr/src/vendor/.cargo/config.toml; \
    fi && \
    if [ -n "$S3DB_MIRROR" ]; then \
        git config --global url."$S3DB_MIRROR".insteadOf https://git.yerasuu.com/yerasuu/s3db; \
    fi && \
    cargo install --path crates/gitquarry-server --locked "$@" --root /usr/local --target-dir /usr/src/target && \
    cargo install --path crates/gitquarry-tracker --locked "$@" --root /usr/local --target-dir /usr/src/target && \
    cargo install --path crates/gitquarry-artifacts --locked "$@" --root /usr/local --target-dir /usr/src/target && \
    cargo install --path crates/gitquarry-federation --locked "$@" --root /usr/local --target-dir /usr/src/target

FROM debian:trixie-slim@sha256:faa19aad47c2bab02ff384beff2e98af8a452d6a089015a639b502e123d48979

# The refs/summary web views (crates/gitquarry-core/src/git/browse/refs.rs)
# for-each-ref with `%(signature:grade)` -- bookworm's git 2.39 rejects
# that atom outright ("unknown field name"), trixie's 2.47 accepts it.
# `openssh-client` for `ssh-keygen`: git shells out to it to make and check
# the SSH signatures this instance puts on the commits it builds
# (`git::signing`). Without it a merge fails outright rather than landing
# unsigned, since `commit-tree -S` reports the missing helper as an error.
#
# `gnupg` for `gpg`: `gitquarry-gpg` shells out to the binary, so without it
# an account can't even register a public key (`add_gpg_key` computes its
# fingerprint first) and no commit or release-asset signature can be
# verified. Nothing crashes — the verification result is simply always
# "unverified", which is why this was easy to miss.
RUN apt-get update && \
    apt-get install -y --no-install-recommends git ca-certificates openssh-client gnupg && \
    rm -rf /var/lib/apt/lists/*

COPY --from=builder /usr/local/bin/gitquarry /usr/local/bin/gitquarry
COPY --from=builder /usr/local/bin/gitquarry-tracker /usr/local/bin/gitquarry-tracker
COPY --from=builder /usr/local/bin/gitquarry-artifacts /usr/local/bin/gitquarry-artifacts
COPY --from=builder /usr/local/bin/gitquarry-federation /usr/local/bin/gitquarry-federation

# Unprivileged, with a fixed uid/gid so host-side ownership is predictable:
# the mounted `gitquarry.toml` (and module tomls, `file:` secrets) must be
# readable by 10001, and the spool/mirrors volumes writable by it. An empty
# named volume mounted on these two directories takes their ownership the
# first time; one an earlier image filled as root does not, and needs the
# one-shot `chown -R 10001:10001` from docs/docker.md. The server checks both at
# startup and says so instead of failing the first push. The home directory
# is the user's own so git and ssh-keygen find a writable $HOME there, not
# on the spool volume that blue and green share.
RUN groupadd --gid 10001 gitquarry && \
    useradd --uid 10001 --gid 10001 --home-dir /home/gitquarry --create-home \
        --shell /usr/sbin/nologin gitquarry && \
    install -d -o 10001 -g 10001 -m 0750 /var/lib/gitquarry /var/cache/gitquarry

WORKDIR /app

USER 10001:10001

EXPOSE 8080 2222

# Readiness: `gitquarry healthcheck` GETs `/_readyz` on the image's web port
# and exits 0 on a 200, 1 otherwise (no curl in the image, and it needs
# neither the bucket nor the passphrase). Unhealthy while the setup wizard
# runs (it has no `/_readyz`), while the bucket, the key, the data version,
# ssh:// or a configured module fails, and from the first SIGTERM on (the
# unready phase, then the drain). Change `--url` if CMD binds another port.
HEALTHCHECK --interval=15s --timeout=5s --start-period=60s --retries=3 \
    CMD ["gitquarry", "healthcheck", "--url", "http://127.0.0.1:8080/_readyz", "--timeout", "4"]

ENTRYPOINT ["gitquarry"]
# Defaults bind 127.0.0.1, unreachable from outside the container even with
# published ports. Override these args (docker run / compose `command:`) if
# you need different binds, but never point them at 127.0.0.1 in a container.
# Only ssh:// and git smart-HTTP (over the web port) are ever served — see
# serve.rs, there's no flag to turn on anything else.
CMD ["--web-bind", "0.0.0.0:8080", "--ssh-bind", "0.0.0.0:2222"]