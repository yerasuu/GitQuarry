//! The rustls crypto provider every gitquarry binary runs its outbound TLS
//! with. reqwest (0.12 under `openidconnect`, 0.13 everywhere else) builds its
//! `ClientConfig` from [`CryptoProvider::get_default`] when one is installed,
//! and only otherwise from its own feature-selected fallback: `ring` for 0.12,
//! whose key-exchange groups are all classical ([rustls: defaults]).
//! Installing aws-lc-rs here is
//! what puts the OIDC client on X25519MLKEM768 ([RFC 10024]) with the rest.
//! The S3 client is not affected either way: `aws-smithy-http-client` picks
//! its provider explicitly. Classical groups stay in the list so a peer
//! without ML-KEM still connects (decision #292).
//!
//! [RFC 10024]: https://www.rfc-editor.org/rfc/rfc10024
//! [rustls: defaults]: https://docs.rs/rustls/0.23.46/rustls/manual/_05_defaults/index.html

use rustls::crypto::CryptoProvider;

/// Installs aws-lc-rs as this process's default rustls [`CryptoProvider`]
/// and logs the key-exchange groups in force, in preference order.
///
/// Call it once at startup, after tracing is up and before any HTTP client
/// is built: a client built earlier keeps whatever provider it found then.
/// A second call, or one after another crate installed its own default,
/// leaves the installed provider in place and only logs it.
pub fn install_crypto_provider() {
    let installed = rustls::crypto::aws_lc_rs::default_provider().install_default().is_ok();
    let Some(provider) = CryptoProvider::get_default() else {
        // `install_default` only fails when a default is already set, so
        // this is unreachable unless rustls changes that contract.
        tracing::error!("no rustls crypto provider installed; outbound TLS will fall back per client");
        return;
    };
    let kx_groups: Vec<_> = provider.kx_groups.iter().map(|group| group.name()).collect();
    if installed {
        tracing::info!(provider = "aws-lc-rs", ?kx_groups, "rustls crypto provider installed");
    } else {
        tracing::warn!(?kx_groups, "rustls crypto provider already installed; keeping it");
    }
}
