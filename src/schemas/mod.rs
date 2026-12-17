//! Faculty schemas: attribute IDs and kind markers per faculty.

pub mod alarm;
pub mod archive;
pub mod archive_v3;
pub mod atlas;
pub mod blockdag;
pub mod body;
pub mod care;
pub mod code;
pub mod cognition;
pub mod compass;
pub mod config;
pub mod decide;
pub mod discord;
pub mod embeddings;
pub mod feed;
pub mod files;
pub mod habit;
pub mod headspace;
pub mod home;
pub mod imagine;
pub mod linkedin;
pub mod mail;
pub mod memory;
pub mod message;
pub mod models;
pub mod orient;
pub mod paper_review;
pub mod patience;
pub mod planner;
pub mod posture;
pub mod quota;
pub mod reason;
pub mod relations;
pub mod rules;
pub mod secrets_import;
pub mod service_events;
pub mod spawn;
pub mod status;
/// Local daemon observations share their schema with the Core publisher.
pub use triblespace_net::health_record as swarm_health;
pub mod teams;
pub mod triage;
pub mod voice;
pub mod web;
pub mod wemm_query;
pub mod wiki;
pub mod workspace;

/// Identity on a swarm health observation. A typed signing key handle and
/// a legacy endpoint remain distinct even if their 32 bytes coincide.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum HealthEndpoint {
    Legacy(triblespace::prelude::Inline<triblespace::prelude::inlineencodings::ED25519PublicKey>),
    Keyed(triblespace::core::capability::keyed::Principal),
}

impl HealthEndpoint {
    /// Preserve the endpoint kind while showing only the first six bytes.
    pub fn short_label(self) -> String {
        match self {
            Self::Legacy(key) => hex::encode(&key.raw[..6]),
            Self::Keyed(handle) => format!("keyed:{}", hex::encode(&handle.raw[..6])),
        }
    }
}

impl std::fmt::Display for HealthEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Legacy(key) => f.write_str(&hex::encode(key.raw)),
            Self::Keyed(handle) => write!(f, "keyed:{}", hex::encode(handle.raw)),
        }
    }
}

impl std::str::FromStr for HealthEndpoint {
    type Err = anyhow::Error;
    fn from_str(text: &str) -> anyhow::Result<Self> {
        use triblespace::prelude::Inline;
        let text = text.trim();
        let keyed = text.strip_prefix("keyed:");
        let mut bytes = [0; 32];
        hex::decode_to_slice(keyed.unwrap_or(text), &mut bytes).map_err(|_| {
            anyhow::anyhow!("expected 64 hex digits, prefixed with keyed: for a signing key handle")
        })?;
        Ok(if keyed.is_some() {
            Self::Keyed(Inline::new(bytes))
        } else {
            Self::Legacy(Inline::new(bytes))
        })
    }
}

#[test]
fn health_endpoint_kind_survives_text_round_trip() {
    let raw = "ab".repeat(32);
    let handle = format!("keyed:{raw}");
    let a: HealthEndpoint = raw.parse().unwrap();
    let b: HealthEndpoint = handle.parse().unwrap();
    assert_ne!(a, b);
    assert_eq!(a.short_label(), &raw[..12]);
    assert_eq!(b.short_label(), &handle[..18]);
    assert_eq!(a.to_string(), raw);
    assert_eq!(b.to_string(), handle);
    for bad in ["keyed:", "keyed:aa", "unknown:", "abcd"] {
        assert!(bad.parse::<HealthEndpoint>().is_err());
    }
}
