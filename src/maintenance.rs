//! The attached mappings faculties defines, and the pass that keeps every
//! such index current on this host.
//!
//! A maintainer dispatches an attached collection by its descriptor, and
//! for each representation knows one canonical mapping. The Archive's BM25
//! ([`ArchiveTextBm25Mapping`], algorithm [`ARCHIVE_TEXT_BM25_MAPPING_V3`])
//! is a `PortableBM25Blob` under its own algorithm, which that canonical
//! mapping refuses, so faculties hands it to a maintainer as a registration
//! ([`mappings`]): an application that owns the generic maintenance
//! Driver chains `driver.with_registered(faculties::maintenance::mappings())`.
//!
//! [`Upkeep`] is the pass `faculties maintain --declared` runs, over these
//! attached mappings and one more registration (the WeMM one in that daemon,
//! `crate::wemm::declared::Registration`; `()` for none). It asks the store
//! which collections its records name whose algorithm is registered
//! ([`registered_targets`]: an index is named once a search kept its images,
//! or any maintenance attached a node or derived a leaf), and maintains each
//! that has work through its registration, the same call an application's
//! Driver makes.
//! No list of indexes: using an index is what declares it, and this host
//! maintains what its own records name.

use crate::archive_bm25::{ArchiveTextBm25Mapping, ARCHIVE_TEXT_BM25_MAPPING_V3};
use crate::storage::{FacultySnapshot, FacultyStore, KeyedNode, NodeKey, Storage};
use anyhow::Result;
use std::sync::Arc;
use std::time::Instant;
use triblespace::core::collection::{
    registered_targets, AttachedMapping, Collection, CollectionHandle, CollectionStoreExt,
    Mappings as _,
};
use triblespace::core::repo::SnapshotSource;

/// Extra registrations the faculty daemon can maintain as a typed node.
/// The generic Driver still supplies an Ed25519 key through Mappings.
pub trait NodeMappings: triblespace::core::collection::Mappings {
    fn maintain_keyed<'a>(
        &'a self,
        store: &'a mut FacultyStore,
        snapshot: &FacultySnapshot,
        index: CollectionHandle,
        node: &'a KeyedNode,
    ) -> triblespace::core::collection::Maintenance<'a, FacultyStore>;
}

impl NodeMappings for () {
    fn maintain_keyed<'a>(
        &'a self,
        _: &'a mut FacultyStore,
        _: &FacultySnapshot,
        _: CollectionHandle,
        _: &'a KeyedNode,
    ) -> triblespace::core::collection::Maintenance<'a, FacultyStore> {
        Box::pin(async {
            Err(
                triblespace::core::collection::CollectionRealizationError::resolution(
                    "no registered mapping",
                ),
            )
        })
    }
}

/// The attached mappings faculties defines.
pub type Mappings = AttachedMapping<ArchiveTextBm25Mapping>;

/// The attached mappings faculties defines, as one registration.
pub fn mappings() -> Mappings {
    AttachedMapping::new(ARCHIVE_TEXT_BM25_MAPPING_V3)
}

/// Where maintenance lines go: stderr in the daemon, a collector in tests,
/// an application's log.
pub type Sink = Arc<dyn Fn(&str) + Send + Sync>;

/// The line a daemon running [`Upkeep`] starts with, for the attached
/// indexes.
pub fn describe() -> String {
    format!(
        "maintain: also every attached index the pile's records name whose mapping faculties defines (archive-text-bm25-v3 {ARCHIVE_TEXT_BM25_MAPPING_V3:X}), on the CPU"
    )
}

/// The daemon's pass over the attached indexes faculties defines (`A`; `()`
/// with [`Upkeep::alone`]) and the
/// collections `D` runs. It keeps nothing between passes but what `D` keeps
/// (a bound model, say): each asks the store again.
pub struct Upkeep<D = (), A = Mappings> {
    registered: (A, D),
    sink: Sink,
}

impl<D: triblespace::core::collection::Mappings> Upkeep<D> {
    pub fn new(other: D, sink: Sink) -> Self {
        Self {
            registered: (mappings(), other),
            sink,
        }
    }
}

impl<D: triblespace::core::collection::Mappings> Upkeep<D, ()> {
    /// The pass over `other` alone, without faculties' attached mappings:
    /// for a host where another owner (an application's Driver) maintains
    /// those, so each index has one maintainer.
    pub fn alone(other: D, sink: Sink) -> Self {
        Self {
            registered: ((), other),
            sink,
        }
    }
}

