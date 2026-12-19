use rustls::NamedGroup;
use rustls::crypto::CryptoProvider;

fn default_kx_groups() -> Vec<NamedGroup> {
    let provider = CryptoProvider::get_default().expect("a default provider after install_crypto_provider");
    provider.kx_groups.iter().map(|group| group.name()).collect()
}

#[test]
fn default_provider_prefers_hybrid_and_keeps_classical_fallbacks() {
    gitquarry_wire::tls::install_crypto_provider();

    let groups = default_kx_groups();
    assert_eq!(groups.first(), Some(&NamedGroup::X25519MLKEM768), "{groups:?}");
    // Decision #292 D2: a server without ML-KEM must still be reachable.
    assert!(groups.contains(&NamedGroup::X25519), "{groups:?}");

    gitquarry_wire::tls::install_crypto_provider();
    assert_eq!(default_kx_groups(), groups);
}
