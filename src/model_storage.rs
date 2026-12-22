//! Operation-owned model reads through the same exact-acquisition boundary as
//! ordinary faculties. Model facts are frozen once; selected tensors keep their
//! native bytes and the existing GPU loaders decide how to consume them.

use std::path::Path;

use anyhow::{Context, Result};
#[cfg(any(feature = "local-embed", feature = "voice", feature = "imagine"))]
use {
    crate::storage::{AcquiringReader, FacultySnapshot},
    mary::model_collection::ModelSnapshot,
    std::sync::Arc,
    triblespace::core::repo::{SnapshotSource, StorageClose},
};

/// The shared model collection of the pile at `path`, frozen once: the exact
/// descriptor `TRIBLESPACE_COLLECTION_MODELS` names, read through a read-only
/// file descriptor of the local pile.
///
/// Local only, on purpose: a model that has not finished replicating here
/// fails to load rather than loading partly or from the network. Speech and
/// hearing copy every selected tensor to the device, so nothing stays aliased
/// to the pile once a model has loaded. WeMM does alias its tensors' mapped
/// pages; `crate::wemm` states what that asks of the pile.
#[cfg(any(
    feature = "voice-breeze",
    feature = "discord-hearing",
    feature = "wemm"
))]
pub(crate) fn models(path: &Path) -> Result<mary::model_collection::ModelPileSnapshot> {
    models_in(path, models_handle()?)
}

/// The descriptor `TRIBLESPACE_COLLECTION_MODELS` names.
#[cfg(any(
    feature = "voice-breeze",
    feature = "discord-hearing",
    feature = "wemm"
))]
pub(crate) fn models_handle() -> Result<triblespace::core::collection::CollectionHandle> {
    use crate::schemas::models::COLLECTION_SCOPE_ID;
    crate::collection_names::configured_handle(COLLECTION_SCOPE_ID)?.with_context(|| {
        format!(
            "{} must name the model collection's exact descriptor",
            crate::collection_names::override_env_name(COLLECTION_SCOPE_ID)
        )
    })
}

/// [`models`] with the descriptor named explicitly.
#[cfg(any(
    feature = "voice-breeze",
    feature = "discord-hearing",
    feature = "wemm"
))]
pub(crate) fn models_in(
    path: &Path,
    handle: triblespace::core::collection::CollectionHandle,
) -> Result<mary::model_collection::ModelPileSnapshot> {
    use crate::schemas::models::COLLECTION_SCOPE_ID;
    let store = mary::persist::read_model_pile_snapshot_read_only(path)?;
    let collection = crate::collection_names::open_exact_in(&store, COLLECTION_SCOPE_ID, handle)
        .with_context(|| format!("open the model collection in {}", path.display()))?;
    mary::model_collection::snapshot_model_collection_for(&store, collection)
        .with_context(|| format!("freeze the model collection in {}", path.display()))
}

/// Resolve on the caller's frozen local snapshot. This may run inside a
/// Storage session, so only use its workspace metadata, never re-enter it.
#[cfg(any(
    feature = "voice-breeze",
    feature = "discord-hearing",
    feature = "wemm"
))]
pub(crate) fn models_in_snapshot<
    S: triblespace::core::repo::StoreRead + triblespace::core::repo::KeyedProofRead,
>(
    storage: &crate::storage::Storage,
    snapshot: &S,
    node: &crate::storage::NodeId,
    handle: triblespace::core::collection::CollectionHandle,
) -> Result<mary::model_collection::ModelSnapshot<S>> {
    use crate::schemas::models::COLLECTION_SCOPE_ID;
    let collection = storage.read_selected_in(snapshot, node, COLLECTION_SCOPE_ID, handle)?;
    mary::model_collection::snapshot_model_collection_for(snapshot, collection).with_context(|| {
        format!(
            "freeze the model collection in {}",
            storage.path().display()
        )
    })
}

#[cfg(feature = "wemm")]
pub(crate) fn models_in_legacy_snapshot<S: triblespace::core::repo::StoreRead>(
    storage: &crate::storage::Storage,
    snapshot: &S,
    subject: ed25519_dalek::VerifyingKey,
    handle: triblespace::core::collection::CollectionHandle,
) -> Result<mary::model_collection::ModelSnapshot<S>> {
    use crate::schemas::models::COLLECTION_SCOPE_ID;
    let collection =
        storage.read_selected_legacy_in(snapshot, subject, COLLECTION_SCOPE_ID, handle)?;
    mary::model_collection::snapshot_model_collection_for(snapshot, collection).with_context(|| {
        format!(
            "freeze the model collection in {}",
            storage.path().display()
        )
    })
}

/// Freeze the model collection directly from an already-open [`crate::storage::Storage`]
/// (sharing its underlying `SharedPile` without opening a second file descriptor).
///
/// When `storage` is workspace-routed, resolves the workspace's `models` role and
/// verifies the workspace pin; otherwise falls back to `TRIBLESPACE_COLLECTION_MODELS`.
/// Strictly local-only: uses the local snapshot directly, never network acquisition.
#[cfg(any(
    feature = "voice-breeze",
    feature = "discord-hearing",
    feature = "wemm"
))]
pub(crate) fn models_from_storage(
    storage: &crate::storage::Storage,
) -> Result<mary::model_collection::ModelSnapshot<crate::storage::FacultySnapshot>> {
    use crate::schemas::models::COLLECTION_SCOPE_ID;
    use triblespace::core::repo::SnapshotSource;
    let handle = match storage.collection_routes() {
        Some(routes) => *routes
            .get(&COLLECTION_SCOPE_ID)
            .context("the selected workspace has no models role")?,
        None => models_handle()?,
    };
    storage.with_authored(|writer, _| {
        let snapshot = writer.store().snapshot()?;
        models_in_snapshot(storage, &snapshot, &writer.key().id(), handle)
    })
}

#[cfg(any(feature = "local-embed", feature = "voice", feature = "imagine"))]
pub(crate) fn with_snapshot<T>(
    path: &Path,
    model: &str,
    operation: impl FnOnce(&ModelSnapshot<AcquiringReader<FacultySnapshot>>) -> Result<T>,
) -> Result<T> {
    let runtime = Arc::new(crate::storage::runtime()?);
    let mut store = crate::storage::open_store(path)?;
    let result = (|| {
        let reader = AcquiringReader::new(store.snapshot()?, runtime);
        let snapshot = mary::model_collection::snapshot_model_collection_acquiring_in(&reader)
            .with_context(|| {
                format!(
                    "discover and freeze the native Mary collection for {model} in {}",
                    path.display()
                )
            })?;
        operation(&snapshot)
    })();
    let close = store.close().context("close model reader");
    match (result, close) {
        (Err(error), _) | (Ok(_), Err(error)) => Err(error),
        (Ok(value), Ok(())) => Ok(value),
    }
}