impl<D, A> Upkeep<D, A>
where
    D: NodeMappings,
    A: triblespace::core::collection::Mappings,
{
    /// The registration beside faculties' attached mappings.
    pub fn other(&self) -> &D {
        &self.registered.1
    }

    /// One pass: every registered index with work is maintained, in the
    /// order the records name them. Its lines go to the sink: an attached
    /// index's one per index maintained, the other registration's its own,
    /// and one per index that could not be read or failed. Returns when the
    /// next pass is due even if the pile does not grow. Only a failure to
    /// read the store at all is an error.
    ///
    /// Typed nodes publish Archive ATTACHes and registered DERIVE leaves
    /// without local MERGEs or access to a retired signing key.
    pub fn pass(&mut self, storage: &Storage) -> Result<Option<Instant>> {
        let (registered, sink) = (&self.registered, &self.sink);
        storage.with_authored(|writer, runtime| {
            let key = writer.key();
            let store = writer.store();
            let snapshot = store.snapshot()?;
            registered.begin_pass(&snapshot);
            let targets = registered_targets(&snapshot, registered)?;
            drop(snapshot);
            for (index, algorithm) in targets {
                let snapshot = store.snapshot()?;
                let attached = registered.0.runs(algorithm);
                let kind = if attached { "attached index" } else { "index" };
                let pending = match registered.pending(&snapshot, index, algorithm) {
                    Ok(0) => continue,
                    Ok(pending) => pending,
                    Err(error) => {
                        sink(&format!("maintain: {kind} {} not read: {error}", short(index)));
                        continue;
                    }
                };
                let started = Instant::now();
                let result = match key {
                    NodeKey::Legacy(signer) => runtime.block_on(registered.maintain(
                        store, &snapshot, index, algorithm, signer,
                    )),
                    NodeKey::Keyed(node) if attached && algorithm == ARCHIVE_TEXT_BM25_MAPPING_V3 => {
                        let target = match Collection::open(&snapshot, index) {
                            Ok(target) => target,
                            Err(error) => {
                                sink(&format!("maintain: {kind} {} not read: {error}", short(index)));
                                continue;
                            }
                        };
                        runtime.block_on(store.ensure_attached_keyed_with::<ArchiveTextBm25Mapping>(
                            target, node.signer(),
                        ))
                    }
                    NodeKey::Keyed(node) if !attached => runtime.block_on(
                        registered.1.maintain_keyed(store, &snapshot, index, node),
                    ),
                    NodeKey::Keyed(_) => {
                        sink(&format!(
                            "maintain: index {} not maintained: no keyed maintenance for {algorithm:X} ({pending} pending)",
                            short(index)
                        ));
                        continue;
                    }
                };
                drop(snapshot);
                match result {
                    Ok(after) if attached => {
                        let left = registered
                            .pending(&after, index, algorithm)
                            .map_or_else(|error| format!("unknown ({error})"), |n| n.to_string());
                        sink(&format!(
                            "maintain: attached index {}: {pending} lagging foundation(s) attached in {:.1} s, {left} left",
                            short(index),
                            started.elapsed().as_secs_f64()
                        ));
                    }
                    Ok(_) => {}
                    Err(error) => sink(&format!("maintain: {kind} {} failed: {error} ({pending} pending)", short(index))),
                }
            }
            Ok(())
        })?;
        Ok(self.registered.due())
    }
}

fn short(handle: CollectionHandle) -> String {
    hex::encode(&handle.raw[..8])
}

pub mod workspace;

// The CPU owner also needs the canonical representations the generic driver
// supports. Keep them distinct from mappings(): the GPU daemon's registrations
// must not silently take over CPU work when its binary is updated.
use triblespace::core::blob::encodings::entity_id_set::{
    EntityIdSetBlob, GENID_ATTRIBUTE_VALUES_MAPPING_V1,
};
use triblespace::core::blob::encodings::succinctarchive::{
    Rank9AcceleratedSuccinctArchiveBlob, SuccinctArchiveBlob,
};
use triblespace::core::collection::{
    latest, lww_register, succinctarchive_union, CanonicalAttachment,
};
use triblespace_paths::{PathSummaryBlob, REGULAR_PATH_MAPPING_V1};
use triblespace_search::text_bm25::{TextAttributeToBm25, TEXT_ATTRIBUTE_TO_BM25};

pub type CpuMappings = (
    Mappings,
    (
        AttachedMapping<CanonicalAttachment<SuccinctArchiveBlob>>,
        (
            AttachedMapping<CanonicalAttachment<Rank9AcceleratedSuccinctArchiveBlob>>,
            (
                AttachedMapping<CanonicalAttachment<latest::LatestBlob>>,
                (
                    AttachedMapping<CanonicalAttachment<lww_register::LwwRegisterBlob>>,
                    (
                        AttachedMapping<TextAttributeToBm25>,
                        (
                            AttachedMapping<CanonicalAttachment<EntityIdSetBlob>>,
                            AttachedMapping<CanonicalAttachment<PathSummaryBlob>>,
                        ),
                    ),
                ),
            ),
        ),
    ),
);

/// Executable registrations for the CPU workspace owner, used for both
/// discovery and dispatch. Unknown/retired algorithm IDs are never selected
/// merely because their representation resembles a supported one.
pub fn cpu_mappings() -> CpuMappings {
    (
        mappings(),
        (
            AttachedMapping::new(succinctarchive_union::SIMPLE_TO_SUCCINCT_MAPPING_V1),
            (
                AttachedMapping::new(
                    succinctarchive_union::current_rank9_accelerated_mapping_algorithm(),
                ),
                (
                    AttachedMapping::new(latest::LATEST_STATES_MAPPING_V1),
                    (
                        AttachedMapping::new(lww_register::REGISTER_COORDINATES_MAPPING_V1),
                        (
                            AttachedMapping::new(TEXT_ATTRIBUTE_TO_BM25),
                            (
                                AttachedMapping::new(GENID_ATTRIBUTE_VALUES_MAPPING_V1),
                                AttachedMapping::new(REGULAR_PATH_MAPPING_V1),
                            ),
                        ),
                    ),
                ),
            ),
        ),
    )
}
