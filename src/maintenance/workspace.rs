//! Cold declarations of the stored views used by faculty roles. No upkeep runs
//! here: a node registers these descriptors, then its ordinary driver builds
//! them under the same signer as its stored-only readers.
use crate::schemas;
use anyhow::Result;
use triblespace::core::collection::{
    lww_register::register_coordinates, Collection, CollectionHandle, CollectionStoreExt,
};
use triblespace::core::metadata;
use triblespace::core::repo::{async_store::AsyncBlobStoreAcquire, Store};
use triblespace::prelude::{blobencodings::SimpleArchive, Id};
use triblespace_search::text_bm25::{Bm25Tokenizer, TextAttributeToBm25};

/// The exact text attributes used by the five faculty lexical readers.
/// Both tokenizers are declared so a first literal search needs no upkeep.
fn lexical_attributes(role: Id) -> Vec<Id> {
    if role == schemas::wiki::DEFAULT_SCOPE_ID {
        vec![
            schemas::wiki::attrs::title.id(),
            schemas::wiki::attrs::content.id(),
        ]
    } else if role == schemas::memory::DEFAULT_SCOPE_ID {
        vec![schemas::memory::ctx::summary.id()]
    } else if role == schemas::mail::DEFAULT_SCOPE_ID {
        crate::mail::index::text_attributes().to_vec()
    } else if role == schemas::teams::DEFAULT_SCOPE_ID || role == schemas::discord::DEFAULT_SCOPE_ID
    {
        vec![schemas::archive::archive::content.id()]
    } else {
        Vec::new()
    }
}

/// Register a role's cold targets, without reading its contents or publishing
/// any MAP. Unknown roles, config and model stores have no stored fact reader
/// declared here. ERP (in the application crate) is likewise a raw view.
pub fn register<S>(
    store: &mut S,
    role: Id,
    source: Collection<SimpleArchive>,
) -> Result<Vec<CollectionHandle>>
where
    S: Store + AsyncBlobStoreAcquire + Send,
{
    if ![
        schemas::compass::DEFAULT_SCOPE_ID,
        schemas::files::DEFAULT_SCOPE_ID,
        schemas::relations::DEFAULT_SCOPE_ID,
        schemas::message::DEFAULT_SCOPE_ID,
        schemas::wiki::DEFAULT_SCOPE_ID,
        schemas::mail::DEFAULT_SCOPE_ID,
        schemas::teams::DEFAULT_SCOPE_ID,
        schemas::discord::DEFAULT_SCOPE_ID,
        schemas::blockdag::DEFAULT_SCOPE_ID,
        schemas::memory::DEFAULT_SCOPE_ID,
        schemas::memory::DEFAULT_COMB_SCOPE_ID,
        schemas::habit::DEFAULT_SCOPE_ID,
        schemas::status::DEFAULT_SCOPE_ID,
        schemas::cognition::DEFAULT_SCOPE_ID,
        schemas::decide::DEFAULT_SCOPE_ID,
        schemas::posture::DEFAULT_POLICY_SCOPE_ID,
        schemas::posture::DEFAULT_SCAN_SCOPE_ID,
        schemas::swarm_health::DEFAULT_SCOPE_ID,
        schemas::body::DEFAULT_SCOPE_ID,
        schemas::atlas::DEFAULT_SCOPE_ID,
        schemas::quota::DEFAULT_SCOPE_ID,
        schemas::headspace::DEFAULT_SCOPE_ID,
        schemas::planner::DEFAULT_SCOPE_ID,
        schemas::alarm::DEFAULT_SCOPE_ID,
        schemas::spawn::DEFAULT_SCOPE_ID,
        schemas::feed::DEFAULT_SCOPE_ID,
        schemas::code::DEFAULT_SCOPE_ID,
        schemas::home::DEFAULT_SCOPE_ID,
        schemas::rules::DEFAULT_SCOPE_ID,
        schemas::orient::DEFAULT_SCOPE_ID,
        schemas::orient::RECEIPTS_SCOPE_ID,
        crate::secrets::DEFAULT_SCOPE_ID,
    ]
    .contains(&role)
    {
        return Ok(Vec::new());
    }
    let (succinct, rank9) = crate::storage::attach_fact_indexes(store, source)?;
    let mut targets = vec![succinct.handle(), rank9.handle()];
    if role == schemas::compass::DEFAULT_SCOPE_ID {
        targets.push(crate::goals::status_register_for_source(store, source)?.handle());
    } else if role == schemas::wiki::DEFAULT_SCOPE_ID {
        targets.push(crate::knowledge::latest_for_source(store, source)?.handle());
    } else if role == schemas::body::DEFAULT_SCOPE_ID {
        targets.push(crate::body::intent_register_for_source(store, source)?.handle());
    } else if role == schemas::swarm_health::DEFAULT_SCOPE_ID {
        targets.push(
            store
                .attach(
                    source,
                    register_coordinates(
                        schemas::swarm_health::attrs::node.id(),
                        metadata::created_at.id(),
                    ),
                )?
                .handle(),
        );
    } else if role == schemas::blockdag::DEFAULT_SCOPE_ID {
        targets.push(
            store
                .attach(source, crate::archive_bm25::ArchiveTextBm25Mapping)?
                .handle(),
        );
    }
    for attribute in lexical_attributes(role) {
        for tokenizer in [Bm25Tokenizer::Word, Bm25Tokenizer::Trigram] {
            targets.push(
                store
                    .attach(
                        source,
                        TextAttributeToBm25 {
                            attribute,
                            tokenizer,
                        },
                    )?
                    .handle(),
            );
        }
    }
    Ok(targets)
}
