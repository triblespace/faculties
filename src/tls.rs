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
//! So each binary's `main` installs one default first: aws-lc-rs offering
//! X25519MLKEM768, then X25519, P-256 and P-384. A library embedder with its
//! own `main` calls this itself.
//!
//! The default reaches far more than those websockets: reqwest 0.12 and
//! lettre 0.11 take `CryptoProvider::get_default()` whenever one is
//! installed, and so does `mail_imap`'s `ClientConfig::builder()`. Teams,
//! Graph, the web providers, Discord's REST calls, SMTP and IMAP all
//! negotiate with this provider. Only home's pinned bridge TLS names its own
//! (ring).
//!
//! That is why the default keeps the NIST groups after the hybrid, unlike the
//! sync transport's own provider: Microsoft's endpoints
//! (login.microsoftonline.com, graph.microsoft.com, teams.microsoft.com,
//! outlook.office365.com) negotiate only P-256 and P-384 and reset the
//! connection when neither is offered (goal 60088161). Offering the hybrid
//! first states our preference; the server chooses among the offered groups
//! (RFC 8446 4.2.7-8). Probes with this list on 8 Dec 2026 saw Discord and
//! OpenAI select the hybrid and Microsoft select P-384.

use rustls::crypto::aws_lc_rs::kx_group;

/// Install the process-wide rustls default: the sync transport's aws-lc-rs
/// provider, with P-256 and P-384 offered after its groups.
///
/// Idempotent: if a default is already installed, it is kept.
pub fn install_default_provider() {
    let mut provider = std::sync::Arc::unwrap_or_clone(
        triblespace_net::transport::iroh::transport_crypto_provider(),
    );
    for group in [kx_group::SECP256R1, kx_group::SECP384R1] {
        if !provider.kx_groups.iter().any(|g| g.name() == group.name()) {
            provider.kx_groups.push(group);
        }
    }
    // Err only means a default is already installed; that one stays.
    let _ = provider.install_default();
}
