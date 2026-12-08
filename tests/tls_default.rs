//! One test, alone in its own process: a provider is process-global, so the
//! check that none exists before start-up has to run before the install.

#[test]
fn start_up_installs_aws_lc_with_the_hybrid_first() {
    // The hazard is real here: both providers are linked and none is
    // installed, so rustls cannot choose one from its crate features.
    assert!(rustls::crypto::CryptoProvider::get_default().is_none());
    let unprovided = std::panic::catch_unwind(|| {
        let _ = rustls::ClientConfig::builder();
    });
    assert!(
        unprovided.is_err(),
        "ClientConfig::builder() found a crate-feature provider; \
         only one rustls provider is linked into faculties"
    );

    faculties::tls::install_default_provider();

    let installed =
        rustls::crypto::CryptoProvider::get_default().expect("start-up installs a process default");
    let groups: Vec<_> = installed.kx_groups.iter().map(|g| g.name()).collect();
    // The post-quantum hybrid stays the first preference, so servers that
    // speak it (Discord, OpenAI, GitHub) still negotiate it.
    assert_eq!(
        groups.first(),
        Some(&rustls::NamedGroup::X25519MLKEM768),
        "the hybrid is offered first: {groups:?}"
    );
    // Microsoft's endpoints (login.microsoftonline.com, graph, teams,
    // outlook.office365.com) negotiate only NIST curves and reset the
    // connection when neither P-256 nor P-384 is offered.
    assert!(
        groups.contains(&rustls::NamedGroup::secp256r1)
            || groups.contains(&rustls::NamedGroup::secp384r1),
        "the default offers a NIST group for servers without X25519: {groups:?}"
    );
    assert_eq!(
        groups,
        [
            rustls::NamedGroup::X25519MLKEM768,
            rustls::NamedGroup::X25519,
            rustls::NamedGroup::secp256r1,
            rustls::NamedGroup::secp384r1,
        ],
        "the default is aws-lc-rs with the hybrid, then the classical groups"
    );
    let _ = rustls::ClientConfig::builder();

    // A second call keeps the installed default.
    faculties::tls::install_default_provider();
    assert!(std::sync::Arc::ptr_eq(
        &installed,
        rustls::crypto::CryptoProvider::get_default().unwrap()
    ));
}
