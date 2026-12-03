//! The process's rustls provider.
//!
//! Every Faculties binary links two rustls providers: ring (object_store's
//! reqwest, iroh's preset, home's pinned bridge) and aws-lc-rs (the sync
//! transport's post-quantum key exchange). With both linked, rustls cannot
//! pick a process default from its crate features, and any
//! `rustls::ClientConfig::builder()` without one panics. Dependencies do
//! exactly that: tokio-tungstenite's `connect_async` (the Discord gateway),
//! songbird's voice websocket, tokio-websockets.
//!
//! So each binary's `main` installs one default first: the sync transport's
//! own provider, aws-lc-rs offering X25519MLKEM768 before X25519. Clients that
//! name their provider (reqwest, ureq, lettre, home's pinned TLS) are not
//! affected. A library embedder with its own `main` calls this itself.

/// Install the sync transport's provider as the process-wide rustls default.
///
/// Idempotent: if a default is already installed, it is kept.
pub fn install_default_provider() {
    let provider = std::sync::Arc::unwrap_or_clone(
        triblespace_net::transport::iroh::transport_crypto_provider(),
    );
    // Err only means a default is already installed; that one stays.
    let _ = provider.install_default();
}
