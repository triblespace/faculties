//! The one model the faculties search with: WeMM-Embedding-9B, native CUDA
//! on a GB10, which places text, images and documents in one
//! 4096-dimensional space. Files, Memory and Knowledge each derive a collection of
//! NVFP4 rows from their own source collection through
//! [`triblespace_search::semantic_wemm`], keyed by content handle, and join it
//! at the point of use with `find!`.
//!
//! The model lives in the working pile's `models` collection, the exact
//! descriptor `TRIBLESPACE_COLLECTION_MODELS` names, like every other model,
//! and `WEMM_ROOT` names its complete root. Its tokenizer, configuration and
//! chat template are part of that root ([`mary::ingest::RootParts`]) and are
//! read from the same facts as the weights; there is no asset directory.
//!
//! Nobody runs an index command. Only a process with this runtime bound can
//! compute the rows (`DeriveMapping::computable_here`), so the CPU
//! maintenance daemon leaves them alone, and `faculties maintain` binds one
//! [`Session`] and derives what is missing whenever the pile grows. Queries
//! score whatever rows exist and say how many foundations have none yet.
//!
//! Binding aliases the pile's mapped pages straight into CUDA, so those pages
//! must not change until the process ends. A dedicated model pile met that by
//! never being written. The working pile meets it by being append-only: every
//! writer appends after the prefix this binding observed, a compaction writes
//! a new file (renaming it over the path leaves this process's mapping on the
//! old inode, intact, until it exits), and the one operation that shortens a
//! pile in place, `trible pile amputate`, is a manual repair of a torn tail,
//! which lies after any prefix a snapshot could observe. Nobody may run it, or
//! truncate the file any other way, while a WeMM process is bound. The checks
//! below are diagnostics, not proof of that.
//!
//! [`COPY_WEIGHTS_ENV`]` = 1` instead copies every weight into device memory
//! at bind, so forwards never read the mapped pile pages. It costs device
//! memory and bind time, and is off unless chosen. On a GB10 that device
//! memory is host RAM no cgroup limit sees, so the bind refuses unless host
//! `MemAvailable` covers the weights plus [`COPY_MIN_FREE_ENV`]'s margin.
//! Only the payload is counted; the margin must also cover what the copy
//! costs beyond it (CubeCL's pooling and the copy-time host staging, about
//! 4.7 GiB for WeMM-9B), so a margin of 0 can overshoot `MemAvailable`.
//! Two device-copy binds on one host take turns ([`copy_lock_path`]): each
//! reads `MemAvailable` only after the one before it has finished copying.
//! [`probe`] is an optional self-check for the maintenance daemon.
//!
//! [`PROFILE_ENV`] chooses the kernel profile, and with it which index a
//! process derives and searches: `bf16` (the default) runs every projection
//! in BF16 from a BF16 root, `w4a4` runs the decoder's 248 projections as
//! NVFP4 W4A4 from a root that stores them as NVFP4 (`models_import wemm`),
//! and `w4a4-vw4a16` runs that decoder and the vision tower's 83 NVFP4
//! linears on the W4A16 lane from a root that stores both as NVFP4
//! (`models_import wemm --vision-nvfp4`).
//! The model collection, the root and the profile are all the index's
//! identity (JP, 2026-11-10: an index describes fully where its model lives),
//! so each configuration has its own indexes, and a process only ever
//! computes and scores rows of the one it actually bound: a query never reads
//! another collection's or profile's index, and an index of this
//! configuration without rows is refused, not answered from another. The
//! root is resolved only within the collection `TRIBLESPACE_COLLECTION_MODELS`
//! names, never searched for in another, and the collection recorded is the
//! one the bind read it from. Moving the model to another collection
//! therefore gives new indexes, derived again. The daemon and every query
//! read the same three variables, so they agree exactly when they are
//! configured alike.

pub mod declared;
pub mod probe;
pub mod resident;

use crate::pile_watch::BackingIdentity;
use crate::storage::{AcquiringReader, FacultyStore};
use anyhow::{Context, Result};
use ed25519_dalek::SigningKey;
use mary::models::qwen3_5::input_codec::InputCodec;
use mary::models::qwen3_5::native::{device_identity, Assets, NativeWemm};
use mary::nn::cuda_bf16_alias::{CudaBf16Aliases, WeightResidence};
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use triblespace::core::blob::encodings::simplearchive::SimpleArchive;
use triblespace::core::blob::Blob;
use triblespace::core::collection::{
    Collection, CollectionHandle, CollectionOperationError, CollectionRealizationError,
    CollectionSnapshotExt, CollectionStoreExt, DeriveMapping,
};
use triblespace::core::inline::encodings::UnknownInline;
use triblespace::core::repo::async_store::AsyncBlobStoreAcquire;
use triblespace::core::repo::Store;
use triblespace::core::repo::StoreRead;
use triblespace::core::trible::Fragment;
use triblespace::prelude::*;
use triblespace_search::nvfp4::{NvFp4CosineIndex, NvFp4CosineSet, ReconstructedCosines};
use triblespace_search::schemas::Embedding;
use triblespace_search::semantic_wemm::{
    collection_hex, with_wemm_runtime, WemmIdentity, WemmIndex, WemmProfile, WemmRuntime,
    DEFAULT_WINDOW_CAP,
};

type Index = WemmIndex<Embedding>;
/// A WeMM index: the derived collection of NVFP4 rows.
pub type Target = Collection<NvFp4CosineSet<Embedding>>;

/// WeMM-Embedding-9B's BF16 tensors, one alias registration each.
const ROLES: usize = 759;

/// The kernel profile: `bf16` or unset for every projection in BF16 (the
/// default), `w4a4` for the decoder's projections as NVFP4 W4A4 from a root
/// that stores them as NVFP4, `w4a4-vw4a16` for that decoder plus the vision
/// tower's 83 NVFP4 linears on the W4A16 lane, from a root that stores both
/// as NVFP4 (`models_import wemm --vision-nvfp4`). Read once, when a
/// [`Session`] binds; `WEMM_ROOT` must name a root of the matching kind, or
/// the bind is refused.
pub const PROFILE_ENV: &str = "WEMM_PROFILE";

/// The kernel profile [`PROFILE_ENV`]'s value chooses. Any value other than
/// unset, `bf16`, `w4a4` or `w4a4-vw4a16` is refused, so a typo never
/// silently selects the default (and with it another index).
pub fn profile_from_env_value(value: Option<&std::ffi::OsStr>) -> Result<WemmProfile> {
    let Some(value) = value else {
        return Ok(WemmProfile::Bf16);
    };
    value.to_str().and_then(WemmProfile::parse).with_context(|| {
        format!(
            "{PROFILE_ENV} must be bf16 (every projection in BF16, the default), w4a4 (the decoder's projections as NVFP4 W4A4, from a root that stores them so), w4a4-vw4a16 (that decoder and the vision linears as NVFP4 on W4A16, from a root that stores both so) or unset; got {value:?}"
        )
    })
}

/// Which of a root's linears it stores as NVFP4 leaves: what decides the
/// one profile it can be bound with.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct StoredNvfp4 {
    /// Decoder projections (`gdn_mixer::is_decoder_projection`).
    decoder: bool,
    /// Vision linears (`gdn_mixer::is_vision_nvfp4_linear`).
    vision: bool,
}

/// What `root` stores as NVFP4 leaves, by the names of its NVFP4 members.
/// An NVFP4 member of any other name says nothing about either (open world).
fn stored_nvfp4(
    facts: &TribleSet,
    store: &impl triblespace::core::repo::BlobStoreGet,
    root: Id,
) -> Result<StoredNvfp4> {
    use mary::format::attrs;
    use mary::leaf::leaf;
    use mary::models::qwen3_5::gdn_mixer::{is_decoder_projection, is_vision_nvfp4_linear};
    use triblespace::core::blob::encodings::tensor::elements::NVFP4;
    let mut stored = StoredNvfp4::default();
    for (path,) in find!(
        (path: Inline<inlineencodings::Handle<blobencodings::UTF8String>>),
        pattern!(facts, [
            { root @ attrs::member: _?member },
            { _?member @ attrs::safetensor_path: ?path, attrs::weight: _?weight },
            { _?weight @ leaf::<NVFP4, 2>(): _?leaf }
        ])
    ) {
        let name: anybytes::View<str> = store
            .get(path)
            .map_err(|e| anyhow::anyhow!("WEMM_ROOT {root:X}: read an NVFP4 member's name: {e}"))?;
        stored.decoder |= is_decoder_projection(&name);
        stored.vision |= is_vision_nvfp4_linear(&name);
    }
    Ok(stored)
}

/// Refuse a root `profile` cannot run, before any device work. An NVFP4
/// profile never quantizes at load, so the root names the exact weights its
/// kernels read: `w4a4` needs a root storing its decoder projections, and
/// only them, as NVFP4; `w4a4-vw4a16` one storing both its decoder
/// projections and its vision linears so; `bf16` a root storing neither.
fn require_root_fits(profile: WemmProfile, root: Id, stored: StoredNvfp4) -> Result<()> {
    let wants = match profile {
        WemmProfile::Bf16 => StoredNvfp4 {
            decoder: false,
            vision: false,
        },
        WemmProfile::W4a4 => StoredNvfp4 {
            decoder: true,
            vision: false,
        },
        WemmProfile::W4a4Vw4a16 => StoredNvfp4 {
            decoder: true,
            vision: true,
        },
    };
    if stored == wants {
        return Ok(());
    }
    let kind = |nvfp4: bool| if nvfp4 { "as NVFP4" } else { "in BF16" };
    let fits = match stored {
        StoredNvfp4 {
            decoder: false,
            vision: false,
        } => "unset it (bf16)",
        StoredNvfp4 {
            decoder: true,
            vision: false,
        } => "set it to w4a4",
        StoredNvfp4 {
            decoder: true,
            vision: true,
        } => "set it to w4a4-vw4a16",
        StoredNvfp4 {
            decoder: false,
            vision: true,
        } => "no profile runs this root",
    };
    anyhow::bail!(
        "WEMM_ROOT {root:X} stores its decoder projections {} and its vision linears {}, which {PROFILE_ENV}={} cannot run (it binds only a root storing them {} and {}, made by `models_import wemm`); {fits}, or name the root this profile runs",
        kind(stored.decoder),
        kind(stored.vision),
        profile.label(),
        kind(wants.decoder),
        kind(wants.vision),
    )
}

/// Refuse a runtime whose identity, read from what was bound, is not the one
/// asked for: another collection, root or profile would put rows under an
/// index the configuration does not name. There is no fallback.
fn require_bound_as_asked(
    bound: WemmIdentity,
    asked: WemmIdentity,
    profile: WemmProfile,
) -> Result<()> {
    anyhow::ensure!(
        bound == asked,
        "TRIBLESPACE_COLLECTION_MODELS {} / WEMM_ROOT {:X} under {PROFILE_ENV}={} bound as collection {}, root {:X}, profile {:X}",
        collection_hex(asked.model_collection),
        asked.model_root,
        profile.label(),
        collection_hex(bound.model_collection),
        bound.model_root,
        bound.kernel_profile
    );
    Ok(())
}

/// `1` copies the model's weights into device memory at bind; unset or `0`
/// leaves them read in place from the pile's mapped pages (the default).
/// Read once, when a [`Session`] binds.
pub const COPY_WEIGHTS_ENV: &str = "WEMM_COPY_WEIGHTS";

/// The weight residence [`COPY_WEIGHTS_ENV`]'s value chooses. Any value
/// other than unset, `0` or `1` is refused, so a typo never silently selects
/// the default.
pub fn residence_from_env_value(value: Option<&std::ffi::OsStr>) -> Result<WeightResidence> {
    match value.map(|v| v.to_str()) {
        None => Ok(WeightResidence::PileAliased),
        Some(Some("0")) => Ok(WeightResidence::PileAliased),
        Some(Some("1")) => Ok(WeightResidence::DeviceCopy),
        Some(other) => anyhow::bail!(
            "{COPY_WEIGHTS_ENV} must be 1 (copy weights to device memory), 0 or unset (read them zero-copy from the pile); got {other:?}"
        ),
    }
}

/// The short name of a residence in logs and probe provenance.
pub fn residence_name(residence: WeightResidence) -> &'static str {
    match residence {
        WeightResidence::PileAliased => "pile-aliased",
        WeightResidence::DeviceCopy => "device-copy",
    }
}

/// The line a bind ends with.
pub fn bind_note(
    roles: usize,
    pile: &Path,
    seconds: f64,
    residence: WeightResidence,
    copied_bytes: u64,
) -> String {
    let weights = match residence {
        WeightResidence::DeviceCopy => format!(
            "weights copied to device memory ({:.2} GiB, {COPY_WEIGHTS_ENV}=1)",
            copied_bytes as f64 / (1u64 << 30) as f64
        ),
        WeightResidence::PileAliased => "weights read zero-copy from the pile".to_owned(),
    };
    format!(
        "wemm: bound {roles} tensors from {} in {seconds:.1} s; {weights}",
        pile.display()
    )
}

/// The bytes host `MemAvailable` must exceed the weights by before
/// [`COPY_WEIGHTS_ENV`]` = 1` may copy them; unset means
/// [`DEFAULT_COPY_MIN_FREE_BYTES`]. A decimal byte count; anything else is
/// refused rather than read as the default.
///
/// It is not only headroom. The admission counts the weights' payload bytes
/// and nothing else, while the copy costs more than that at its peak:
/// CubeCL's pool reserves device memory beyond the payload (0.91 GiB for
/// WeMM-9B), and the copy stages transient host buffers (up to 3.79 GiB
/// measured for WeMM-9B on sky, 2026-11-10). This margin must cover both, so
/// a margin below about 4.7 GiB, 0 among them, can admit a bind whose peak
/// overshoots `MemAvailable`.
pub const COPY_MIN_FREE_ENV: &str = "WEMM_COPY_MIN_FREE_BYTES";

/// 16 GiB. On a GB10 a device copy is host RAM that neither `MemoryMax` nor
/// RSS nor earlyoom sees, so a bind with copying on is admitted only while
/// `MemAvailable` covers the weights' payload bytes plus this margin. Measured
/// on sky 2026-11-10 under the daemon's CubeCL configuration (default
/// pooling) for the 16,783,407,584 payload bytes of WeMM-Embedding-9B BF16:
/// CubeCL reserved 17,758,986,752 bytes of device memory (0.91 GiB over the
/// payload), and the copy phase held two further host buffers of about
/// 2.03 GB each for about a second (3.79 GiB). That is 4.70 GiB over the
/// payload at the bind's peak. The rest, 11.3 GiB, is what the box keeps at
/// that peak: sky's earlyoom sends SIGTERM at 5% of its 121.6 GiB (6.08 GiB),
/// so the peak stays about 5 GiB above it, and 15.1 GiB stays free once the
/// transient has gone. With these weights a copy needs about 31.6 GiB.
pub const DEFAULT_COPY_MIN_FREE_BYTES: u64 = 16 << 30;

/// The margin [`COPY_MIN_FREE_ENV`]'s value chooses.
pub fn copy_min_free_from_env_value(value: Option<&std::ffi::OsStr>) -> Result<u64> {
    match value.map(|v| v.to_str()) {
        None => Ok(DEFAULT_COPY_MIN_FREE_BYTES),
        Some(Some(text)) if !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()) => text
            .parse()
            .with_context(|| format!("{COPY_MIN_FREE_ENV} {text:?} does not fit in 64 bits")),
        Some(other) => anyhow::bail!(
            "{COPY_MIN_FREE_ENV} must be a decimal byte count, or unset for {DEFAULT_COPY_MIN_FREE_BYTES}; got {other:?}"
        ),
    }
}

/// `MemAvailable` in bytes from the text of `/proc/meminfo`, or `None` when
/// the line is missing or unreadable.
pub fn mem_available_bytes(meminfo: &str) -> Option<u64> {
    let line = meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemAvailable:"))?;
    let kib = line.trim().strip_suffix("kB")?.trim().parse::<u64>().ok()?;
    kib.checked_mul(1024)
}

/// The admission decision for copying weights to device memory: refused
/// unless `mem_available` (bytes; `None` when it could not be read) is at
/// least `copy_bytes + min_free`. Refusal is the only alternative; nothing
/// falls back to reading the weights zero-copy.
pub fn admit_copy(
    mem_available: Option<u64>,
    copy_bytes: u64,
    min_free: u64,
) -> std::result::Result<(), String> {
    let gib = |bytes: u64| bytes as f64 / (1u64 << 30) as f64;
    let Some(available) = mem_available else {
        return Err(format!(
            "{COPY_WEIGHTS_ENV}=1 refused: host MemAvailable could not be read from /proc/meminfo, so a device copy of {copy_bytes} bytes cannot be admitted; unset {COPY_WEIGHTS_ENV} to read the weights zero-copy from the pile"
        ));
    };
    let needed = copy_bytes.checked_add(min_free);
    if needed.is_some_and(|needed| available >= needed) {
        return Ok(());
    }
    if copy_bytes == 0 {
        // The check made before any tensor is selected: only the margin.
        return Err(format!(
            "{COPY_WEIGHTS_ENV}=1 refused before copying: {COPY_MIN_FREE_ENV} alone, {min_free} bytes ({:.2} GiB) to keep free beyond the weights, exceeds host MemAvailable {available} bytes ({:.2} GiB), before any weight is counted; unset {COPY_WEIGHTS_ENV} to read the weights zero-copy from the pile",
            gib(min_free),
            gib(available)
        ));
    }
    let needed = needed.map_or_else(|| "more than 2^64".to_owned(), |n| n.to_string());
    Err(format!(
        "{COPY_WEIGHTS_ENV}=1 refused before copying: the weights need {copy_bytes} bytes ({:.2} GiB) of device memory, which on this box is host RAM, and {COPY_MIN_FREE_ENV} keeps {min_free} bytes ({:.2} GiB) free beyond them, {needed} bytes in all, but host MemAvailable is {available} bytes ({:.2} GiB); unset {COPY_WEIGHTS_ENV} to read the weights zero-copy from the pile",
        gib(copy_bytes),
        gib(min_free),
        gib(available)
    ))
}

/// What a query asks about: text, or a stored content (by its handle; its
/// bytes are the pile's) read the way the index reads it (an image whole,
/// the text of text, HTML or a PDF).
#[derive(Clone, Copy)]
pub enum Query<'a> {
    Text(&'a str),
    Content(resident::ContentHandle),
}

/// One bound model, reused by every index and query of a process: a bind
/// costs 30 to 110 s. Deliberately not `Send`; it lends its runtime only to
/// synchronous work on this thread.
pub struct Session {
    runtime: Arc<Mutex<WemmRuntime>>,
    identity: WemmIdentity,
    profile: WemmProfile,
    residence: WeightResidence,
    tokenizer: Option<Id>,
    model: PathBuf,
    backing: BackingIdentity,
    /// Keeps the mapped model pile snapshot alive while weights alias its pages
    /// (`WeightResidence::PileAliased`); dropped once copied under `DeviceCopy`.
    _source: Option<Box<dyn std::any::Any + Send + Sync>>,
}

/// Everything a binding needs that is decided on the CPU: the frozen model
/// collection, the selected root, and the assets read from that root.
pub struct Resolved<S = triblespace::core::repo::pile::PileSnapshot> {
    pub snapshot: mary::model_collection::ModelSnapshot<S>,
    pub collection: Collection<SimpleArchive>,
    pub root: Id,
    pub assets: Assets,
}

/// Resolve the model `root` from the `models` collection `handle` of the pile
/// at `pile`, with no device: open the pile read-only, freeze that exact
/// collection, require the root to be stated by it, and read its tokenizer,
/// configuration and chat template from its core (refused when it has none:
/// a member-only root is not a complete WeMM model).
pub fn resolve(pile: &Path, handle: CollectionHandle, root: Id) -> Result<Resolved> {
    resolve_snapshot(
        pile,
        handle,
        root,
        crate::model_storage::models_in(pile, handle)?,
    )
}

fn resolve_workspace(
    pile: &Path,
    handle: CollectionHandle,
    root: Id,
    signer: ed25519_dalek::VerifyingKey,
) -> Result<Resolved> {
    let store = mary::persist::read_model_pile_snapshot_read_only(pile)?;
    let collection = crate::collection_names::open_workspace_read_in(&store, signer, handle)?;
    let snapshot = mary::model_collection::snapshot_model_collection_for(&store, collection)?;
    resolve_snapshot(pile, handle, root, snapshot)
}

fn resolve_snapshot<S: BlobStoreGet>(
    pile: &Path,
    handle: CollectionHandle,
    root: Id,
    snapshot: mary::model_collection::ModelSnapshot<S>,
) -> Result<Resolved<S>> {
    let collection = Collection::<SimpleArchive>::open(snapshot.store(), handle)
        .map_err(|error| anyhow::anyhow!("open the model collection: {error}"))?;
    anyhow::ensure!(
        find!((attribute: Id, value: Inline<UnknownInline>),
            snapshot.facts().pattern::<UnknownInline>(root.to_inline(), attribute, value)
        )
        .next()
        .is_some(),
        "WEMM_ROOT {root:X} is not stated by the model collection {} (TRIBLESPACE_COLLECTION_MODELS) of {}; a root is resolved only in the collection named, never looked for in another",
        collection_hex(handle),
        pile.display()
    );
    let assets = Assets::from_model_root(snapshot.facts(), snapshot.store(), root)
        .map_err(anyhow::Error::msg)?;
    Ok(Resolved {
        snapshot,
        collection,
        root,
        assets,
    })
}

/// What a bind is asked for: the model collection and the root in it, the
/// kernel profile, where its weights go, and for a device copy the margin
/// [`COPY_MIN_FREE_ENV`] chose.
struct BindRequest {
    collection: CollectionHandle,
    root: Id,
    profile: WemmProfile,
    residence: WeightResidence,
    copy_min_free: u64,
}

impl BindRequest {
    fn from_env() -> Result<Self> {
        // The exact descriptor TRIBLESPACE_COLLECTION_MODELS names, as for
        // every model: the root is resolved in it and nowhere else.
        Self::for_collection(crate::model_storage::models_handle()?)
    }

    fn for_collection(collection: CollectionHandle) -> Result<Self> {
        let root = std::env::var("WEMM_ROOT")
            .context("WEMM_ROOT is not set; it names the WeMM model root")?;
        let root = Id::from_hex(&root).context("WEMM_ROOT is not a 32-hex-digit id")?;
        let profile = profile_from_env_value(std::env::var_os(PROFILE_ENV).as_deref())?;
        let residence = residence_from_env_value(std::env::var_os(COPY_WEIGHTS_ENV).as_deref())?;
        // Read only when copying, so a malformed margin never stops a
        // zero-copy bind.
        let copy_min_free = match residence {
            WeightResidence::DeviceCopy => {
                copy_min_free_from_env_value(std::env::var_os(COPY_MIN_FREE_ENV).as_deref())?
            }
            WeightResidence::PileAliased => 0,
        };
        Ok(Self {
            collection,
            root,
            profile,
            residence,
            copy_min_free,
        })
    }
}

/// The model `WEMM_ROOT` and [`PROFILE_ENV`] name in the collection
/// `TRIBLESPACE_COLLECTION_MODELS` names, as an index identity, without
/// opening the model: what an asker names in its query
/// ([`resident::text_embedding`]) and the indexes it reads. A bind of the
/// same environment records exactly this identity (it is refused otherwise).
pub fn identity_from_env() -> Result<WemmIdentity> {
    identity_in(crate::model_storage::models_handle()?)
}

fn identity_in(model_collection: CollectionHandle) -> Result<WemmIdentity> {
    let root =
        std::env::var("WEMM_ROOT").context("WEMM_ROOT is not set; it names the WeMM model root")?;
    let model_root = Id::from_hex(&root).context("WEMM_ROOT is not a 32-hex-digit id")?;
    let profile = profile_from_env_value(std::env::var_os(PROFILE_ENV).as_deref())?;
    Ok(WemmIdentity {
        model_collection,
        model_root,
        kernel_profile: profile.id(),
    })
}

fn identity_for_storage(storage: &crate::storage::Storage) -> Result<WemmIdentity> {
    use crate::schemas::models::COLLECTION_SCOPE_ID;
    if let Some(models) = storage.models_collection() {
        let identity = identity_in(models)?;
        storage.with_authored(|writer, runtime| {
            let reader = AcquiringReader::new(writer.store().snapshot()?, runtime.clone());
            storage.read_selected_in(
                &reader,
                &writer.key().id(),
                COLLECTION_SCOPE_ID,
                models,
            )?;
            Ok(())
        })?;
        return Ok(identity);
    }
    if storage.collection_routes().is_some() {
        anyhow::bail!("the selected workspace has no models role");
    }
    identity_from_env()
}

/// A text or content query embedded by the resident maintainer
/// ([`resident::text_embedding`], [`resident::content_embedding`]), ready to
/// score any index of its model on the CPU. Holds no model and no device.
pub struct Asked {
    identity: WemmIdentity,
    profile: WemmProfile,
    asked: AskedFor,
    embedding: Vec<f32>,
}

/// The one query an [`Asked`] answer scores.
#[derive(PartialEq)]
enum AskedFor {
    Text(String),
    Content(resident::ContentHandle),
}

impl Asked {
    /// `text`, embedded by the model the selected workspace's `models` role
    /// (with READ admission) or the standalone environment names, waiting at
    /// most `wait` for the maintainer.
    pub fn text(storage: &crate::storage::Storage, text: &str, wait: Duration) -> Result<Self> {
        Self::text_as(storage, identity_for_storage(storage)?, text, wait)
    }

    /// `text`, embedded by the model `identity` names.
    pub fn text_as(
        storage: &crate::storage::Storage,
        identity: WemmIdentity,
        text: &str,
        wait: Duration,
    ) -> Result<Self> {
        let profile = known_profile(identity)?;
        let embedding = resident::text_embedding(storage, identity, text, wait)?;
        Ok(Self {
            identity,
            profile,
            asked: AskedFor::Text(text.to_owned()),
            embedding,
        })
    }

    /// The stored `content`, read the way the index reads it and embedded
    /// by the model the selected workspace's `models` role (with READ
    /// admission) or the standalone environment names, waiting at most `wait`
    /// for the maintainer.
    pub fn content(
        storage: &crate::storage::Storage,
        content: resident::ContentHandle,
        wait: Duration,
    ) -> Result<Self> {
        Self::content_as(storage, identity_for_storage(storage)?, content, wait)
    }

    /// The stored `content`, embedded by the model `identity` names.
    pub fn content_as(
        storage: &crate::storage::Storage,
        identity: WemmIdentity,
        content: resident::ContentHandle,
        wait: Duration,
    ) -> Result<Self> {
        let profile = known_profile(identity)?;
        let embedding = resident::content_embedding(storage, identity, content, wait)?;
        Ok(Self {
            identity,
            profile,
            asked: AskedFor::Content(content),
            embedding,
        })
    }

    pub fn identity(&self) -> WemmIdentity {
        self.identity
    }

    /// The query's cosines over `index`'s rows, on the CPU.
    pub fn score(&self, index: &NvFp4CosineIndex<Embedding>) -> Result<ReconstructedCosines> {
        index
            .reconstructed_cosines(&self.embedding)
            .map_err(|e| anyhow::anyhow!("score the WeMM index: {e}"))
    }

    /// [`Session::cosines`] for this query: the rows of `source`'s index of
    /// this model, as they stand, scored on the CPU.
    pub fn cosines(
        &self,
        store: &mut FacultyStore,
        source: Collection<SimpleArchive>,
        attributes: &[Id],
        runtime: &Arc<tokio::runtime::Runtime>,
    ) -> Result<Scores> {
        let reader = AcquiringReader::new(store.snapshot()?, runtime.clone());
        let target = register_index(store, source, attributes, self.identity, &reader)?.1;
        let reader = AcquiringReader::new(store.snapshot()?, runtime.clone());
        let missing = crate::storage::underived(&reader, source, target)?;
        let index = reader
            .collection_acquiring(target)?
            .view::<NvFp4CosineIndex<Embedding>>()?;
        let cosines = if index.is_empty() {
            ReconstructedCosines::default()
        } else {
            self.score(&index)?
        };
        Ok(Scores {
            cosines,
            missing,
            profile: self.profile,
        })
    }
}

fn known_profile(identity: WemmIdentity) -> Result<WemmProfile> {
    WemmProfile::of(identity.kernel_profile).with_context(|| {
        format!(
            "kernel profile {:X} is not one this build knows",
            identity.kernel_profile
        )
    })
}

/// Who scores a query: a bound session in this process, or the resident
/// maintainer's embedding of it ([`Asked`]). Every query call site asks the
/// resident; a bound session scores for a host that holds the model itself.
#[derive(Clone, Copy)]
pub enum Scorer<'a> {
    Bound(&'a Session),
    Asked(&'a Asked),
}

impl Scorer<'_> {
    /// `query`'s cosines over the rows of `source`'s index as they stand.
    pub fn cosines(
        &self,
        store: &mut FacultyStore,
        source: Collection<SimpleArchive>,
        attributes: &[Id],
        runtime: &Arc<tokio::runtime::Runtime>,
        query: Query<'_>,
    ) -> Result<Scores> {
        match (self, query) {
            (Scorer::Bound(session), query) => {
                session.cosines(store, source, attributes, runtime, query)
            }
            (Scorer::Asked(asked), query) => {
                let matches = match (&asked.asked, query) {
                    (AskedFor::Text(asked), Query::Text(text)) => asked == text,
                    (AskedFor::Content(asked), Query::Content(content)) => *asked == content,
                    _ => false,
                };
                anyhow::ensure!(
                    matches,
                    "a resident WeMM answer scores only the query it was asked for"
                );
                asked.cosines(store, source, attributes, runtime)
            }
        }
    }
}

/// The index of `identity` over `attributes` of `source`: one descriptor
/// from every machine, registered idempotently.
fn register_index(
    store: &mut impl crate::storage::FacultyAccess,
    source: Collection<SimpleArchive>,
    attributes: &[Id],
    identity: WemmIdentity,
    reader: &impl StoreRead,
) -> Result<(Index, Target)> {
    let mapping = Index::new(attributes.iter().copied(), identity, DEFAULT_WINDOW_CAP)?;
    // A selected source may carry keyed quorums or custom capabilities.
    // Copy its binding facts without projecting them into legacy keys.
    let target = store.derive_with(source, mapping.clone(), source.policy_bindings(reader)?)?;
    Ok((mapping, target))
}

/// How long a device-copy bind waits for another one on this host to finish
/// copying before it is refused. A bind takes 30 to 110 s, so this is a
/// few binds; the wait never hangs on a holder that is stuck.
pub const COPY_LOCK_WAIT: Duration = Duration::from_secs(300);

/// The file every device-copy bind of this user locks:
/// `$HOME/.cache/wemm-device-copy.lock`, or `None` without `HOME`.
///
/// `MemAvailable` is read once per bind, so two binds that read it at the
/// same moment (a `faculties maintain` restart overlapping a Memory, Knowledge or
/// Files command) would each be admitted against memory only one of them
/// can have, and together take twice the copy. So a bind takes an exclusive
/// `flock` on this file before it reads `MemAvailable` and keeps it until
/// its copy and the flushes after each tensor have completed, when the copy
/// is already in device memory and so in the next reader's `MemAvailable`.
/// A second bind waits up to [`COPY_LOCK_WAIT`], then is refused. A process
/// that dies releases its lock with its file descriptors. The file is never
/// removed: removing a held lock file would let the next bind lock a new
/// file beside it. One fixed rule with no fallback, so every process finds
/// the same file; it covers the processes of one user, which is every WeMM
/// process on sky. Zero-copy binds take no lock. A `HOME` that is empty or
/// relative names no fixed file (each working directory would get its own),
/// so it counts as unset.
pub fn copy_lock_path() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|home| home.is_absolute())
        .map(|home| home.join(".cache/wemm-device-copy.lock"))
}

/// An exclusive advisory lock (`flock`) on a file that is never removed,
/// released when it is dropped.
struct CopyLock {
    _file: std::fs::File,
}

impl CopyLock {
    /// Lock `path`, creating it and its directory if need be, waiting at
    /// most `wait` while another holder has it.
    fn acquire(path: &Path, wait: Duration) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        }
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .with_context(|| format!("open the WeMM device-copy lock {}", path.display()))?;
        let started = Instant::now();
        let mut waiting = false;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Self { _file: file }),
                Err(std::fs::TryLockError::WouldBlock) => {}
                Err(std::fs::TryLockError::Error(error)) => {
                    return Err(error).with_context(|| format!("lock {}", path.display()))
                }
            }
            let waited = started.elapsed();
            if waited >= wait {
                anyhow::bail!(
                    "{COPY_WEIGHTS_ENV}=1 refused: another device copy on this host still holds {} after {:.1} s; each copy waits for the one before it, so that it reads MemAvailable after that copy is in device memory, and gives up after {} s; retry once that one has bound, or unset {COPY_WEIGHTS_ENV} to read the weights zero-copy from the pile",
                    path.display(),
                    waited.as_secs_f64(),
                    wait.as_secs_f64()
                );
            }
            if !waiting {
                eprintln!(
                    "wemm: waiting for another device copy on this host to finish ({} is held)",
                    path.display()
                );
                waiting = true;
            }
            std::thread::sleep((wait - waited).min(Duration::from_millis(100)));
        }
    }
}

/// Where a device-copy bind reads the host's memory and whom it takes turns
/// with: `/proc/meminfo` and [`copy_lock_path`], or a test's stand-ins.
struct CopyHost {
    meminfo: PathBuf,
    lock: Option<PathBuf>,
    wait: Duration,
}

impl CopyHost {
    fn this_host() -> Self {
        Self {
            meminfo: PathBuf::from("/proc/meminfo"),
            lock: copy_lock_path(),
            wait: COPY_LOCK_WAIT,
        }
    }
}

/// A device copy admitted against one `MemAvailable` reading: the margin
/// alone when it begins, then the weights as each tensor is selected. It
/// holds the host's copy lock from before the reading until it is dropped.
struct CopyAdmission {
    available: u64,
    min_free: u64,
    selected: u64,
    _lock: CopyLock,
}

impl CopyAdmission {
    /// Take the host's copy lock, then read `MemAvailable` and admit the
    /// margin alone; an unreadable `MemAvailable` is refused.
    fn begin(host: &CopyHost, min_free: u64) -> Result<Self> {
        let path = host.lock.as_deref().with_context(|| {
            format!("{COPY_WEIGHTS_ENV}=1 refused: HOME is not set, so the device-copy lock $HOME/.cache/wemm-device-copy.lock cannot be found")
        })?;
        let lock = CopyLock::acquire(path, host.wait)?;
        let available = std::fs::read_to_string(&host.meminfo)
            .ok()
            .and_then(|text| mem_available_bytes(&text));
        admit_copy(available, 0, min_free).map_err(anyhow::Error::msg)?;
        Ok(Self {
            // admit_copy has refused an unreadable reading; 0 would refuse
            // every selection anyway.
            available: available.unwrap_or(0),
            min_free,
            selected: 0,
            _lock: lock,
        })
    }

    /// Count one more selected tensor's payload bytes, refused once the
    /// weights selected so far no longer fit the reading.
    fn select(&mut self, bytes: u64) -> std::result::Result<(), String> {
        self.selected = self.selected.saturating_add(bytes);
        admit_copy(Some(self.available), self.selected, self.min_free)
    }
}

impl Session {
    /// Bind the model `WEMM_ROOT` names from the `models` collection
    /// `TRIBLESPACE_COLLECTION_MODELS` names in the pile at `pile`, the pile
    /// its indexes are written to as well.
    pub fn from_env(pile: &Path) -> Result<Self> {
        Self::bind(pile, BindRequest::from_env()?, &CopyHost::this_host())
    }

    /// Bind exactly the model `identity` names: its root, resolved only in
    /// its collection, under its profile, from the pile at `pile`. What
    /// `faculties maintain --declared` binds for the indexes whose
    /// descriptors name it; `WEMM_ROOT`, `WEMM_PROFILE` and
    /// `TRIBLESPACE_COLLECTION_MODELS` play no part. A profile this build
    /// does not know is refused before anything is opened.
    pub fn bind_identity(
        pile: &Path,
        identity: WemmIdentity,
        residence: WeightResidence,
        copy_min_free: u64,
    ) -> Result<Self> {
        let request = Self::identity_request(identity, residence, copy_min_free)?;
        Self::bind(pile, request, &CopyHost::this_host())
    }

    /// Bind from the observation that selected the work. The caller already
    /// holds the storage session for this pass or query.
    fn bind_identity_from_snapshot(
        storage: &crate::storage::Storage,
        snapshot: &(impl StoreRead + triblespace::core::repo::KeyedProofRead),
        node: &crate::storage::NodeId,
        identity: WemmIdentity,
        residence: WeightResidence,
        copy_min_free: u64,
    ) -> Result<Self> {
        let request = Self::identity_request(identity, residence, copy_min_free)?;
        let pile = storage.path().to_path_buf();
        Self::bind_resolving(
            &pile,
            request,
            &CopyHost::this_host(),
            |path, handle, root| {
                resolve_snapshot(
                    path,
                    handle,
                    root,
                    crate::model_storage::models_in_snapshot(storage, snapshot, node, handle)?,
                )
            },
        )
    }

    fn bind_identity_from_legacy_snapshot(
        storage: &crate::storage::Storage,
        snapshot: &impl StoreRead,
        subject: ed25519_dalek::VerifyingKey,
        identity: WemmIdentity,
        residence: WeightResidence,
        copy_min_free: u64,
    ) -> Result<Self> {
        let request = Self::identity_request(identity, residence, copy_min_free)?;
        let pile = storage.path().to_path_buf();
        Self::bind_resolving(
            &pile,
            request,
            &CopyHost::this_host(),
            |path, handle, root| {
                resolve_snapshot(
                    path,
                    handle,
                    root,
                    crate::model_storage::models_in_legacy_snapshot(
                        storage, snapshot, subject, handle,
                    )?,
                )
            },
        )
    }

    fn identity_request(
        identity: WemmIdentity,
        residence: WeightResidence,
        copy_min_free: u64,
    ) -> Result<BindRequest> {
        let profile = WemmProfile::of(identity.kernel_profile).with_context(|| {
            format!(
                "kernel profile {:X} is not one this build runs (bf16, w4a4, w4a4-vw4a16)",
                identity.kernel_profile
            )
        })?;
        Ok(BindRequest {
            collection: identity.model_collection,
            root: identity.model_root,
            profile,
            residence,
            copy_min_free,
        })
    }

    fn bind(pile: &Path, request: BindRequest, host: &CopyHost) -> Result<Self> {
        Self::bind_resolving(pile, request, host, resolve)
    }

    fn bind_resolving<S>(
        pile: &Path,
        request: BindRequest,
        host: &CopyHost,
        resolve: impl FnOnce(&Path, CollectionHandle, Id) -> Result<Resolved<S>>,
    ) -> Result<Self>
    where
        S: BlobStoreGet + Send + Sync + 'static,
    {
        #[cfg(test)]
        if FORBID_IN_PROCESS_LOAD.with(Cell::get) {
            panic!("in-process WeMM model load is forbidden on query call sites");
        }
        let BindRequest {
            collection,
            root,
            profile,
            residence,
            copy_min_free,
        } = request;
        // A device copy is admitted against MemAvailable read once, here,
        // before anything is bound. The margin alone is checked now (and an
        // unreadable MemAvailable refused); the weights' bytes are added as
        // each tensor is selected below. Every selection precedes the first
        // copy, and in any order a copy follows its own selection, so the
        // bytes copied never exceed what this reading admitted.
        let mut admission = match residence {
            WeightResidence::DeviceCopy => Some(CopyAdmission::begin(host, copy_min_free)?),
            WeightResidence::PileAliased => None,
        };
        let model = pile.to_path_buf();
        let backing = BackingIdentity::of(&model)?;
        let Resolved {
            snapshot,
            root,
            assets,
            ..
        } = resolve(&model, collection, root)?;
        require_root_fits(
            profile,
            root,
            stored_nvfp4(snapshot.facts(), snapshot.store(), root)?,
        )?;
        let codec: InputCodec = assets.codec().clone();
        let tokenizer = mary::selection::model_root_parts(snapshot.facts(), root)
            .ok()
            .and_then(|parts| parts.tokenizer);
        let device = Default::default();
        let observed = device_identity(&device).map_err(anyhow::Error::msg)?;
        anyhow::ensure!(
            observed == ("NVIDIA GB10".into(), 12, 1),
            "WeMM runs on an NVIDIA GB10 (compute 12.1); this is {observed:?}"
        );
        let mut aliases = CudaBf16Aliases::new(device, ROLES)
            .map_err(anyhow::Error::msg)?
            .with_residence(residence);
        let started = std::time::Instant::now();
        let mut roles = 0usize;
        // SAFETY: the pile is append-only and is neither truncated nor
        // rewritten in place while this process runs (module docs); every
        // aliased leaf lies in the prefix `snapshot` observed.
        let native = unsafe {
            NativeWemm::from_frozen_with_vision(
                snapshot.facts(),
                snapshot.store(),
                root,
                assets,
                &mut aliases,
                |_, _, _, payload| {
                    roles += 1;
                    // A stored NVFP4 leaf's payload is its packed planes,
                    // which is what goes to device memory.
                    if let Some(admission) = admission.as_mut() {
                        admission.select(payload.len() as u64).map_err(|e| {
                            format!("after selecting {roles} of {ROLES} tensors: {e}")
                        })?;
                    }
                    Ok(())
                },
                profile.precision(),
                profile.vision_precision(),
            )
        }?;
        if let Some(admission) = &admission {
            // Every copy follows its own selection, so nothing copied went
            // uncounted; a bind that copied more than it admitted says so.
            let copied = aliases.stats().copied_bytes;
            anyhow::ensure!(
                copied <= admission.selected,
                "{COPY_WEIGHTS_ENV}=1 copied {copied} bytes to device memory but admitted only {} selected bytes",
                admission.selected
            );
            eprintln!(
                "wemm: copy admitted: {} bytes of weights + {} ({COPY_MIN_FREE_ENV}) <= MemAvailable {} bytes at bind start",
                admission.selected, admission.min_free, admission.available
            );
        }
        backing.require_still(&model)?;
        // The identity is read from what was bound (the collection from the
        // snapshot the model was bound from), and must be what was asked
        // for: never a label put on a model that runs otherwise.
        let runtime = WemmRuntime::from_native(native, codec, &snapshot)?;
        let identity = runtime.identity();
        require_bound_as_asked(
            identity,
            WemmIdentity {
                model_collection: collection,
                model_root: root,
                kernel_profile: profile.id(),
            },
            profile,
        )?;
        eprintln!(
            "{}",
            bind_note(
                roles,
                &model,
                started.elapsed().as_secs_f64(),
                residence,
                aliases.stats().copied_bytes
            )
        );
        eprintln!(
            "wemm: kernel profile {} ({:X}), model root {:X}, model collection {}",
            profile.label(),
            identity.kernel_profile,
            identity.model_root,
            collection_hex(identity.model_collection)
        );
        // The copy, and the two flushes after each tensor that free its host
        // staging, completed inside from_frozen_with, so the next bind's
        // MemAvailable reading already sees them: only now may it read.
        drop(admission);
        let source: Option<Box<dyn std::any::Any + Send + Sync>> = match residence {
            WeightResidence::PileAliased => Some(Box::new(snapshot)),
            WeightResidence::DeviceCopy => None,
        };
        Ok(Self {
            runtime: Arc::new(Mutex::new(runtime)),
            identity,
            profile,
            residence,
            tokenizer,
            model,
            backing,
            _source: source,
        })
    }

    /// The pile file this session bound, as it observed it.
    pub fn backing(&self) -> &BackingIdentity {
        &self.backing
    }

    /// Where this session's weights live.
    pub fn residence(&self) -> WeightResidence {
        self.residence
    }

    /// The model collection, model root and kernel profile this session
    /// actually bound: the identity of every index it derives or searches.
    pub fn identity(&self) -> WemmIdentity {
        self.identity
    }

    /// The kernel profile this session bound.
    pub fn profile(&self) -> WemmProfile {
        self.profile
    }

    /// Start the [`probe`] self-check if [`probe::PROBE_DIR_ENV`] names a
    /// directory: probe once now, then after every
    /// [`probe::PROBE_EVERY_FOUNDATIONS`] foundations this thread derives.
    /// Returns whether it is on. Only the setup can fail; a later probe that
    /// cannot run is logged and skipped, never an error of the derive.
    ///
    /// The latest call decides this thread's probe: whatever probe ran before
    /// is stopped first, also when this call leaves the probe off. The probe
    /// never keeps the model bound; it ends with its [`Session`].
    pub fn start_probe_from_env(&self) -> Result<bool> {
        PROBE.with(|slot| *slot.borrow_mut() = None);
        let Some(dir) =
            probe::dir_from_env_value(std::env::var_os(probe::PROBE_DIR_ENV).as_deref())
        else {
            return Ok(false);
        };
        let output = self
            .runtime
            .try_lock()
            .map_err(|_| anyhow::anyhow!("WeMM runtime is busy"))?
            .probe_texts(&probe::PROBE_TEXTS)?;
        let host = std::fs::read_to_string("/proc/sys/kernel/hostname")
            .map(|h| h.trim().to_owned())
            .unwrap_or_else(|_| "unknown".into());
        let identity = probe::Provenance::default()
            .with("model_root", format!("{:X}", self.identity.model_root))
            .with(
                "model_collection",
                collection_hex(self.identity.model_collection),
            )
            .with(
                "kernel_profile",
                format!(
                    "{} {:X}",
                    self.profile.label(),
                    self.identity.kernel_profile
                ),
            )
            .with(
                "tokenizer_part",
                self.tokenizer
                    .map_or("unknown".into(), |id| format!("{id:X}")),
            )
            .with(
                "probe_texts_sha256",
                probe::texts_sha256(&probe::PROBE_TEXTS),
            )
            .with("probe_ids_sha256", probe::ids_sha256(&output.ids))
            .with("batch", probe::PROBE_TEXTS.len())
            .with("order", "as listed in faculties::wemm::probe::PROBE_TEXTS")
            .with("weights", residence_name(self.residence))
            .with(
                "executable",
                std::env::current_exe().map_or("unknown".into(), |p| p.display().to_string()),
            )
            .with("executable_sha256", probe::executable_sha256()?)
            .with("faculties_version", crate::GIT_VERSION)
            .with("host", host)
            .with("pid", std::process::id());
        let mut checker = probe::Checker::new(&dir, identity, probe::PROBE_TEXTS.len())?;
        eprintln!(
            "wemm probe: on, every {} derived foundations, results are agreement or disagreement with two baselines (this process's first later-stratum probe and the reference, both taken at forward {} or later), neither an oracle; identity {}: {}",
            probe::PROBE_EVERY_FOUNDATIONS,
            probe::EARLY_FORWARDS,
            checker.identity().digest(),
            checker.identity().line()
        );
        for line in checker.observe(output.forward, output.raw, &now())? {
            eprintln!("{line}");
        }
        PROBE.with(|slot| install_probe(slot, checker, &self.runtime));
        Ok(true)
    }

    /// The index over `attributes` of `source`: one descriptor from every
    /// machine, registered idempotently. The descriptor names the model by
    /// its collection's descriptor handle and its complete root, so it
    /// carries no blob of its own.
    fn register(
        &self,
        store: &mut FacultyStore,
        source: Collection<SimpleArchive>,
        attributes: &[Id],
        reader: &impl StoreRead,
    ) -> Result<(Index, Target)> {
        self.backing.require_still(&self.model)?;
        register_index(store, source, attributes, self.identity, reader)
    }

    /// Bootstrap the selected source's index with the same node that
    /// opens it. A typed node never loads the retired signing secret.
    pub(crate) fn derive_scope(
        &self,
        storage: &crate::storage::Storage,
        scope: Id,
        attributes: &[Id],
    ) -> Result<Derived> {
        storage.with_authored(|writer, runtime| {
            let key = writer.key();
            let store = writer.store();
            let source = storage.open_collection_read_as(store, scope, &key.id(), runtime)?;
            match key {
                crate::storage::NodeKey::Legacy(signer) => {
                    self.derive(store, source, attributes, signer, runtime)
                }
                crate::storage::NodeKey::Keyed(node) => {
                    self.derive(store, source, attributes, node, runtime)
                }
            }
        })
    }

    /// Derive rows for every foundation of `source` that has none, naming
    /// each derived foundation on stderr. A rerun derives only what is still
    /// missing; a foundation is published as soon as it is done, so stopping
    /// loses at most the one in progress.
    pub fn derive(
        &self,
        store: &mut FacultyStore,
        source: Collection<SimpleArchive>,
        attributes: &[Id],
        signer: &impl Backfill<FacultyStore>,
        runtime: &Arc<tokio::runtime::Runtime>,
    ) -> Result<Derived> {
        let reader = AcquiringReader::new(store.snapshot()?, runtime.clone());
        let (_, target) = self.register(store, source, attributes, &reader)?;
        self.maintain(store, source, target, signer, runtime)
    }

    /// Derive rows for every foundation of `source` that the index `target`
    /// has none for, with this session's model, which must be the one the
    /// index's descriptor names: the runtime computes only indexes of its
    /// own identity, so another index derives nothing. Registers nothing.
    pub fn maintain(
        &self,
        store: &mut FacultyStore,
        source: Collection<SimpleArchive>,
        target: Target,
        signer: &impl Backfill<FacultyStore>,
        runtime: &Arc<tokio::runtime::Runtime>,
    ) -> Result<Derived> {
        let started = std::time::Instant::now();
        let reader = AcquiringReader::new(store.snapshot()?, runtime.clone());
        let backlog = crate::storage::underived(&reader, source, target)?;
        let maintained = runtime.block_on(self.maintain_in(
            store,
            target,
            backlog,
            signer,
            triblespace::core::budget::Budget::Full,
        ));
        let after = AcquiringReader::new(store.snapshot()?, runtime.clone());
        let derived = Derived::observe(&after, source, target, backlog, started)?;
        maintained.with_context(|| format!("derive the WeMM index ({derived})"))?;
        Ok(derived)
    }

    /// [`Self::maintain`] for any store, as a future: `target`'s backlog of
    /// `backlog` foundations derived with this session's model, the runtime
    /// installed around each poll (so whichever thread polls it computes
    /// with this model), and nothing counted or logged beyond the per
    /// foundation progress lines. `budget` bounds the call
    /// through [`Backfill`]. The rest is left owed and the call
    /// reports `Partial`; `Full` derives the whole backlog. What
    /// [`Self::maintain`] and a maintenance registration
    /// ([`declared::Registration`]) run.
    pub fn maintain_in<'a, S>(
        &self,
        pile: &'a mut S,
        target: Target,
        backlog: usize,
        signer: &'a impl Backfill<S>,
        budget: triblespace::core::budget::Budget,
    ) -> Derivation<'a, S>
    where
        S: Store + AsyncBlobStoreAcquire + Send,
    {
        if let Err(error) = self.backing.require_still(&self.model) {
            let error = CollectionRealizationError::resolution(format!("{error:#}"));
            return Box::pin(async move { Err(error) });
        }
        PROGRESS.with(|progress| progress.set((0, backlog)));
        Box::pin(InRuntime {
            runtime: Arc::clone(&self.runtime),
            inner: signer.backfill::<Progress>(pile, target, budget),
        })
    }

    /// `text`'s embedding by this session's model, for a query another
    /// process asked ([`resident::serve`]): `Ok(Err(reason))` when the text
    /// itself has none (it does not fit the token limit), an `Err` when the
    /// forward failed. One text forward, read back to the host as f32 from
    /// the model's BF16 output; nothing is published here.
    pub fn embed_query_text(&self, text: &str) -> Result<std::result::Result<Vec<f32>, String>> {
        let mut runtime = self
            .runtime
            .lock()
            .map_err(|_| anyhow::anyhow!("the WeMM runtime is poisoned"))?;
        let output = match runtime.probe_texts(&[text]) {
            Ok(output) => output,
            // The text preparation is the tokenizer and its limit: a
            // property of the text, the same on every attempt.
            Err(error) if error.to_string().contains("WeMM probe text preparation") => {
                return Ok(Err(error.to_string()));
            }
            Err(error) => anyhow::bail!("embed a WeMM query: {error}"),
        };
        anyhow::ensure!(
            output.raw.len() == 4096 * 2,
            "a WeMM query embedding of {} bytes, not 4096 BF16 values",
            output.raw.len()
        );
        Ok(Ok(output
            .raw
            .chunks_exact(2)
            .map(|bf16| f32::from_bits(u32::from(u16::from_le_bytes([bf16[0], bf16[1]])) << 16))
            .collect()))
    }

    /// The embedding of a query another process asked ([`resident::serve`]):
    /// [`Self::embed_query_text`] for a text, [`Self::embed_query_content`]
    /// for a stored content's bytes.
    pub fn embed_query(
        &self,
        input: resident::Input<'_>,
    ) -> Result<std::result::Result<Vec<f32>, String>> {
        match input {
            resident::Input::Text(text) => self.embed_query_text(text),
            resident::Input::Content(bytes) => self.embed_query_content(bytes),
        }
    }

    /// A stored content's embedding, read the way the index reads it
    /// (`WemmRuntime::embed_content`), for a query another process asked:
    /// `Ok(Err(reason))` when the content itself has none (nothing the
    /// index reads in it, a text over the limit, an image the preparation
    /// cannot decode), an `Err` when the forward failed.
    pub fn embed_query_content(
        &self,
        bytes: &[u8],
    ) -> Result<std::result::Result<Vec<f32>, String>> {
        self.runtime
            .lock()
            .map_err(|_| anyhow::anyhow!("the WeMM runtime is poisoned"))?
            .embed_content(bytes)
            .map_err(|error| anyhow::anyhow!("embed a WeMM content query: {error}"))
    }

    /// Score `query` against the rows of `source`'s index as they stand. It
    /// never derives; an index without rows scores nothing.
    pub fn cosines(
        &self,
        store: &mut FacultyStore,
        source: Collection<SimpleArchive>,
        attributes: &[Id],
        runtime: &Arc<tokio::runtime::Runtime>,
        query: Query<'_>,
    ) -> Result<Scores> {
        let reader = AcquiringReader::new(store.snapshot()?, runtime.clone());
        let (mapping, target) = self.register(store, source, attributes, &reader)?;
        let reader = AcquiringReader::new(store.snapshot()?, runtime.clone());
        let missing = crate::storage::underived(&reader, source, target)?;
        let index = reader
            .collection_acquiring(target)?
            .view::<NvFp4CosineIndex<Embedding>>()?;
        if index.is_empty() {
            return Ok(Scores {
                cosines: ReconstructedCosines::default(),
                missing,
                profile: self.profile,
            });
        }
        use triblespace::core::repo::BlobStoreGet as _;
        let bytes = match query {
            Query::Text(_) => None,
            Query::Content(content) => Some(
                reader
                    .get::<anybytes::Bytes, _>(content)
                    .context("read the query content's bytes")?,
            ),
        };
        let cosines = with_wemm_runtime(Arc::clone(&self.runtime), || match (query, &bytes) {
            (Query::Text(text), _) => mapping.reconstructed_cosines(&index, text),
            (Query::Content(_), Some(bytes)) => {
                mapping.reconstructed_cosines_content(&index, bytes.as_ref())
            }
            (Query::Content(_), None) => unreachable!("a content query's bytes were read"),
        })??;
        Ok(Scores {
            cosines,
            missing,
            profile: self.profile,
        })
    }
}

/// Score a task cue against the already-derived Memory and Knowledge rows.
/// Resolve both sources under the reader's own authority, then ask the
/// resident maintainer for the cue's embedding ([`resident::WAKE_WAIT`]) and
/// score on the CPU. No model is bound and no document is embedded here.
/// Registration and reads go through `store`: over a borrowed store each
/// operation borrows the shared owner only for itself and observes the call's
/// control, and opening the selected indexes happens outside any borrow.
pub(crate) fn score_wake(
    routing: &crate::storage::Storage,
    store: &mut impl crate::storage::FacultyAccess,
    signer: &crate::storage::NodeKey,
    runtime: &Arc<tokio::runtime::Runtime>,
    cue: &str,
    tint: &mut crate::orient::WakeTint,
) -> Result<()> {
    use crate::schemas::{memory, models, wiki};
    if std::env::var_os("WEMM_ROOT").is_none() {
        anyhow::bail!("WEMM_ROOT is unset");
    }
    let models = match routing.models_collection() {
        Some(models) => models,
        None if routing.collection_routes().is_some() => {
            anyhow::bail!("the selected workspace has no models role");
        }
        None => crate::model_storage::models_handle()?,
    };
    let identity = identity_in(models)?;
    let memory_attrs = crate::memory::operations::content_attributes();
    let knowledge_attrs = [wiki::attrs::content.id()];
    let control = store.read_control();
    let reader_of = |snapshot| {
        let reader = AcquiringReader::new(snapshot, runtime.clone());
        match control.clone() {
            Some(control) => reader.with_control(control),
            None => reader,
        }
    };
    let loaded = (|| -> Result<_> {
        let reader = reader_of(store.snapshot()?);
        let node = signer.id();
        routing.read_selected_in(&reader, &node, models::COLLECTION_SCOPE_ID, models)?;
        let mut inputs = Vec::new();
        for (role, scope, attrs) in [
            ("Memory", memory::DEFAULT_SCOPE_ID, memory_attrs.as_slice()),
            (
                "Knowledge",
                wiki::DEFAULT_SCOPE_ID,
                knowledge_attrs.as_slice(),
            ),
        ] {
            if routing
                .collection_routes()
                .is_some_and(|routes| !routes.contains_key(&scope))
            {
                continue;
            }
            let view = (|| -> Result<_> {
                let source = match routing.collection_handle(scope)? {
                    Some(handle) => routing.read_selected_in(&reader, &node, scope, handle)?,
                    None => match signer {
                        crate::storage::NodeKey::Legacy(key) => {
                            crate::collection_names::open(store, scope, key.verifying_key())?
                        }
                        crate::storage::NodeKey::Keyed(key) => {
                            crate::storage::Storage::register_keyed_private(
                                store,
                                scope,
                                key.public_key(),
                            )?
                        }
                    },
                };
                let registered = store.snapshot()?;
                let (mapping, target) =
                    register_index(store, source, attrs, identity, &registered)?;
                let reader = reader_of(store.snapshot()?);
                let view = reader
                    .collection_acquiring(target)?
                    .view::<NvFp4CosineIndex<Embedding>>()?;
                // The query needs resident rows. Computing a coverage audit here
                // would enumerate every admitted source foundation on each wake.
                Ok((scope, mapping, view))
            })();
            match view {
                Ok((_, _, view)) if view.is_empty() => {
                    tint.diagnostics
                        .push(format!("{role} WeMM index has no rows"));
                }
                Ok(input) => inputs.push(input),
                Err(e) => tint
                    .diagnostics
                    .push(format!("{role} WeMM index unavailable: {e:#}")),
            }
        }
        Ok(inputs)
    })()?;
    if loaded.is_empty() {
        return Ok(());
    }
    // The resident maintainer embeds the cue; this process binds nothing.
    // A launch waits a few seconds at most, then takes the lexical readers.
    let asked = Asked::text_as(routing, identity, cue, resident::WAKE_WAIT)?;
    let scores: Vec<_> = loaded
        .iter()
        .map(|(_, _, index)| asked.score(index))
        .collect();
    tint.diagnostics.push(format!(
        "WeMM model {}/{:x}, profile {} (query embedded by the resident maintainer)",
        collection_hex(identity.model_collection),
        identity.model_root,
        asked.profile.label()
    ));
    for ((scope, _, _), scores) in loaded.into_iter().zip(scores) {
        let scores = match scores {
            Ok(scores) => scores,
            Err(error) => {
                let role = if scope == memory::DEFAULT_SCOPE_ID {
                    "Memory"
                } else {
                    "Knowledge"
                };
                tint.diagnostics
                    .push(format!("{role} WeMM scoring failed: {error}"));
                continue;
            }
        };
        if scope == memory::DEFAULT_SCOPE_ID {
            tint.memory_contents = Some(Arc::new(scores));
        } else {
            type Text = inlineencodings::Handle<blobencodings::UTF8String>;
            let ranked = find!(body: crate::schemas::wiki::TextHandle,
                scores.similar_to::<Text>(body, f64::NEG_INFINITY))
            .map(|body| (body, scores.cosine(&body).expect("scored body") as f32))
            .collect();
            tint.knowledge_contents = Some(Arc::new(ranked));
        }
    }
    Ok(())
}

impl Drop for Session {
    /// Stop this session's probe, so nothing of the session outlives it on
    /// this thread. During thread teardown the slot may already be gone.
    fn drop(&mut self) {
        let _ = PROBE.try_with(|slot| release_probe(slot, &self.runtime));
    }
}

/// Select the leaf publisher without changing how a model is bound or scheduled.
pub trait Backfill<S: Store>: Sync {
    fn backfill<'a, M: DeriveMapping<Target = NvFp4CosineSet<Embedding>>>(
        &'a self,
        pile: &'a mut S,
        target: Target,
        budget: triblespace::core::budget::Budget,
    ) -> Derivation<'a, S>;
}

impl<S: Store + AsyncBlobStoreAcquire + Send> Backfill<S> for SigningKey {
    fn backfill<'a, M: DeriveMapping<Target = NvFp4CosineSet<Embedding>>>(
        &'a self,
        pile: &'a mut S,
        target: Target,
        budget: triblespace::core::budget::Budget,
    ) -> Derivation<'a, S> {
        Box::pin(pile.maintain_limited_with::<M>(target, self, budget))
    }
}

impl Backfill<FacultyStore> for crate::storage::KeyedNode {
    fn backfill<'a, M: DeriveMapping<Target = NvFp4CosineSet<Embedding>>>(
        &'a self,
        pile: &'a mut FacultyStore,
        target: Target,
        budget: triblespace::core::budget::Budget,
    ) -> Derivation<'a, FacultyStore> {
        Box::pin(pile.backfill_derived_keyed_with::<M>(target, self.signer(), budget))
    }
}

/// A bounded derivation of a WeMM index: the snapshot after it, and whether
/// its budget left foundations owed.
pub type Derivation<'a, S> = std::pin::Pin<
    Box<
        dyn std::future::Future<
                Output = std::result::Result<
                    (
                        <S as triblespace::core::repo::SnapshotSource>::Snapshot,
                        triblespace::core::budget::Progress,
                    ),
                    CollectionRealizationError,
                >,
            > + Send
            + 'a,
    >,
>;

/// A future polled with a WeMM runtime installed in this thread's slot for
/// the duration of each poll, and removed between polls.
struct InRuntime<F: ?Sized> {
    runtime: Arc<Mutex<WemmRuntime>>,
    inner: std::pin::Pin<Box<F>>,
}

impl<F: ?Sized, T> std::future::Future for InRuntime<F>
where
    F: std::future::Future<Output = std::result::Result<T, CollectionRealizationError>>,
{
    type Output = F::Output;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let this = self.get_mut();
        let inner = this.inner.as_mut();
        match with_wemm_runtime(Arc::clone(&this.runtime), || inner.poll(context)) {
            Ok(poll) => poll,
            Err(error) => std::task::Poll::Ready(Err(CollectionRealizationError::resolution(
                format!("install the WeMM runtime: {error}"),
            ))),
        }
    }
}

/// What one derive pass over one index did, and what is left.
#[derive(Clone, Copy, Debug)]
pub struct Derived {
    pub index: CollectionHandle,
    /// Source foundations this pass derived.
    pub derived: usize,
    /// Source foundations that still have no row.
    pub missing: usize,
    /// Rows the index holds after the pass.
    pub rows: usize,
    pub elapsed: std::time::Duration,
}

impl Derived {
    /// What a pass that started at `started` with `backlog` foundations to
    /// derive left in `after`.
    pub fn observe(
        after: &impl StoreRead,
        source: Collection<SimpleArchive>,
        target: Target,
        backlog: usize,
        started: std::time::Instant,
    ) -> Result<Self> {
        let missing = crate::storage::underived(after, source, target)?;
        Ok(Self {
            index: target.handle(),
            derived: backlog.saturating_sub(missing),
            missing,
            rows: after
                .collection_acquiring(target)?
                .view::<NvFp4CosineIndex<Embedding>>()?
                .len(),
            elapsed: started.elapsed(),
        })
    }
}

impl std::fmt::Display for Derived {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "index {}: derived {} foundation(s) in {:.1} s, {} missing, {} row(s)",
            hex::encode(self.index.raw),
            self.derived,
            self.elapsed.as_secs_f64(),
            self.missing,
            self.rows
        )
    }
}

/// A query's cosines over the rows that exist, and how many source
/// foundations have none yet: the answer is partial while that is nonzero.
pub struct Scores {
    pub cosines: ReconstructedCosines,
    pub missing: usize,
    /// The profile of the index these rows are from, the session's own.
    pub profile: WemmProfile,
}

impl Scores {
    /// The line a semantic answer ends with while its index is partial.
    pub fn partial_note(&self, faculty: &str) -> Option<String> {
        (self.missing > 0).then(|| {
            format!(
                "(partial: {} {faculty} commit(s) have no WeMM rows yet; `faculties maintain` derives them)",
                self.missing
            )
        })
    }

    /// The refusal for an index with no rows at all. It names the profile:
    /// an index of another profile is never searched in its place.
    pub fn require_rows(&self, faculty: &str) -> Result<()> {
        anyhow::ensure!(
            !self.cosines.is_empty(),
            "the {faculty} WeMM index of the {} profile ({PROFILE_ENV}) has no rows yet ({} commit(s) to derive); `faculties maintain` configured alike derives them on a GB10",
            self.profile.label(),
            self.missing
        );
        Ok(())
    }
}

thread_local! {
    /// Foundations derived so far and the backlog a derive pass started with.
    static PROGRESS: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
    /// The running self-check, when [`Session::start_probe_from_env`] started one.
    static PROBE: RefCell<Option<Probe>> = const { RefCell::new(None) };
    /// Test-only tripwire: panics in [`Session::bind_resolving`] so query call
    /// sites prove they never load the WeMM model in-process.
    #[cfg(test)]
    static FORBID_IN_PROCESS_LOAD: Cell<bool> = const { Cell::new(false) };
}

#[cfg(test)]
pub(crate) fn forbid_in_process_load<R>(f: impl FnOnce() -> R) -> R {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            FORBID_IN_PROCESS_LOAD.with(|flag| flag.set(self.0));
        }
    }
    let prev = FORBID_IN_PROCESS_LOAD.with(|flag| flag.replace(true));
    let _reset = Reset(prev);
    f()
}

/// The running self-check. It holds its session's runtime weakly: the model
/// stays bound exactly as long as the [`Session`] that started the probe.
struct Probe<R = WemmRuntime> {
    checker: probe::Checker,
    runtime: Weak<Mutex<R>>,
}

/// Put a probe on `runtime` in `slot`, replacing (and dropping) any probe
/// that was there.
fn install_probe<R>(
    slot: &RefCell<Option<Probe<R>>>,
    checker: probe::Checker,
    runtime: &Arc<Mutex<R>>,
) {
    *slot.borrow_mut() = Some(Probe {
        checker,
        runtime: Arc::downgrade(runtime),
    });
}

/// Clear `slot` if its probe is on `runtime`. A probe of another session is
/// left alone. A slot that is in use is left too: the weak reference already
/// keeps it from holding the model.
fn release_probe<R>(slot: &RefCell<Option<Probe<R>>>, runtime: &Arc<Mutex<R>>) {
    let Ok(mut slot) = slot.try_borrow_mut() else {
        return;
    };
    if slot
        .as_ref()
        .is_some_and(|probe| Weak::ptr_eq(&probe.runtime, &Arc::downgrade(runtime)))
    {
        *slot = None;
    }
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// Count one derived foundation and probe when one is due. Never fails: a
/// probe that cannot run is logged and skipped.
fn probe_after_foundation() {
    PROBE.with(|slot| {
        let mut slot = slot.borrow_mut();
        let Some(probe) = slot.as_mut() else {
            return;
        };
        if !probe.checker.foundation_derived() {
            return;
        }
        let Some(runtime) = probe.runtime.upgrade() else {
            eprintln!("wemm probe: off, its session has ended");
            *slot = None;
            return;
        };
        let output = match runtime.try_lock() {
            Ok(mut runtime) => runtime.probe_texts(&probe::PROBE_TEXTS),
            Err(_) => {
                eprintln!("wemm probe: skipped, the runtime is in use");
                return;
            }
        };
        match output {
            Ok(output) => match probe.checker.observe(output.forward, output.raw, &now()) {
                Ok(lines) => lines.iter().for_each(|line| eprintln!("{line}")),
                Err(e) => eprintln!("wemm probe: skipped: {e:#}"),
            },
            Err(e) => eprintln!("wemm probe: skipped: {e}"),
        }
    });
}

/// The WeMM mapping, saying on stderr how far a long derive pass has got. It
/// binds from the same descriptor and maps exactly as [`WemmIndex`] does.
struct Progress(Index);

impl DeriveMapping for Progress {
    type Source = SimpleArchive;
    type Target = NvFp4CosineSet<Embedding>;

    fn fragment(&self) -> Fragment {
        self.0.fragment()
    }

    fn bind(source: &Fragment, target: &Fragment) -> Result<Self, CollectionOperationError> {
        Index::bind(source, target).map(Self)
    }

    fn computable_here(&self) -> bool {
        self.0.computable_here()
    }

    fn map<R: StoreRead>(
        &self,
        source: &Blob<SimpleArchive>,
        reader: &R,
    ) -> Result<Blob<Self::Target>, CollectionOperationError> {
        // A foundation is one source commit, not one entry: a bulk commit
        // can hold the whole history and take hours, so name it first.
        let (started, backlog) = PROGRESS.with(Cell::get);
        eprintln!(
            "wemm: deriving {}/{backlog}: {} ({} bytes)",
            started + 1,
            hex::encode(source.get_handle().raw),
            source.bytes.len()
        );
        let started = std::time::Instant::now();
        let image = self.0.map(source, reader)?;
        let (done, backlog) = PROGRESS.with(|progress| {
            let (done, backlog) = progress.get();
            progress.set((done + 1, backlog));
            (done + 1, backlog)
        });
        eprintln!(
            "wemm: derived {done}/{backlog} in {:.1} s",
            started.elapsed().as_secs_f64()
        );
        probe_after_foundation();
        Ok(image)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stand-in for the bound runtime that records when it is dropped.
    struct Model(std::rc::Rc<Cell<bool>>);

    impl Drop for Model {
        fn drop(&mut self) {
            self.0.set(true);
        }
    }

    fn model() -> (Arc<Mutex<Model>>, std::rc::Rc<Cell<bool>>) {
        let dropped = std::rc::Rc::new(Cell::new(false));
        (Arc::new(Mutex::new(Model(dropped.clone()))), dropped)
    }

    fn checker(dir: &Path) -> probe::Checker {
        let identity = probe::Provenance::default()
            .with("model_root", "85B6ACD39E6CB93EE8BA31FDEF6C4F4F")
            .with("probe_ids_sha256", "0123456789abcdef0123");
        probe::Checker::new(dir, identity, 4).unwrap()
    }

    #[test]
    fn a_probe_never_keeps_its_sessions_model_alive() {
        let dir = tempfile::tempdir().unwrap();
        let slot = RefCell::new(None::<Probe<Model>>);
        let (first, first_dropped) = model();
        install_probe(&slot, checker(dir.path()), &first);
        // The session ends while its probe is still installed.
        drop(first);
        assert!(first_dropped.get(), "the probe kept the model alive");

        // A later session's probe replaces it and is just as weak.
        let (second, second_dropped) = model();
        install_probe(&slot, checker(dir.path()), &second);
        drop(second);
        assert!(second_dropped.get(), "the probe kept the model alive");
    }

    #[test]
    fn a_session_releases_only_its_own_probe() {
        let dir = tempfile::tempdir().unwrap();
        let slot = RefCell::new(None::<Probe<Model>>);
        let (mine, _) = model();
        let (other, _) = model();
        install_probe(&slot, checker(dir.path()), &mine);
        release_probe(&slot, &other);
        assert!(
            slot.borrow().is_some(),
            "another session cleared this probe"
        );
        release_probe(&slot, &mine);
        assert!(slot.borrow().is_none(), "the session's own probe stayed");
    }

    #[test]
    fn the_profile_is_bf16_unless_another_is_chosen_exactly() {
        use mary::models::qwen3_5::gdn_mixer::DecoderPrecision;
        use std::ffi::OsStr;
        use triblespace_search::semantic_wemm::{
            GB10_NATIVE_BF16_PROFILE, GB10_NATIVE_W4A4_PROFILE, GB10_NATIVE_W4A4_VW4A16_PROFILE,
        };
        // Unset is the BF16 profile, whose id every live index was derived
        // under: an unconfigured process finds exactly the indexes it found.
        let unset = profile_from_env_value(None).unwrap();
        assert_eq!(unset, WemmProfile::Bf16);
        assert_eq!(
            unset.id(),
            Id::from_hex("56AA6AA44ECDFF68B91CA45E39BC9EB6").unwrap()
        );
        assert_eq!(
            profile_from_env_value(Some(OsStr::new("bf16"))).unwrap(),
            WemmProfile::Bf16
        );
        let w4a4 = profile_from_env_value(Some(OsStr::new("w4a4"))).unwrap();
        assert_eq!(w4a4, WemmProfile::W4a4);
        assert_eq!(w4a4.id(), GB10_NATIVE_W4A4_PROFILE);
        assert_ne!(GB10_NATIVE_W4A4_PROFILE, GB10_NATIVE_BF16_PROFILE);
        let vision = profile_from_env_value(Some(OsStr::new("w4a4-vw4a16"))).unwrap();
        assert_eq!(vision, WemmProfile::W4a4Vw4a16);
        assert_eq!(
            vision.id(),
            Id::from_hex("673F5BA327F6D89F52773B4EAA13537B").unwrap()
        );
        assert_eq!(vision.id(), GB10_NATIVE_W4A4_VW4A16_PROFILE);
        assert_eq!(
            (vision.precision(), vision.vision_precision()),
            (DecoderPrecision::W4a4, DecoderPrecision::W4a16)
        );
        assert_eq!(
            (w4a4.precision(), w4a4.vision_precision()),
            (DecoderPrecision::W4a4, DecoderPrecision::Bf16)
        );
        for typo in [
            "",
            "W4A4",
            "fp4",
            " w4a4",
            "w4a16",
            "nvfp4",
            "BF16",
            "0",
            "w4a4-vw4a4",
            "W4A4-VW4A16",
            "w4a4vw4a16",
            "w4a4-vw4a16 ",
            "vw4a16",
        ] {
            let error = profile_from_env_value(Some(OsStr::new(typo))).unwrap_err();
            assert!(error.to_string().contains(PROFILE_ENV), "{error}");
        }
    }

    /// The root decides the profile it can be bound with, by the names of
    /// its NVFP4 members: a BF16 root only under bf16, a root storing NVFP4
    /// decoder projections only under w4a4, one storing NVFP4 decoder
    /// projections and vision linears only under w4a4-vw4a16.
    #[test]
    fn a_root_binds_only_under_the_profile_of_what_it_stores() {
        use mary::format::attrs;
        use mary::leaf::leaf;
        use triblespace::core::blob::encodings::tensor::elements::{BF16, NVFP4};
        use triblespace::core::blob::MemoryBlobStore;
        use triblespace::core::inline::encodings::hash::Handle;
        type Leaf<E> = Inline<Handle<triblespace::core::blob::encodings::tensor::Tensor<E, 2>>>;
        let mut blobs = MemoryBlobStore::new();
        // One member per (name, NVFP4?) under `root`.
        let mut root_with = |root: &ExclusiveId, members: &[(&str, bool)]| {
            let mut facts = TribleSet::new();
            for (at, (name, nvfp4)) in members.iter().enumerate() {
                let (member, weight) = (ufoid(), ufoid());
                let path = blobs
                    .put::<blobencodings::UTF8String, _>(name.to_string())
                    .unwrap();
                facts += entity! { root @ attrs::member: &member };
                facts += entity! { &member @ attrs::safetensor_path: path, attrs::weight: &weight };
                facts += if *nvfp4 {
                    entity! { &weight @ leaf::<NVFP4, 2>(): Leaf::<NVFP4>::new([at as u8; 32]) }
                } else {
                    entity! { &weight @ leaf::<BF16, 2>(): Leaf::<BF16>::new([at as u8; 32]) }
                };
            }
            facts
        };
        let decoder = "model.language_model.layers.0.mlp.up_proj.weight";
        let vision = "model.visual.blocks.0.attn.qkv.weight";
        let other = "model.visual.blocks.0.mlp.linear_fc2.weight";
        let root = ufoid();
        let mut facts = TribleSet::new();
        let cases = [
            (
                [(decoder, false), (vision, false)],
                StoredNvfp4 {
                    decoder: false,
                    vision: false,
                },
            ),
            (
                [(decoder, true), (vision, false)],
                StoredNvfp4 {
                    decoder: true,
                    vision: false,
                },
            ),
            (
                [(decoder, true), (vision, true)],
                StoredNvfp4 {
                    decoder: true,
                    vision: true,
                },
            ),
            (
                [(decoder, false), (vision, true)],
                StoredNvfp4 {
                    decoder: false,
                    vision: true,
                },
            ),
        ];
        let mut stored = Vec::new();
        for (members, expected) in &cases {
            let root = ufoid();
            let mut these = root_with(&root, members);
            // An NVFP4 member of no profile's name says nothing.
            these += root_with(&root, &[(other, true)]);
            stored.push((root.id, *expected));
            facts += these;
        }
        // Another root's NVFP4 leaves say nothing about this one.
        facts += root_with(&root, &[(decoder, false)]);
        let snapshot = blobs.snapshot().unwrap();
        for (id, expected) in &stored {
            assert_eq!(stored_nvfp4(&facts, &snapshot, *id).unwrap(), *expected);
        }
        assert_eq!(
            stored_nvfp4(&facts, &snapshot, root.id).unwrap(),
            StoredNvfp4::default()
        );

        let [bf16_root, decoder_root, both_root, vision_root] = [0, 1, 2, 3].map(|i| cases[i].1);
        let id = root.id;
        assert!(require_root_fits(WemmProfile::Bf16, id, bf16_root).is_ok());
        assert!(require_root_fits(WemmProfile::W4a4, id, decoder_root).is_ok());
        assert!(require_root_fits(WemmProfile::W4a4Vw4a16, id, both_root).is_ok());
        for profile in WemmProfile::ALL {
            let error = require_root_fits(profile, id, vision_root).unwrap_err();
            assert!(
                error.to_string().contains("no profile runs this root"),
                "{error}"
            );
        }
        let error = require_root_fits(WemmProfile::W4a4, id, bf16_root).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("stores its decoder projections in BF16"),
            "{error}"
        );
        let error = require_root_fits(WemmProfile::Bf16, id, decoder_root).unwrap_err();
        assert!(error.to_string().contains("as NVFP4"), "{error}");
        assert!(error.to_string().contains(PROFILE_ENV), "{error}");
        // The decoder-only root (4C72's) never binds under the vision
        // profile, and the vision root never under 4C72 or BF16.
        let error = require_root_fits(WemmProfile::W4a4Vw4a16, id, decoder_root).unwrap_err();
        assert!(error.to_string().contains("set it to w4a4,"), "{error}");
        for profile in [WemmProfile::Bf16, WemmProfile::W4a4] {
            let error = require_root_fits(profile, id, both_root).unwrap_err();
            assert!(
                error.to_string().contains("set it to w4a4-vw4a16"),
                "{error}"
            );
        }
        assert!(require_root_fits(WemmProfile::W4a4Vw4a16, id, bf16_root).is_err());
    }

    /// A bind whose runtime reads back another collection, root or profile
    /// than was asked for is refused, naming both; only the exact identity
    /// asked for passes.
    #[test]
    fn a_bound_identity_other_than_the_one_asked_for_is_refused() {
        let asked = WemmIdentity {
            model_collection: triblespace::core::inline::Inline::new([0xa0; 32]),
            model_root: Id::new([1; 16]).unwrap(),
            kernel_profile: WemmProfile::W4a4.id(),
        };
        assert!(require_bound_as_asked(asked, asked, WemmProfile::W4a4).is_ok());
        let mut others = [asked; 3];
        others[0].model_collection = triblespace::core::inline::Inline::new([0xb0; 32]);
        others[1].model_root = Id::new([2; 16]).unwrap();
        others[2].kernel_profile = WemmProfile::Bf16.id();
        for bound in others {
            let error = require_bound_as_asked(bound, asked, WemmProfile::W4a4)
                .unwrap_err()
                .to_string();
            assert!(
                error.contains(&collection_hex(asked.model_collection))
                    && error.contains(&collection_hex(bound.model_collection)),
                "{error}"
            );
        }
    }

    /// The root is resolved only in the collection named: a pile with the
    /// root in one `models` collection refuses it from another, and names
    /// the collection; the collection that states it gets past that check
    /// (and then fails on the stand-in root's missing parts, which shows
    /// it was read there). No device is touched.
    #[test]
    fn a_root_is_resolved_only_in_the_collection_named() {
        use triblespace::core::collection::{AdmissionPolicy, CollectionPolicy};
        use triblespace::core::repo::pile::Pile;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("models.pile");
        std::fs::File::create(&path).unwrap();
        let root = Id::new([0x51; 16]).unwrap();
        let other = Id::new([0x52; 16]).unwrap();
        let member = Id::new([0x53; 16]).unwrap();
        let mut pile = Pile::open(&path).unwrap();
        let mut models = Vec::new();
        for (seed, subject) in [(0x61u8, root), (0x62, other)] {
            let key = SigningKey::from_bytes(&[seed; 32]);
            let policy = CollectionPolicy::new(
                AdmissionPolicy::direct(key.verifying_key()),
                AdmissionPolicy::direct(key.verifying_key()),
            );
            let collection = pile.collection("models", policy).unwrap();
            let facts = entity! { ExclusiveId::force_ref(&subject) @
                mary::format::attrs::member: member,
            };
            pile.commit(collection, &key, facts).unwrap();
            models.push(collection.handle());
        }
        let alias_key = SigningKey::from_bytes(&[0x61; 32]);
        let alias = pile
            .collection(
                "team-models",
                CollectionPolicy::new(
                    AdmissionPolicy::direct(alias_key.verifying_key()),
                    AdmissionPolicy::direct(alias_key.verifying_key()),
                ),
            )
            .unwrap();
        let alias_handle = alias.handle();
        pile.close().unwrap();
        // An explicitly routed models collection has its own name. The model
        // lookup reaches the root check after READ admission on that descriptor.
        let err = resolve_workspace(&path, alias_handle, root, alias_key.verifying_key())
            .err()
            .unwrap();
        assert!(
            format!("{err:#}").contains("is not stated by the model collection"),
            "{err:#}"
        );
        let other_key = SigningKey::from_bytes(&[0x62; 32]);
        let err = resolve_workspace(&path, alias_handle, root, other_key.verifying_key())
            .err()
            .unwrap();
        assert!(
            format!("{err:#}").contains("not admitted to READ"),
            "{err:#}"
        );
        assert_ne!(models[0], models[1], "two collections");
        let error = match resolve(&path, models[1], root) {
            Ok(_) => panic!("resolved a root its collection does not state"),
            Err(error) => format!("{error:#}"),
        };
        assert!(
            error.contains("is not stated by the model collection")
                && error.contains(&collection_hex(models[1])),
            "{error}"
        );
        let error = match resolve(&path, models[0], root) {
            Ok(_) => panic!("a stand-in root resolved as a complete model"),
            Err(error) => format!("{error:#}"),
        };
        assert!(!error.contains("is not stated"), "{error}");
    }

    #[test]
    fn an_empty_index_is_refused_naming_its_profile() {
        let scores = Scores {
            cosines: ReconstructedCosines::default(),
            missing: 3,
            profile: WemmProfile::W4a4,
        };
        let error = scores.require_rows("Memory").unwrap_err().to_string();
        assert!(error.contains("w4a4 profile"), "{error}");
        assert!(error.contains(PROFILE_ENV), "{error}");
    }

    #[test]
    fn weights_stay_in_the_pile_unless_copying_is_chosen() {
        use std::ffi::OsStr;
        assert_eq!(
            residence_from_env_value(None).unwrap(),
            WeightResidence::PileAliased
        );
        assert_eq!(WeightResidence::default(), WeightResidence::PileAliased);
        assert_eq!(
            residence_from_env_value(Some(OsStr::new("0"))).unwrap(),
            WeightResidence::PileAliased
        );
        assert_eq!(
            residence_from_env_value(Some(OsStr::new("1"))).unwrap(),
            WeightResidence::DeviceCopy
        );
        for typo in ["", "yes", "true", " 1", "2"] {
            let error = residence_from_env_value(Some(OsStr::new(typo))).unwrap_err();
            assert!(error.to_string().contains(COPY_WEIGHTS_ENV), "{error}");
        }
    }

    /// WeMM-Embedding-9B BF16's payload bytes (byte check, 2026-11-10).
    const WEMM_PAYLOAD: u64 = 16_783_407_584;

    #[test]
    fn a_copy_is_refused_when_memavailable_is_short_of_the_weights_plus_the_margin() {
        let margin = DEFAULT_COPY_MIN_FREE_BYTES;
        let error = admit_copy(Some(WEMM_PAYLOAD + margin - 1), WEMM_PAYLOAD, margin).unwrap_err();
        // Both numbers are named: what is needed and what is available.
        assert!(
            error.contains(&(WEMM_PAYLOAD + margin).to_string()),
            "{error}"
        );
        assert!(
            error.contains(&(WEMM_PAYLOAD + margin - 1).to_string()),
            "{error}"
        );
        assert!(error.contains(&WEMM_PAYLOAD.to_string()), "{error}");
        assert!(error.contains(COPY_MIN_FREE_ENV), "{error}");
        // A box with far less than the weights alone.
        assert!(admit_copy(Some(8 << 30), WEMM_PAYLOAD, margin).is_err());
        // The margin alone can refuse, before any tensor is selected.
        assert!(admit_copy(Some(margin - 1), 0, margin).is_err());
        // One byte over the weights is still a weights refusal.
        let error = admit_copy(Some(margin), 1, margin).unwrap_err();
        assert!(error.contains("the weights need 1 bytes"), "{error}");
        // A sum past 2^64 is refused, not wrapped into a small number.
        assert!(admit_copy(Some(u64::MAX), u64::MAX, 1).is_err());
    }

    #[test]
    fn the_margin_alone_refusal_says_what_was_compared() {
        let margin = DEFAULT_COPY_MIN_FREE_BYTES;
        let error = admit_copy(Some(margin - 1), 0, margin).unwrap_err();
        // No weights were counted yet, so none are named.
        assert!(!error.contains("need 0 bytes"), "{error}");
        assert!(
            error.contains(&format!("{COPY_MIN_FREE_ENV} alone")),
            "{error}"
        );
        assert!(error.contains(&margin.to_string()), "{error}");
        assert!(error.contains(&(margin - 1).to_string()), "{error}");
    }

    #[test]
    fn a_copy_is_admitted_with_exactly_enough_or_plenty() {
        let margin = DEFAULT_COPY_MIN_FREE_BYTES;
        assert_eq!(
            admit_copy(Some(WEMM_PAYLOAD + margin), WEMM_PAYLOAD, margin),
            Ok(())
        );
        assert_eq!(admit_copy(Some(120 << 30), WEMM_PAYLOAD, margin), Ok(()));
        assert_eq!(admit_copy(Some(margin), 0, margin), Ok(()));
    }

    #[test]
    fn an_unreadable_memavailable_refuses_the_copy() {
        let error = admit_copy(None, WEMM_PAYLOAD, 0).unwrap_err();
        assert!(error.contains("could not be read"), "{error}");
        assert!(admit_copy(None, 0, 0).is_err());
        for broken in [
            "",
            "MemTotal:       127533080 kB\nMemFree:  1 kB\n",
            "MemAvailable:   lots kB\n",
            "MemAvailable:   87084912\n",
            "MemAvailable:   87084912 MB\n",
            "MemAvailable: 18446744073709551615 kB\n",
        ] {
            assert_eq!(mem_available_bytes(broken), None, "{broken:?}");
        }
        assert_eq!(
            mem_available_bytes(
                "MemTotal:       127533080 kB\nMemFree:        50331648 kB\nMemAvailable:   87084912 kB\nBuffers: 1 kB\n"
            ),
            Some(87_084_912 * 1024)
        );
    }

    #[test]
    fn the_copy_margin_is_a_byte_count_or_its_default() {
        use std::ffi::OsStr;
        assert_eq!(copy_min_free_from_env_value(None).unwrap(), 16 << 30);
        assert_eq!(
            copy_min_free_from_env_value(Some(OsStr::new("0"))).unwrap(),
            0
        );
        assert_eq!(
            copy_min_free_from_env_value(Some(OsStr::new("34359738368"))).unwrap(),
            32 << 30
        );
        for typo in ["", "16G", "-1", " 1", "1e9", "99999999999999999999"] {
            let error = copy_min_free_from_env_value(Some(OsStr::new(typo))).unwrap_err();
            assert!(error.to_string().contains(COPY_MIN_FREE_ENV), "{error}");
        }
    }

    /// A host whose `/proc/meminfo` stand-in, `name` in `dir`, reports
    /// `available_kib` as MemAvailable.
    /// Take the copy lock again after this test released it. Another test
    /// of this binary may fork a child while this test holds the lock; until
    /// that child execs (the descriptor is close-on-exec), its inherited copy
    /// of the descriptor keeps the flock. A retake at `Duration::ZERO` then
    /// fails (goal f2d145f5: 1 of 7 full-binary runs on 7 Dec). So a
    /// retake waits, boundedly: a child holds it only until it execs.
    fn retake(path: &Path) -> CopyLock {
        CopyLock::acquire(path, RETAKE_WAIT).unwrap()
    }

    /// Far longer than any fork-to-exec window, short enough that a lock
    /// really left held still fails the test.
    const RETAKE_WAIT: Duration = Duration::from_secs(10);

    /// Hand `lock` to a forked child, as a child between fork and exec holds
    /// it: the child inherits the descriptor, and the flock lives until every
    /// descriptor of it is closed. The child keeps it until the parent writes
    /// to (or closes) the returned pipe, then keeps it `linger` longer and
    /// exits. Returns the child's pid, for `waitpid`, and the pipe.
    #[cfg(unix)]
    fn held_by_a_forked_child(lock: CopyLock, linger: Duration) -> (libc::pid_t, std::fs::File) {
        use std::os::fd::FromRawFd;
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: a fresh two-element array for pipe to fill. The parent
        // writes a byte, so another process inheriting `write` cannot keep
        // the child waiting.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let [read, write] = fds;
        for fd in fds {
            // SAFETY: a descriptor pipe just gave us.
            unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        }
        // SAFETY: the child only closes, reads, sleeps and `_exit`s, all
        // async-signal-safe.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork failed");
        if pid == 0 {
            unsafe {
                libc::close(write);
                let mut byte = 0u8;
                // One byte, or end of file if the parent is gone.
                libc::read(read, (&mut byte as *mut u8).cast(), 1);
                libc::usleep(linger.as_micros() as libc::useconds_t);
                libc::_exit(0);
            }
        }
        // SAFETY: `read` is ours and closed once; `write` is ours and owned
        // by the returned File from here on.
        unsafe { libc::close(read) };
        drop(lock);
        (pid, unsafe { std::fs::File::from_raw_fd(write) })
    }

    fn copy_host(dir: &Path, name: &str, available_kib: u64) -> CopyHost {
        let meminfo = dir.join(name);
        std::fs::write(
            &meminfo,
            format!("MemTotal:       127533080 kB\nMemAvailable:   {available_kib} kB\n"),
        )
        .unwrap();
        CopyHost {
            meminfo,
            lock: Some(dir.join("cache/wemm-device-copy.lock")),
            wait: Duration::from_millis(200),
        }
    }

    fn request(residence: WeightResidence, copy_min_free: u64) -> BindRequest {
        BindRequest {
            collection: mary::model_collection::parse_collection_handle(
                "a03d075c3cc31e5644b80dda054d0d59ec5b6c898cae1305143de055b0fb75e7",
            )
            .unwrap(),
            root: Id::from_hex("85B6ACD39E6CB93EE8BA31FDEF6C4F4F").unwrap(),
            profile: WemmProfile::Bf16,
            residence,
            copy_min_free,
        }
    }

    fn bind_error(pile: &Path, request: BindRequest, host: &CopyHost) -> String {
        match Session::bind(pile, request, host) {
            Ok(_) => panic!("bound a model from a pile that does not exist"),
            Err(error) => format!("{error:#}"),
        }
    }

    /// The admission is wired into the bind: a device copy whose margin
    /// MemAvailable cannot cover is refused before the pile is even looked
    /// at, so before any device work. The pile here does not exist, and
    /// stat-ing it is the bind's first step after the admission.
    #[test]
    fn a_device_copy_bind_refuses_before_the_pile_or_the_device() {
        let dir = tempfile::tempdir().unwrap();
        let pile = dir.path().join("absent.pile");
        let margin = DEFAULT_COPY_MIN_FREE_BYTES;
        let short = copy_host(dir.path(), "short", 8 << 20); // 8 GiB
        let error = bind_error(&pile, request(WeightResidence::DeviceCopy, margin), &short);
        assert!(error.contains("refused before copying"), "{error}");
        assert!(
            error.contains(&format!("{COPY_MIN_FREE_ENV} alone")),
            "{error}"
        );
        assert!(
            !error.contains("absent.pile"),
            "it reached the pile: {error}"
        );

        // An unreadable MemAvailable refuses the same way.
        let unreadable = CopyHost {
            meminfo: dir.path().join("no-such-meminfo"),
            ..copy_host(dir.path(), "unused", 0)
        };
        let error = bind_error(&pile, request(WeightResidence::DeviceCopy, 0), &unreadable);
        assert!(error.contains("could not be read"), "{error}");
        assert!(
            !error.contains("absent.pile"),
            "it reached the pile: {error}"
        );

        // Controls: with room the copy is admitted and the bind goes on to
        // the pile, and a zero-copy bind never asks.
        let roomy = copy_host(dir.path(), "roomy", 1 << 30); // 1 TiB
        for (residence, host) in [
            (WeightResidence::DeviceCopy, &roomy),
            (WeightResidence::PileAliased, &short),
        ] {
            let error = bind_error(&pile, request(residence, margin), host);
            assert!(
                error.contains("stat") && error.contains("absent.pile"),
                "{error}"
            );
        }

        // Every bind above released the copy lock when it returned, and a
        // copy waits for one that holds it while a zero-copy bind does not.
        let lock = roomy.lock.as_deref().unwrap();
        let other = retake(lock);
        let error = bind_error(&pile, request(WeightResidence::DeviceCopy, margin), &roomy);
        assert!(error.contains("still holds"), "{error}");
        let error = bind_error(&pile, request(WeightResidence::PileAliased, margin), &roomy);
        assert!(error.contains("absent.pile"), "{error}");
        drop(other);
    }

    /// Two contenders open the lock file separately, so they hold separate
    /// open file descriptions: for `flock` that is the same as two processes.
    #[test]
    fn a_second_device_copy_waits_for_the_first_and_then_gives_up_clearly() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cache/wemm-device-copy.lock");
        let first = CopyLock::acquire(&path, Duration::ZERO).unwrap();
        let started = Instant::now();
        let Err(error) = CopyLock::acquire(&path, Duration::from_millis(300)) else {
            panic!("two device copies held the lock at once");
        };
        assert!(started.elapsed() >= Duration::from_millis(300));
        let error = format!("{error:#}");
        assert!(error.contains(COPY_WEIGHTS_ENV), "{error}");
        assert!(error.contains(&path.display().to_string()), "{error}");
        drop(first);
        // Released, never removed: the next copy locks the same file.
        assert!(path.exists());
        let _next = retake(&path);
    }

    /// The flake's shape, made deterministic: this test released the lock,
    /// but a forked child still holds the inherited descriptor. It keeps it
    /// for certain until told to let go, and then 300 ms more. A retake
    /// waits that out instead of failing.
    #[cfg(unix)]
    #[test]
    fn a_retake_waits_out_a_forked_childs_copy_of_the_lock() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wemm-device-copy.lock");
        let lock = CopyLock::acquire(&path, Duration::ZERO).unwrap();
        let (child, mut release) = held_by_a_forked_child(lock, Duration::from_millis(300));
        // The control: the child really holds it, however long this took.
        assert!(
            CopyLock::acquire(&path, Duration::ZERO).is_err(),
            "the forked child did not hold the lock"
        );
        release.write_all(&[1]).unwrap();
        drop(release);
        let _lock = retake(&path);
        let mut status = 0;
        // SAFETY: our own child, waited for once.
        assert_eq!(unsafe { libc::waitpid(child, &mut status, 0) }, child);
    }

    #[test]
    fn a_waiting_device_copy_proceeds_once_the_first_has_finished() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wemm-device-copy.lock");
        let (held, is_held) = std::sync::mpsc::channel();
        let released = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let holder = {
            let path = path.clone();
            let released = released.clone();
            std::thread::spawn(move || {
                let lock = CopyLock::acquire(&path, Duration::ZERO).unwrap();
                held.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(400));
                released.store(true, std::sync::atomic::Ordering::SeqCst);
                drop(lock);
            })
        };
        is_held.recv().unwrap();
        let _lock = CopyLock::acquire(&path, Duration::from_secs(30)).unwrap();
        // Ordering, not wall time: the waiter holds the lock only after the
        // first copy has let it go.
        assert!(
            released.load(std::sync::atomic::Ordering::SeqCst),
            "it did not wait for the first copy"
        );
        holder.join().unwrap();
    }

    /// The lock spans the reading: an admission takes it before it reads
    /// MemAvailable (with the lock held elsewhere, even an unreadable
    /// meminfo is not reached) and keeps it until it is dropped.
    #[test]
    fn an_admission_holds_the_copy_lock_from_before_its_reading_until_it_ends() {
        let dir = tempfile::tempdir().unwrap();
        let host = copy_host(dir.path(), "meminfo", 1 << 30);
        let lock = host.lock.clone().unwrap();
        let unreadable = CopyHost {
            meminfo: dir.path().join("no-such-meminfo"),
            ..copy_host(dir.path(), "unused", 0)
        };
        let other = CopyLock::acquire(&lock, Duration::ZERO).unwrap();
        let Err(error) = CopyAdmission::begin(&unreadable, 0) else {
            panic!("admitted with no MemAvailable");
        };
        let error = format!("{error:#}");
        assert!(error.contains("still holds"), "{error}");
        assert!(CopyAdmission::begin(&host, 0).is_err());
        drop(other);

        let admission = CopyAdmission::begin(&host, 0).unwrap();
        assert!(
            CopyLock::acquire(&lock, Duration::ZERO).is_err(),
            "an admitted copy did not hold the lock"
        );
        drop(admission);
        retake(&lock);
    }

    #[test]
    fn a_selection_past_the_reading_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let host = copy_host(dir.path(), "meminfo", 1 << 20); // 1 GiB
        let mut admission = CopyAdmission::begin(&host, 512 << 20).unwrap();
        assert_eq!(admission.select(256 << 20), Ok(()));
        // Exactly MemAvailable: weights plus margin.
        assert_eq!(admission.select(256 << 20), Ok(()));
        let error = admission.select(1).unwrap_err();
        assert!(error.contains(&((1u64 << 30) + 1).to_string()), "{error}");
        assert!(error.contains("the weights need"), "{error}");
    }

    #[test]
    fn the_bind_line_says_where_the_weights_are() {
        let pile = Path::new("/p.pile");
        assert_eq!(
            bind_note(759, pile, 43.04, WeightResidence::DeviceCopy, 18_000_000_000),
            "wemm: bound 759 tensors from /p.pile in 43.0 s; weights copied to device memory (16.76 GiB, WEMM_COPY_WEIGHTS=1)"
        );
        assert_eq!(
            bind_note(759, pile, 16.0, WeightResidence::PileAliased, 0),
            "wemm: bound 759 tensors from /p.pile in 16.0 s; weights read zero-copy from the pile"
        );
    }

    /// The CPU half of a binding against a real pile: the complete root
    /// resolves from `WEMM_RESOLVE_PILE`'s collection `WEMM_RESOLVE_MODELS`
    /// (64 hex digits), its assets validate, and the rebuilt tokenizer frames
    /// text exactly like the checkpoint's `tokenizer.json` at
    /// `WEMM_RESOLVE_TOKENIZER_JSON` with the template at
    /// `WEMM_RESOLVE_TEMPLATE`. No device is touched.
    #[test]
    #[ignore = "requires a pile holding the complete WeMM root"]
    fn the_complete_root_resolves_without_a_device() {
        let var = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("{name}"));
        let handle =
            mary::model_collection::parse_collection_handle(&var("WEMM_RESOLVE_MODELS")).unwrap();
        let root = Id::from_hex(&var("WEMM_RESOLVE_ROOT")).unwrap();
        let started = std::time::Instant::now();
        let resolved = resolve(Path::new(&var("WEMM_RESOLVE_PILE")), handle, root).unwrap();
        eprintln!(
            "resolved root {root:X} from collection {} ({} facts) in {:.1} s",
            hex::encode(resolved.collection.handle().raw),
            resolved.snapshot.facts().len(),
            started.elapsed().as_secs_f64()
        );
        let reference = InputCodec::from_assets(
            &std::fs::read(var("WEMM_RESOLVE_TOKENIZER_JSON")).unwrap(),
            &std::fs::read(var("WEMM_RESOLVE_TEMPLATE")).unwrap(),
        )
        .unwrap();
        let codec = resolved.assets.codec();
        let texts = [
            "hello",
            "a red crab with claws",
            "The Rust borrow checker enforces ownership: one mutable reference or many shared ones.",
            "  naïve façade, 漢字, emoji 🦀, tabs\tand\nnewlines  ",
            "<think>x</think> <tool_call>y</tool_call>",
        ];
        for text in texts {
            assert_eq!(
                codec.text(text).unwrap().as_slice(),
                reference.text(text).unwrap().as_slice(),
                "{text:?}"
            );
        }
        assert_eq!(
            codec.image().unwrap().as_slice(),
            reference.image().unwrap().as_slice()
        );
        assert!(codec.text("<embedding>").is_err());
        let ids = codec.text("hello").unwrap();
        eprintln!(
            "{} texts and the image placeholder framed identically; \"hello\" -> {:?}",
            texts.len(),
            ids.as_slice()
        );
    }

    /// The real model on a scratch pile: five memories (one a wordless image
    /// of a red crab), three knowledge fragments and two files, indexed through one
    /// bound session, then found again by text queries. Needs a GB10 under
    /// the gb10 lock, `WEMM_MODEL_PILE` (a pile whose `models` collection
    /// holds the complete root; its contents are copied into the scratch pile
    /// first), `TRIBLESPACE_COLLECTION_MODELS`, `WEMM_ROOT`, and
    /// `WEMM_GATE_PNG` naming a PNG of a red crab.
    #[test]
    #[ignore = "requires a GB10, a pile holding the complete WeMM root and WEMM_GATE_PNG"]
    fn memory_knowledge_and_files_answer_text_queries_on_a_scratch_pile() {
        use crate::memory::operations::parse_time_range;
        use crate::out::{Out, Part};

        let png = std::fs::read(std::env::var("WEMM_GATE_PNG").unwrap()).unwrap();
        let model_pile = std::env::var("WEMM_MODEL_PILE").unwrap();
        let models = std::env::var("TRIBLESPACE_COLLECTION_MODELS").unwrap();
        crate::test_support::clear_ambient_environment();
        let dir = tempfile::tempdir().unwrap();
        let pile = dir.path().join("scratch.pile");
        // The model lives in the pile its indexes are written to; a copy, so
        // the test's writes never reach the model pile it was given.
        std::fs::copy(&model_pile, &pile).unwrap();
        std::env::set_var("TRIBLESPACE_COLLECTION_MODELS", models);
        crate::storage::initialize_signer(&pile, None).unwrap();
        let storage = crate::storage::Storage::shared(pile.clone(), None);
        let memory = crate::memory::Memory::with_storage(storage.clone());
        let knowledge = crate::knowledge::Knowledge::with_storage(storage.clone());
        let files = crate::files::Files::with_storage(storage.clone());

        let day = |n: u32| {
            parse_time_range(&format!("2026-01-0{n}T08:00:00..2026-01-0{n}T09:00:00")).unwrap()
        };
        let texts = [
            "We repaired the bicycle chain in the garage and oiled the rusty gears.",
            "The sourdough starter finally rose, and we baked two loaves of rye bread.",
            "A thunderstorm knocked out the power, so we read by candlelight all evening.",
            "We tuned the guitar and practised the chord progression for the new song.",
        ];
        let chunks: Vec<Id> = texts
            .iter()
            .zip(1..)
            .map(|(text, n)| memory.create(text, Some(day(n)), &[]).unwrap().id)
            .collect();
        let crab = memory.image(&png, day(5)).unwrap().id;
        let revisions: Vec<Id> = [
            ("Borrowing", "= Borrowing\nThe Rust borrow checker enforces ownership: one mutable reference or many shared ones, never both."),
            ("Tomatoes", "= Tomatoes\nTomato seedlings want full sun, deep watering and a stake once they reach knee height."),
            ("Tides", "= Tides\nThe moon's gravity raises two bulges of ocean water, giving most coasts two high tides a day."),
        ]
        .into_iter()
        .map(|(title, content)| knowledge.create(title, content, &[], false).unwrap())
        .collect();
        // The tides revision is superseded: its rows exist, but it is not current.
        let tides = revisions[2];
        let volcanoes = knowledge
            .edit(
                &format!("{tides:x}"),
                Some("= Tides\nVolcanoes erupt molten rock and ash when magma pressure breaks the crust."),
                None,
                &[],
                false,
            )
            .unwrap();
        files
            .add_bytes(
                anybytes::Bytes::from_source(png.clone()),
                "crab.png",
                "image/png",
                &[],
            )
            .unwrap();
        files
            .add_bytes(
                anybytes::Bytes::from_source(
                    b"Quarterly tax return: list deductions, attach receipts, file before April."
                        .to_vec(),
                ),
                "taxes.txt",
                "text/plain",
                &[],
            )
            .unwrap();

        let run = |operation: &mut dyn FnMut(&mut Out<'_>) -> Result<()>| {
            let mut text = String::new();
            let mut emit = |part: Part| {
                if let Part::Text { text: line } = part {
                    text.push_str(&line);
                }
                Ok(())
            };
            operation(&mut Out::new(&mut emit)).unwrap();
            text
        };
        let session = Session::from_env(&pile).unwrap();
        let started = std::time::Instant::now();
        for derived in [
            memory.derive_wemm(&session).unwrap(),
            knowledge.derive_wemm(&session).unwrap(),
            files.derive_wemm(&session).unwrap(),
        ] {
            eprintln!("{derived}");
            assert_eq!(derived.missing, 0, "{derived}");
        }
        eprintln!("indexed in {:.1} s", started.elapsed().as_secs_f64());

        let first = |report: String| report.lines().next().unwrap_or_default().to_owned();
        let bread = run(&mut |out| memory.similar_with(&session, "baking bread at home", out));
        eprintln!("{bread}");
        assert!(first(bread).contains(&format!("{:x}", chunks[1])));
        let crustacean =
            run(&mut |out| memory.similar_with(&session, "a red crab with claws", out));
        eprintln!("{crustacean}");
        assert!(
            first(crustacean).contains(&format!("{crab:x}")),
            "an image chunk answers text"
        );
        let rust = knowledge
            .similar_with(&session, "how references and mutation are checked")
            .unwrap()
            .value;
        eprintln!("{rust}");
        assert!(first(rust).contains(&format!("{:x}", revisions[0])));
        let ocean = knowledge
            .similar_with(&session, "the moon pulls the ocean into high tides")
            .unwrap()
            .value;
        eprintln!("{ocean}");
        assert!(
            !ocean.contains(&format!("{tides:x}")),
            "a superseded revision is not answered"
        );
        let lava = knowledge
            .similar_with(&session, "lava from an erupting volcano")
            .unwrap()
            .value;
        eprintln!("{lava}");
        assert!(first(lava).contains(&format!("{volcanoes:x}")));
        let picture = run(&mut |out| {
            files.similar_with(
                &session,
                &crate::files::operations::SimilarityOptions {
                    id: None,
                    text: Some("a red crab with claws"),
                    floor: None,
                    limit: 2,
                    tags: &[],
                },
                out,
            )
        });
        eprintln!("{picture}");
        assert!(picture
            .lines()
            .nth(1)
            .unwrap_or_default()
            .contains("crab.png"));
        storage.close().unwrap();
    }
    /// The W4A4 profile on the real stored NVFP4 root. Needs a GB10 under the
    /// gb10 lock, `WEMM_W4A4_PILE` (a WRITABLE copy of a pile whose `models`
    /// collection `WEMM_GATE_MODELS` (64 hex digits; set as
    /// `TRIBLESPACE_COLLECTION_MODELS` after the ambient routes are cleared)
    /// holds the NVFP4 root
    /// `WEMM_ROOT`, alone in its directory: the test initializes a signing
    /// key beside it and writes Memory entries and their index into it), and
    /// optionally `WEMM_GATE_PNG` (a PNG to journal as a wordless image) and
    /// `WEMM_GATE_PROFILE` (`w4a4`, the default, or `w4a4-vw4a16` for a root
    /// that also stores its vision linears as NVFP4; then the W4A4 profile
    /// must refuse the root too, and "W4A4" below means that profile).
    ///
    /// Checks, in order: the BF16 profile refuses the NVFP4 root before any
    /// device work; a bind naming another `models` collection of the same
    /// pile, which does not state the root, is refused (the root is never
    /// looked for elsewhere); a W4A4 bind's identity is the collection, the
    /// root and the W4A4 profile; a row is the same alone and in a batch;
    /// Memory derives completely under the W4A4 descriptor, which binds back
    /// to that identity, names the collection, and is neither the BF16
    /// descriptor nor the descriptor of the same root in another collection;
    /// a query finds what it should; and mappings of the BF16 profile or of
    /// another collection neither compute here nor are computed by this
    /// runtime.
    #[test]
    #[ignore = "requires a GB10, a writable pile holding the stored NVFP4 WeMM root"]
    fn a_w4a4_bind_on_the_stored_root_derives_rows_under_its_own_descriptor() {
        use crate::memory::operations::parse_time_range;
        use crate::out::{Out, Part};
        use triblespace::core::blob::encodings::rawbytes::RawBytes;
        use triblespace::core::blob::{IntoBlob, TryFromBlob};
        use triblespace::core::inline::encodings::hash::Handle;
        use triblespace::core::repo::{BlobStoreGet, SnapshotSource};
        use triblespace::core::trible::Trible;
        use triblespace_search::semantic_wemm::GB10_NATIVE_W4A4_PROFILE;

        let pile = PathBuf::from(std::env::var("WEMM_W4A4_PILE").unwrap());
        let models = std::env::var("WEMM_GATE_MODELS").unwrap();
        let collection = mary::model_collection::parse_collection_handle(&models).unwrap();
        let root = Id::from_hex(&std::env::var("WEMM_ROOT").unwrap()).unwrap();
        let png = std::env::var_os("WEMM_GATE_PNG").map(|p| std::fs::read(p).unwrap());
        let profile = match std::env::var_os("WEMM_GATE_PROFILE") {
            None => WemmProfile::W4a4,
            value => profile_from_env_value(value.as_deref()).unwrap(),
        };
        assert_ne!(
            profile,
            WemmProfile::Bf16,
            "the gate binds an NVFP4 profile"
        );
        crate::test_support::clear_ambient_environment();
        std::env::set_var("TRIBLESPACE_COLLECTION_MODELS", models);
        crate::storage::initialize_signer(&pile, None).unwrap();
        let host = CopyHost::this_host();
        let bind_in = |collection, profile| {
            Session::bind(
                &pile,
                BindRequest {
                    collection,
                    root,
                    profile,
                    residence: WeightResidence::PileAliased,
                    copy_min_free: 0,
                },
                &host,
            )
        };
        let bind = |profile| bind_in(collection, profile);

        let Err(refused) = bind(WemmProfile::Bf16) else {
            panic!("the BF16 profile bound a root that stores NVFP4 projections");
        };
        let refused = format!("{refused:#}");
        eprintln!("refused bf16 on the NVFP4 root: {refused}");
        assert!(refused.contains("as NVFP4"), "{refused}");
        if profile == WemmProfile::W4a4Vw4a16 {
            // 4C72 names a BF16 vision tower: it refuses a root storing
            // NVFP4 vision linears before any device work.
            let Err(refused) = bind(WemmProfile::W4a4) else {
                panic!("the W4A4 profile bound a root that stores NVFP4 vision linears");
            };
            let refused = format!("{refused:#}");
            eprintln!("refused w4a4 on the NVFP4-vision root: {refused}");
            assert!(refused.contains("set it to w4a4-vw4a16"), "{refused}");
        }

        // Another `models` collection in the same pile, which states
        // something but not the root: asked for, it is refused, although
        // the pile's other collection holds the root.
        let elsewhere = {
            use triblespace::core::collection::{AdmissionPolicy, CollectionPolicy};
            let key = SigningKey::from_bytes(&[0x5e; 32]);
            let policy = CollectionPolicy::new(
                AdmissionPolicy::direct(key.verifying_key()),
                AdmissionPolicy::direct(key.verifying_key()),
            );
            let mut store = triblespace::core::repo::pile::Pile::open(&pile).unwrap();
            let elsewhere = store.collection("models", policy).unwrap();
            let subject = Id::new([0x5e; 16]).unwrap();
            let facts = entity! { ExclusiveId::force_ref(&subject) @
                mary::format::attrs::member: Id::new([0x5f; 16]).unwrap(),
            };
            store.commit(elsewhere, &key, facts).unwrap();
            store.close().unwrap();
            elsewhere.handle()
        };
        assert_ne!(elsewhere, collection);
        let Err(refused) = bind_in(elsewhere, profile) else {
            panic!("bound the root from a collection that does not state it");
        };
        let refused = format!("{refused:#}");
        eprintln!(
            "refused the root from collection {}: {refused}",
            collection_hex(elsewhere)
        );
        assert!(
            refused.contains("is not stated by the model collection")
                && refused.contains(&collection_hex(elsewhere)),
            "{refused}"
        );

        let started = Instant::now();
        let session = bind(profile).unwrap();
        eprintln!(
            "wemm {} bind {:.1} s",
            profile.label(),
            started.elapsed().as_secs_f64()
        );
        assert_eq!(
            session.identity(),
            WemmIdentity {
                model_collection: collection,
                model_root: root,
                kernel_profile: profile.id(),
            }
        );
        assert_eq!(
            WemmProfile::of(session.identity().kernel_profile),
            Some(profile)
        );
        if profile == WemmProfile::W4a4 {
            assert_eq!(session.identity().kernel_profile, GB10_NATIVE_W4A4_PROFILE);
        }
        eprintln!(
            "identity collection {} root {:X} profile {:X}",
            collection_hex(session.identity().model_collection),
            session.identity().model_root,
            session.identity().kernel_profile
        );

        // Every row is computed independently: a text's row alone and in a
        // batch of four are the same bytes (after the early forwards).
        {
            let mut runtime = session.runtime.lock().unwrap();
            for _ in 0..probe::EARLY_FORWARDS {
                runtime.probe_texts(&probe::PROBE_TEXTS).unwrap();
            }
            let batch = runtime.probe_texts(&probe::PROBE_TEXTS).unwrap().raw;
            for (at, text) in probe::PROBE_TEXTS.iter().enumerate() {
                let alone = runtime.probe_texts(&[text]).unwrap().raw;
                assert_eq!(
                    alone,
                    batch[at * 8192..(at + 1) * 8192],
                    "text {at}: its row alone differs from its row in the batch"
                );
            }
            eprintln!(
                "identity batch-invariant rows: {} texts alone == in their batch",
                probe::PROBE_TEXTS.len()
            );
        }

        let storage = crate::storage::Storage::shared(pile.clone(), None);
        let memory = crate::memory::Memory::with_storage(storage.clone());
        let day = |n: u32| {
            parse_time_range(&format!("2026-01-0{n}T08:00:00..2026-01-0{n}T09:00:00")).unwrap()
        };
        let texts = [
            "We repaired the bicycle chain in the garage and oiled the rusty gears.",
            "The sourdough starter finally rose, and we baked two loaves of rye bread.",
            "A thunderstorm knocked out the power, so we read by candlelight all evening.",
            "We tuned the guitar and practised the chord progression for the new song.",
        ];
        let chunks: Vec<Id> = texts
            .iter()
            .zip(1..)
            .map(|(text, n)| memory.create(text, Some(day(n)), &[]).unwrap().id)
            .collect();
        let crab = png
            .as_ref()
            .map(|png| memory.image(png, day(5)).unwrap().id);

        let started = Instant::now();
        let derived = memory.derive_wemm(&session).unwrap();
        eprintln!(
            "derived {derived} ({:.1} s)",
            started.elapsed().as_secs_f64()
        );
        assert_eq!(derived.missing, 0, "{derived}");
        assert!(
            derived.rows >= texts.len() + usize::from(crab.is_some()),
            "{derived}"
        );

        // The index derived into is the W4A4 descriptor: it binds back to the
        // session's identity, collection included, and the BF16 descriptor
        // of the same root and content, and the descriptor of the same root
        // and profile in another collection, are other descriptors.
        let snapshot = mary::persist::read_model_pile_snapshot_read_only(&pile).unwrap();
        let blob: triblespace::core::blob::Blob<SimpleArchive> =
            snapshot.get(derived.index).unwrap();
        let described = Fragment::from(TribleSet::try_from_blob(blob).unwrap());
        let mapping = Index::bind(&Fragment::empty(), &described).unwrap();
        assert_eq!(mapping.identity(), session.identity());
        assert_eq!(mapping.identity().model_collection, collection);
        eprintln!(
            "index {} mapping {:X} descriptor binds to collection {} root {:X} profile {:X}",
            hex::encode(derived.index.raw),
            mapping.fragment().root().unwrap(),
            collection_hex(mapping.identity().model_collection),
            mapping.identity().model_root,
            mapping.identity().kernel_profile
        );
        let bf16 = Index::new(
            mapping.content_attributes(),
            WemmIdentity {
                kernel_profile: WemmProfile::Bf16.id(),
                ..session.identity()
            },
            DEFAULT_WINDOW_CAP,
        )
        .unwrap();
        assert_ne!(bf16.fragment().root(), mapping.fragment().root());
        let moved = Index::new(
            mapping.content_attributes(),
            WemmIdentity {
                model_collection: elsewhere,
                ..session.identity()
            },
            DEFAULT_WINDOW_CAP,
        )
        .unwrap();
        assert_ne!(moved.fragment().root(), mapping.fragment().root());

        let mut report = String::new();
        let mut emit = |part: Part| {
            if let Part::Text { text } = part {
                report.push_str(&text);
            }
            Ok(())
        };
        memory
            .similar_with(&session, "baking bread at home", &mut Out::new(&mut emit))
            .unwrap();
        eprintln!("query: {report}");
        assert!(report
            .lines()
            .next()
            .unwrap_or_default()
            .contains(&format!("{:x}", chunks[1])));

        // A mapping of another profile or another collection is neither
        // computable here nor computed: this runtime refuses it rather than
        // put rows under an index it did not bind.
        let mut facts = TribleSet::new();
        let content = mapping.content_attributes().next().unwrap();
        facts.insert(&Trible::force(
            &Id::new([1; 16]).unwrap(),
            &content,
            &Inline::<Handle<RawBytes>>::new([5; 32]),
        ));
        let mut repo = triblespace::core::repo::memoryrepo::MemoryRepo::default();
        let reader = repo.snapshot().unwrap();
        let (computable, refusals) = with_wemm_runtime(Arc::clone(&session.runtime), || {
            (
                (
                    bf16.computable_here(),
                    moved.computable_here(),
                    mapping.computable_here(),
                ),
                [
                    bf16.map(&facts.clone().to_blob(), &reader)
                        .unwrap_err()
                        .to_string(),
                    moved
                        .map(&facts.to_blob(), &reader)
                        .unwrap_err()
                        .to_string(),
                ],
            )
        })
        .unwrap();
        eprintln!(
            "refused bf16 mapping under the w4a4 runtime: {}",
            refusals[0]
        );
        eprintln!(
            "refused the mapping of collection {} under the runtime bound from {}: {}",
            collection_hex(elsewhere),
            collection_hex(collection),
            refusals[1]
        );
        assert_eq!(computable, (false, false, true));
        for refusal in &refusals {
            assert!(refusal.contains("does not match"), "{refusal}");
        }
        storage.close().unwrap();
    }

    static WEMM_TEST_ENV_LOCK: Mutex<()> = Mutex::new(());

    struct ScopedEnv {
        saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
        _guard: std::sync::MutexGuard<'static, ()>,
    }

    impl ScopedEnv {
        fn set(pairs: &[(&'static str, Option<String>)]) -> Self {
            let guard = WEMM_TEST_ENV_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut saved = Vec::with_capacity(pairs.len());
            for (name, value) in pairs {
                saved.push((*name, std::env::var_os(name)));
                match value {
                    Some(v) => std::env::set_var(name, v),
                    None => std::env::remove_var(name),
                }
            }
            Self {
                saved,
                _guard: guard,
            }
        }
    }

    impl Drop for ScopedEnv {
        fn drop(&mut self) {
            for (name, value) in self.saved.iter().rev() {
                match value {
                    Some(v) => std::env::set_var(name, v),
                    None => std::env::remove_var(name),
                }
            }
        }
    }

    /// CPU-only stand-in for `WemmIndex<Embedding>` that writes deterministic
    /// synthetic NVFP4 rows so tests can exercise all query call sites without
    /// a GPU or model weights.
    struct SyntheticWemmIndex(Index);

    impl DeriveMapping for SyntheticWemmIndex {
        type Source = SimpleArchive;
        type Target = NvFp4CosineSet<Embedding>;

        fn fragment(&self) -> Fragment {
            self.0.fragment()
        }

        fn bind(source: &Fragment, target: &Fragment) -> Result<Self, CollectionOperationError> {
            Index::bind(source, target).map(Self)
        }

        fn computable_here(&self) -> bool {
            true
        }

        fn map<R: StoreRead>(
            &self,
            source: &Blob<SimpleArchive>,
            _reader: &R,
        ) -> Result<Blob<Self::Target>, CollectionOperationError> {
            use mary::nn::nvfp4_cosine::QuantizedRow;
            use triblespace::core::blob::encodings::rawbytes::RawBytes;
            use triblespace::core::blob::TryFromBlob;
            use triblespace::core::inline::encodings::hash::Handle;
            let facts = TribleSet::try_from_blob(source.clone())
                .map_err(|e| CollectionOperationError::Fatal(e.to_string()))?;
            let mut rows = Vec::new();
            for attr in self.0.content_attributes() {
                for handle in find!(
                    handle: Inline<Handle<RawBytes>>,
                    temp!(
                        (subject),
                        facts.pattern::<Handle<RawBytes>>(subject, attr.to_inline(), handle)
                    )
                ) {
                    let mut vec = vec![0.0_f32; 4096];
                    // Pick a deterministic axis from the first two bytes so each
                    // content handle gets a distinct unit vector.
                    let axis = usize::from(handle.raw[0]) % 4096;
                    vec[axis] = 1.0;
                    let row = QuantizedRow::quantize(&vec, 4096)
                        .map_err(|e| CollectionOperationError::Fatal(e.to_string()))?;
                    rows.push((handle.raw, row));
                }
            }
            NvFp4CosineSet::from_quantized_rows_4096(rows)
                .map_err(|e| CollectionOperationError::Fatal(e.to_string()))
        }
    }

    #[test]
    fn mail_and_teams_search_use_the_keyed_source_without_a_retired_key() -> Result<()> {
        use crate::schemas::{archive::archive, mail, teams};
        use crate::storage::Storage;
        use mail::projection;
        use triblespace::core::{signing::SCHEME_ML_DSA_44, signing_key_file};

        let dir = tempfile::tempdir()?;
        let pile = dir.path().join("search.pile");
        std::fs::File::create(&pile)?;
        let key = dir.path().join("self.key");
        signing_key_file::init_typed(&key, SCHEME_ML_DSA_44)?;
        let storage = Storage::shared_local(pile, Some(key));
        storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            for (scope, facts) in [
                (
                    mail::DEFAULT_SCOPE_ID,
                    entity! { _ @ projection::subject: "Parcel", projection::body: "In transit" },
                ),
                (
                    teams::DEFAULT_SCOPE_ID,
                    entity! { _ @ archive::content: "Sent" },
                ),
            ] {
                let source =
                    storage.open_collection_write_as(writer.store(), scope, &node, runtime)?;
                writer.commit(source, facts)?;
                writer.ensure_downstream(source)?;
            }
            Ok(())
        })?;
        assert_eq!(crate::mail::index::index(&storage)?, [1; 4]);
        assert_eq!(crate::teams::index::index(&storage)?, [1; 2]);
        storage.close()?;

        // No model has run. The same signed source must show one pending
        // foundation on each query, even after reopening.
        let query = "parcel";
        let asked = Asked {
            identity: WemmIdentity {
                model_collection: Inline::new([0xa0; 32]),
                model_root: Id::new([1; 16]).unwrap(),
                kernel_profile: WemmProfile::Bf16.id(),
            },
            profile: WemmProfile::Bf16,
            asked: AskedFor::Text(query.into()),
            embedding: unit(0),
        };
        for (name, error) in [
            (
                "Mail",
                crate::mail::index::similar(&storage, Scorer::Asked(&asked), query, 1).err(),
            ),
            (
                "Teams",
                crate::teams::index::similar(&storage, Scorer::Asked(&asked), None, query, 1).err(),
            ),
        ] {
            let error = error.expect("a pending index cannot answer");
            let message = error.to_string();
            assert!(
                message.contains(&format!("the {name} WeMM index"))
                    && message.contains("1 commit(s) to derive"),
                "{error:#}"
            );
        }
        storage.close()
    }

    #[test]
    fn wemm_inherits_the_selected_keyed_source_on_registration_and_reopen() {
        use triblespace::core::{
            capability::QuorumOutcome, collection::successor, signing::Signer,
        };

        let fixture = fixture();
        let public = Signer::ml_dsa_44_from_seed(&[43; 32]).unwrap().public_key();
        fixture
            .storage
            .with_store(|store, _, _| {
                let source = crate::storage::Storage::register_keyed_private(
                    store,
                    crate::schemas::memory::DEFAULT_SCOPE_ID,
                    &public,
                )?;
                let attrs = crate::memory::operations::content_attributes();
                let before = store.snapshot()?;
                let (_, target) = register_index(store, source, &attrs, fixture.identity, &before)?;
                let after = store.snapshot()?;
                assert_eq!(
                    source.policy_bindings(&before)?.facts(),
                    target.policy_bindings(&after)?.facts()
                );
                assert_eq!(
                    successor::decide_keyed_writer(
                        &after,
                        target.handle(),
                        public.get_handle(),
                        &[]
                    ),
                    QuorumOutcome::Met
                );
                let (_, reopened) =
                    register_index(store, source, &attrs, fixture.identity, &after)?;
                assert_eq!(target.handle(), reopened.handle());
                Ok(())
            })
            .unwrap();
    }

    fn seed_synthetic_wemm_indexes(storage: &crate::storage::Storage, identity: WemmIdentity) {
        use crate::schemas::{files, memory, wiki};
        seed_synthetic_wemm(
            storage,
            identity,
            vec![
                (
                    memory::DEFAULT_SCOPE_ID,
                    crate::memory::operations::content_attributes().to_vec(),
                ),
                (wiki::DEFAULT_SCOPE_ID, vec![wiki::attrs::content.id()]),
                (files::DEFAULT_SCOPE_ID, vec![files::file::content.id()]),
            ],
        );
    }

    /// Synthetic WeMM rows for each (scope, attributes) of `specs`.
    fn seed_synthetic_wemm(
        storage: &crate::storage::Storage,
        identity: WemmIdentity,
        specs: Vec<(Id, Vec<Id>)>,
    ) {
        storage
            .with_store(|store, signer, runtime| {
                for (scope, attrs) in specs {
                    let source =
                        storage.open_collection_local(store, scope, signer.verifying_key())?;
                    let policy = source.policy(&store.snapshot()?)?;
                    let mapping =
                        SyntheticWemmIndex(Index::new(attrs, identity, DEFAULT_WINDOW_CAP)?);
                    let target = store.derive_with(source, mapping, policy)?;
                    runtime.block_on(store.maintain_with::<SyntheticWemmIndex>(target, signer))?;
                }
                Ok(())
            })
            .unwrap();
    }

    /// A scratch pile with two memories, a Knowledge page and a file, and
    /// synthetic WeMM rows for all three (no device): each content's row is
    /// the unit vector on the axis its handle's first byte names.
    struct Fixture {
        _dir: tempfile::TempDir,
        pile: PathBuf,
        key: PathBuf,
        storage: crate::storage::Storage,
        identity: WemmIdentity,
        models_handle: CollectionHandle,
        root: Id,
        memory: crate::memory::Memory,
        knowledge: crate::knowledge::Knowledge,
        files: crate::files::Files,
    }

    const SOURDOUGH: &str = "Sourdough starter rose for rye bread.";
    const BICYCLE: &str = "Repaired the bicycle chain in the garage.";
    const BORROWING: &str = "= Borrowing\nThe borrow checker enforces ownership.";
    const TAXES: &[u8] = b"Quarterly tax receipts";
    /// The content of the file a file query asks about.
    const NOTE: &[u8] = b"Receipts to file before the deadline";
    /// The subject and body of the synthetic mail a meaning query finds,
    /// sharing no word with the query.
    const PARCEL_SUBJECT: &str = "Your order has shipped";
    const PARCEL_BODY: &str = "Tracking number 0042, arriving Thursday.";
    const TEAMS_SHIP_BODY: &str = "Shipment 0042 left the depot";
    const DISCORD_SHIP_BODY: &str = "Courier dropped box 0099 at reception";

    /// The axis a synthetic row of `content` lies on.
    fn axis(content: &[u8]) -> usize {
        let handle: Inline<inlineencodings::Handle<blobencodings::RawBytes>> =
            anybytes::Bytes::from_source(content.to_vec())
                .to_blob()
                .get_handle();
        usize::from(handle.raw[0]) % 4096
    }

    fn unit(axis: usize) -> Vec<f32> {
        let mut vector = vec![0.0_f32; 4096];
        vector[axis] = 1.0;
        vector
    }

    /// What the stand-in maintainer embeds each query as: for a text, the
    /// axis of the content it should find, so a served query ranks that
    /// content first; for the note's content, halfway between its own axis
    /// and the taxes file's.
    fn stand_in_embedding(input: resident::Input<'_>) -> std::result::Result<Vec<f32>, String> {
        let text = match input {
            resident::Input::Text(text) => text,
            resident::Input::Content(NOTE) => {
                let mut vector = unit(axis(NOTE));
                vector[axis(TAXES)] = 1.0;
                return Ok(vector);
            }
            resident::Input::Content(_) => return Err("no content but the note".into()),
        };
        match text {
            "baking bread" => Ok(unit(axis(SOURDOUGH.as_bytes()))),
            "ownership" => Ok(unit(axis(BORROWING.as_bytes()))),
            "tax receipts" => Ok(unit(axis(TAXES))),
            "where is my package" => Ok(unit(axis(PARCEL_SUBJECT.as_bytes()))),
            "did the delivery leave" => Ok(unit(axis(TEAMS_SHIP_BODY.as_bytes()))),
            "did the courier arrive" => Ok(unit(axis(DISCORD_SHIP_BODY.as_bytes()))),
            text if text.starts_with("too long") => Err("the text exceeds the token limit".into()),
            text => Ok(unit(text.len() % 4096)),
        }
    }

    fn fixture() -> Fixture {
        use crate::memory::operations::parse_time_range;
        use triblespace::core::metadata;

        let dir = tempfile::tempdir().unwrap();
        let pile = dir.path().join("scratch.pile");
        let key = dir.path().join("scratch.key");
        std::fs::File::create(&pile).unwrap();
        crate::storage::initialize_signer(&pile, Some(&key)).unwrap();
        let storage = crate::storage::Storage::shared_local(pile.clone(), Some(key.clone()));

        let root = Id::new([0x42; 16]).unwrap();
        let models_handle = storage
            .with_store(|store, signer, _| {
                let policy = crate::collection_names::private_policy(signer.verifying_key());
                let models = store.collection("models", policy)?;
                store.commit(
                    models,
                    signer,
                    entity! { ExclusiveId::force_ref(&root) @ metadata::name: "synthetic-wemm" },
                )?;
                Ok(models.handle())
            })
            .unwrap();
        let identity = WemmIdentity {
            model_collection: models_handle,
            model_root: root,
            kernel_profile: WemmProfile::W4a4Vw4a16.id(),
        };
        let memory = crate::memory::Memory::with_storage(storage.clone());
        let knowledge = crate::knowledge::Knowledge::with_storage(storage.clone());
        let files = crate::files::Files::with_storage(storage.clone());
        // Two chunks on one span, so `memory context --about` has a choice
        // and asks its semantic scorer.
        let span = parse_time_range("2026-01-01T08:00:00..2026-01-01T09:00:00").unwrap();
        memory.create(SOURDOUGH, Some(span), &[]).unwrap();
        memory.create(BICYCLE, Some(span), &[]).unwrap();
        knowledge
            .create("Borrowing", BORROWING, &[], false)
            .unwrap();
        files
            .add_bytes(
                anybytes::Bytes::from_source(TAXES.to_vec()),
                "taxes.txt",
                "text/plain",
                &[],
            )
            .unwrap();
        assert_ne!(axis(SOURDOUGH.as_bytes()), axis(BICYCLE.as_bytes()));
        seed_synthetic_wemm_indexes(&storage, identity);
        Fixture {
            _dir: dir,
            pile,
            key,
            storage,
            identity,
            models_handle,
            root,
            memory,
            knowledge,
            files,
        }
    }

    impl Fixture {
        /// The environment a query process reads its model from.
        fn env(&self) -> ScopedEnv {
            ScopedEnv::set(&[
                (
                    "TRIBLESPACE_COLLECTION_MODELS",
                    Some(collection_hex(self.models_handle)),
                ),
                ("WEMM_ROOT", Some(format!("{:X}", self.root))),
                (
                    PROFILE_ENV,
                    Some(WemmProfile::W4a4Vw4a16.label().to_owned()),
                ),
                ("WEMM_COPY_WEIGHTS", None),
            ])
        }

        /// A second file with its own synthetic row: the content a file query
        /// asks about. Its id, as `files similar <id>` takes it.
        fn note(&self) -> String {
            let id = self
                .files
                .add_bytes(
                    anybytes::Bytes::from_source(NOTE.to_vec()),
                    "note.txt",
                    "text/plain",
                    &[],
                )
                .unwrap();
            assert_ne!(axis(NOTE), axis(TAXES));
            seed_synthetic_wemm_indexes(&self.storage, self.identity);
            format!("{id:X}")
        }

        fn pile_len(&self) -> u64 {
            std::fs::metadata(&self.pile).unwrap().len()
        }

        /// How many query entities, text and content, the resident
        /// collection holds.
        fn queries(&self) -> usize {
            self.storage
                .with_store(|store, signer, _| {
                    let collection = store.collection(
                        resident::COLLECTION_NAME,
                        crate::collection_names::private_policy(signer.verifying_key()),
                    )?;
                    let facts = store.snapshot()?.collection(collection)?.view::<TribleSet>()?;
                    Ok(find!(
                        query: Id,
                        pattern!(&facts, [{ ?query @ crate::schemas::wemm_query::query_text: _?text }])
                    )
                    .count()
                        + find!(
                            query: Id,
                            pattern!(&facts, [{ ?query @ crate::schemas::wemm_query::query_content: _?content }])
                        )
                        .count())
                })
                .unwrap()
        }
    }

    /// The stand-in maintainer: answers every pending query once.
    fn serve_once(storage: &crate::storage::Storage) -> usize {
        storage
            .with_authored(|writer, runtime| {
                resident::serve(
                    writer,
                    runtime,
                    |_| true,
                    |_, input, _| Ok(Some(stand_in_embedding(input))),
                )
            })
            .unwrap()
    }

    fn text_of(f: impl FnOnce(&mut crate::out::Out<'_>) -> Result<()>) -> Result<String> {
        let mut text = String::new();
        f(&mut crate::out::Out::new(&mut |part| {
            if let crate::out::Part::Text { text: line } = part {
                text.push_str(&line);
                text.push('\n');
            }
            Ok(())
        }))?;
        Ok(text)
    }

    fn files_text(text: &str) -> crate::files::operations::SimilarityOptions<'_> {
        crate::files::operations::SimilarityOptions {
            id: None,
            text: Some(text),
            floor: None,
            limit: 5,
            tags: &[],
        }
    }

    fn files_id(id: &str) -> crate::files::operations::SimilarityOptions<'_> {
        crate::files::operations::SimilarityOptions {
            id: Some(id),
            text: None,
            floor: None,
            limit: 5,
            tags: &[],
        }
    }

    const ISOLATED_ENV: &str = "FACULTIES_WEMM_ISOLATED_TEST";

    /// Whether this process should run the body of test `name`, which sets
    /// process-wide variables (the model its query names): only in a child
    /// process running that one test, so no test running beside it in this
    /// process (17 of them clear `TRIBLESPACE_*`) can change them under it.
    /// In the ordinary run the test starts that child and requires it to
    /// pass.
    fn isolated(name: &str) -> bool {
        if std::env::var_os(ISOLATED_ENV).is_some() {
            return true;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("wemm::tests::{name}"), "--nocapture"])
            .env(ISOLATED_ENV, "1")
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{name} in its own process: {stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        false
    }

    /// Regression gate: none of the query call sites (`memory similar`,
    /// `memory context --about`, `knowledge similar`, `files similar
    /// --text`, `files similar <id>`, and the wake's and a spawn's topic
    /// tint through `score_wake`) ever loads WeMM in process. With no
    /// maintainer they wait their bound and then fail naming it, or fall
    /// back.
    #[test]
    fn query_call_sites_never_load_wemm_in_process() {
        if !isolated("query_call_sites_never_load_wemm_in_process") {
            return;
        }
        let fixture = fixture();
        let _env = fixture.env();
        let note = fixture.note();
        let fail = |what: &str, error: anyhow::Error| {
            let error = format!("{error:#}");
            assert!(
                error.contains("`faculties maintain`") && error.contains("did not answer"),
                "{what} should name the resident maintainer: {error}"
            );
        };
        forbid_in_process_load(|| {
            resident::with_wait(Duration::from_millis(200), || {
                fail(
                    "memory similar",
                    text_of(|out| fixture.memory.similar("baking bread", out)).unwrap_err(),
                );
                fail(
                    "knowledge similar",
                    fixture.knowledge.similar("ownership").unwrap_err(),
                );
                fail(
                    "files similar --text",
                    text_of(|out| fixture.files.similar(&files_text("tax receipts"), out))
                        .unwrap_err(),
                );
                fail(
                    "files similar <id>",
                    text_of(|out| fixture.files.similar(&files_id(&note), out)).unwrap_err(),
                );
                let about = crate::memory::CoverOpts {
                    about: Some("baking bread".to_owned()),
                    ..crate::memory::CoverOpts::plain(4000)
                };
                let report = fixture.memory.context(&about).unwrap();
                assert!(
                    report
                        .diagnostics
                        .iter()
                        .any(|d| d.contains("--about used BM25") && d.contains("did not answer")),
                    "memory context --about should fall back to BM25 and say why: {:?}",
                    report.diagnostics
                );
                let started = Instant::now();
                let topic = crate::orient::Orient::with_storage(fixture.storage.clone())
                    .topic("baking bread", 4000);
                assert!(started.elapsed() < Duration::from_secs(5));
                assert!(
                    topic
                        .diagnostics
                        .iter()
                        .any(|d| d.starts_with("WeMM unavailable:") && d.contains("did not answer")),
                    "Orient::topic should fall back and say why: {:?}",
                    topic.diagnostics
                );
                assert!(topic.memory_contents.is_none() && topic.knowledge_contents.is_none());
            });
        });
        // One query fact per distinct text or content, however often it was
        // asked: `memory similar`, `memory context --about` and the topic
        // tint all asked "baking bread"; the file query asked its content.
        assert_eq!(fixture.queries(), 4);
        fixture.storage.close().unwrap();
    }

    /// `files similar <id>` asks the resident maintainer for its file's
    /// content and binds nothing: the stand-in answers the content query
    /// halfway between the note's axis and the taxes file's, so both score
    /// 0.707, and the query file's own content is left out. Asked again
    /// with no maintainer, it is a cache hit that writes nothing.
    #[test]
    fn a_file_query_is_answered_by_the_resident_and_binds_nothing() {
        if !isolated("a_file_query_is_answered_by_the_resident_and_binds_nothing") {
            return;
        }
        let fixture = fixture();
        let _env = fixture.env();
        let note = fixture.note();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let maintainer = {
            let (storage, stop) = (fixture.storage.clone(), stop.clone());
            std::thread::spawn(move || {
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    serve_once(&storage);
                    std::thread::sleep(Duration::from_millis(10));
                }
            })
        };
        let ask = || text_of(|out| fixture.files.similar(&files_id(&note), out));
        let first =
            forbid_in_process_load(|| resident::with_wait(Duration::from_secs(20), ask)).unwrap();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        maintainer.join().unwrap();
        assert!(first.contains("Similar to note.txt"), "{first}");
        assert!(first.contains("0.707  taxes.txt"), "{first}");
        assert!(
            !first.contains("  note.txt"),
            "the query's own content is left out: {first}"
        );
        assert_eq!(fixture.queries(), 1, "one content query");

        let before = fixture.pile_len();
        let again = forbid_in_process_load(|| resident::with_wait(Duration::ZERO, ask)).unwrap();
        assert_eq!(again, first);
        assert_eq!(
            fixture.pile_len(),
            before,
            "an answered query writes nothing"
        );
        fixture.storage.close().unwrap();
    }

    #[test]
    fn files_similar_treats_zero_limit_as_unlimited_and_reports_truncation() {
        if !isolated("files_similar_treats_zero_limit_as_unlimited_and_reports_truncation") {
            return;
        }
        let fixture = fixture();
        let _env = fixture.env();
        // Add a second holder of the exact TAXES content: two file entities
        // holding one content count as ONE hit, never two.
        fixture
            .files
            .add_bytes(
                anybytes::Bytes::from_source(TAXES.to_vec()),
                "taxes-copy.txt",
                "text/plain",
                &[],
            )
            .unwrap();
        let note = fixture.note();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let maintainer = {
            let (storage, stop) = (fixture.storage.clone(), stop.clone());
            std::thread::spawn(move || {
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    serve_once(&storage);
                    std::thread::sleep(Duration::from_millis(10));
                }
            })
        };
        // Query by note.txt: excludes own content, leaving 1 distinct hit
        // (TAXES, held by 2 files). limit=1 is an exact fit -> NO footer.
        let id_one = forbid_in_process_load(|| {
            resident::with_wait(Duration::from_secs(20), || {
                text_of(|out| {
                    fixture.files.similar(
                        &crate::files::operations::SimilarityOptions {
                            id: Some(&note),
                            text: None,
                            floor: None,
                            limit: 1,
                            tags: &[],
                        },
                        out,
                    )
                })
            })
        })
        .unwrap();
        assert!(id_one.contains("(+1 more holding it)"), "{id_one}");
        assert!(
            !id_one.contains("(showing "),
            "two holders of one content are one hit, so limit=1 must not warn: {id_one}"
        );

        // Add a third distinct indexed content, plus one unindexed content
        // (so scores.partial_note("Files") is active alongside truncation).
        fixture
            .files
            .add_bytes(
                anybytes::Bytes::from_source(b"extra invoice content".to_vec()),
                "invoice.txt",
                "text/plain",
                &[],
            )
            .unwrap();
        seed_synthetic_wemm_indexes(&fixture.storage, fixture.identity);
        fixture
            .files
            .add_bytes(
                anybytes::Bytes::from_source(b"unindexed pending content".to_vec()),
                "pending.txt",
                "text/plain",
                &[],
            )
            .unwrap();

        // Query by text: 3 distinct indexed contents (TAXES, NOTE, invoice).
        let text_one = forbid_in_process_load(|| {
            resident::with_wait(Duration::from_secs(20), || {
                text_of(|out| {
                    fixture.files.similar(
                        &crate::files::operations::SimilarityOptions {
                            id: None,
                            text: Some("tax receipts"),
                            floor: None,
                            limit: 1,
                            tags: &[],
                        },
                        out,
                    )
                })
            })
        })
        .unwrap();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        maintainer.join().unwrap();

        assert!(
            text_one.contains("(showing 1 of 3 similar hit(s); pass a larger limit or limit=0 for all)"),
            "{text_one}"
        );
        assert!(
            text_one.contains("(partial: 1 Files commit(s) have no WeMM rows yet"),
            "partial-index note must stay visible beside truncation footer: {text_one}"
        );

        // Cached query with limit=3 (exact fit) and limit=0 (unlimited): both
        // return all 3 hits with no truncation footer.
        for lim in [3usize, 0usize] {
            let full = forbid_in_process_load(|| {
                resident::with_wait(Duration::ZERO, || {
                    text_of(|out| {
                        fixture.files.similar(
                            &crate::files::operations::SimilarityOptions {
                                id: None,
                                text: Some("tax receipts"),
                                floor: None,
                                limit: lim,
                                tags: &[],
                            },
                            out,
                        )
                    })
                })
            })
            .unwrap();
            assert!(!full.contains("(showing "), "limit={lim}: {full}");
            let hit_lines = full
                .lines()
                .filter(|line| line.starts_with("  "))
                .count();
            assert_eq!(hit_lines, 3, "limit={lim}: {full}");
        }

        // Unmatched tag filter with limit=0 still prints no-match cleanly.
        let none = forbid_in_process_load(|| {
            resident::with_wait(Duration::ZERO, || {
                text_of(|out| {
                    fixture.files.similar(
                        &crate::files::operations::SimilarityOptions {
                            id: None,
                            text: Some("tax receipts"),
                            floor: Some(1.0),
                            limit: 0,
                            tags: &["nonexistent-tag".to_owned()],
                        },
                        out,
                    )
                })
            })
        })
        .unwrap();
        assert!(none.contains("no files similar to"), "{none}");
        assert!(!none.contains("(showing "), "{none}");
        fixture.storage.close().unwrap();
    }

    #[test]
    fn memory_and_knowledge_similar_report_truncation_and_treat_zero_limit_as_unlimited() {
        if !isolated(
            "memory_and_knowledge_similar_report_truncation_and_treat_zero_limit_as_unlimited",
        ) {
            return;
        }
        let fixture = fixture();
        let _env = fixture.env();

        // Fixture starts with 2 indexed Memory chunks (SOURDOUGH, BICYCLE) and
        // 1 indexed Knowledge entry (Borrowing). Add a third indexed Memory
        // chunk carrying BOTH prose AND an image (two WeMM scoring routes to
        // one chunk -> still counts as 1 ranked memory, even though emit_image
        // produces a second MCP Part::Image), plus 2 indexed Knowledge entries
        // and 1 archived Knowledge entry (excluded from the denominator).
        let span3 = crate::memory::operations::parse_time_range("2026-01-02T08:00:00..2026-01-02T09:00:00").unwrap();
        // Valid 1x1 RGBA PNG (CRC32-verified).
        const TINY_PNG: &[u8] = &[
            0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0xf8, 0xcf, 0xc0, 0xf0, 0x1f, 0x00, 0x05, 0x00, 0x01, 0xff, 0x89, 0x99, 0x3d, 0x1d, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
        ];
        fixture
            .memory
            .create_by_with_image(
                "Third indexed memory about sourdough crust",
                Some(span3),
                &[],
                None,
                Some(TINY_PNG),
            )
            .unwrap();
        fixture
            .knowledge
            .create("Ownership Rules", "Rust ownership and lifetimes", &[], false)
            .unwrap();
        fixture
            .knowledge
            .create("Alias Hygiene", "Borrowing aliases stay disjoint", &[], false)
            .unwrap();
        let archived_id = fixture
            .knowledge
            .create("Archived Note", "Archived borrowing note", &[], false)
            .unwrap();
        seed_synthetic_wemm_indexes(&fixture.storage, fixture.identity);
        fixture
            .knowledge
            .archive(&format!("{archived_id:x}"))
            .unwrap();

        // Add one unindexed Memory chunk and one unindexed Knowledge entry so
        // partial-index notices stay active beside truncation footers.
        let span4 = crate::memory::operations::parse_time_range("2026-01-03T08:00:00..2026-01-03T09:00:00").unwrap();
        fixture
            .memory
            .create("Pending unindexed memory", Some(span4), &[])
            .unwrap();
        fixture
            .knowledge
            .create(
                "Pending Unindexed",
                "Pending unindexed knowledge body",
                &[],
                false,
            )
            .unwrap();

        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let maintainer = {
            let (storage, stop) = (fixture.storage.clone(), stop.clone());
            std::thread::spawn(move || {
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    serve_once(&storage);
                    std::thread::sleep(Duration::from_millis(10));
                }
            })
        };

        let mem_one = forbid_in_process_load(|| {
            resident::with_wait(Duration::from_secs(20), || {
                text_of(|out| fixture.memory.similar_limited("baking bread", 1, out))
            })
        })
        .unwrap();
        let know_one = forbid_in_process_load(|| {
            resident::with_wait(Duration::from_secs(20), || {
                fixture.knowledge.similar_limited("ownership", 1)
            })
        })
        .unwrap()
        .value;

        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        maintainer.join().unwrap();

        assert!(
            mem_one.contains(
                "(showing top 1 of 3 similar memories; pass a larger limit or limit=0 for all)"
            ),
            "{mem_one}"
        );
        assert!(
            mem_one.contains("(partial: 1 Memory commit(s) have no WeMM rows yet"),
            "partial-index note must stay visible beside truncation footer: {mem_one}"
        );

        assert!(
            know_one.contains(
                "(showing top 1 of 3 similar revisions; pass a larger limit or limit=0 for all)"
            ),
            "{know_one}"
        );
        assert!(
            know_one.contains("(partial: "),
            "partial-index note must stay visible beside truncation footer: {know_one}"
        );

        // Cached queries with exact fit (`limit=3`) and unlimited (`limit=0`):
        // all 3 hits, no truncation footer, partial note preserved, and the
        // image-bearing chunk emits its image part while counting as 1 memory.
        for lim in [3usize, 0usize] {
            let mut image_parts = 0usize;
            let mut mem_full = String::new();
            forbid_in_process_load(|| {
                resident::with_wait(Duration::ZERO, || {
                    fixture.memory.similar_limited(
                        "baking bread",
                        lim,
                        &mut crate::out::Out::new(&mut |part| {
                            match part {
                                crate::out::Part::Text { text: line } => {
                                    mem_full.push_str(&line);
                                    mem_full.push('\n');
                                }
                                crate::out::Part::Image { .. } => image_parts += 1,
                                _ => {}
                            }
                            Ok(())
                        }),
                    )
                })
            })
            .unwrap();
            assert!(!mem_full.contains("(showing "), "mem limit={lim}: {mem_full}");
            assert!(
                mem_full.contains("(partial: 1 Memory commit(s) have no WeMM rows yet"),
                "mem limit={lim}: {mem_full}"
            );
            assert_eq!(image_parts, 1, "mem limit={lim}: expected 1 image part");
            let mem_hits = mem_full
                .lines()
                .filter(|line| line.starts_with("        "))
                .count();
            assert_eq!(mem_hits, 3, "mem limit={lim}: {mem_full}");

            let know_full = forbid_in_process_load(|| {
                resident::with_wait(Duration::ZERO, || {
                    fixture.knowledge.similar_limited("ownership", lim)
                })
            })
            .unwrap()
            .value;
            assert!(
                !know_full.contains("(showing "),
                "know limit={lim}: {know_full}"
            );
            assert!(know_full.contains("(partial: "), "know limit={lim}: {know_full}");
            let know_hits = know_full
                .lines()
                .filter(|line| !line.starts_with("(partial:") && !line.trim().is_empty())
                .count();
            assert_eq!(know_hits, 3, "know limit={lim}: {know_full}");
        }
        fixture.storage.close().unwrap();
    }

    /// `mail similar --text` finds a mail by meaning, sharing no word with
    /// the query, through the resident maintainer and binding nothing: the
    /// stand-in embeds "where is my package" on the axis of the parcel
    /// mail's subject, so that mail ranks first at cosine 1 over its subject
    /// and body. The query's own process loads no model.
    #[test]
    fn a_mail_is_found_by_meaning_through_the_resident() {
        if !isolated("a_mail_is_found_by_meaning_through_the_resident") {
            return;
        }
        let fixture = fixture();
        let _env = fixture.env();
        let mail = crate::mail::Mail::with_storage(fixture.storage.clone());
        let message = |id: &str, subject: &str, body: &str| {
            format!(
                "From: Sender <sender@example.test>\r\nTo: me@example.test\r\nMessage-ID: <{id}>\r\nSubject: {subject}\r\nContent-Type: text/plain\r\n\r\n{body}"
            )
            .into_bytes()
        };
        let parcel = mail
            .observe_synthetic(
                1,
                &message("parcel@example.test", PARCEL_SUBJECT, PARCEL_BODY),
            )
            .unwrap();
        mail.observe_synthetic(
            2,
            &message(
                "lunch@example.test",
                "Lunch on Friday",
                "Shall we meet at noon?",
            ),
        )
        .unwrap();
        for other in [&b"Lunch on Friday"[..], b"Shall we meet at noon?"] {
            assert_ne!(axis(PARCEL_SUBJECT.as_bytes()), axis(other));
        }
        seed_synthetic_wemm(
            &fixture.storage,
            fixture.identity,
            vec![(
                crate::schemas::mail::DEFAULT_SCOPE_ID,
                crate::mail::index::text_attributes().to_vec(),
            )],
        );
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let maintainer = {
            let (storage, stop) = (fixture.storage.clone(), stop.clone());
            std::thread::spawn(move || {
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    serve_once(&storage);
                    std::thread::sleep(Duration::from_millis(10));
                }
            })
        };
        let found = forbid_in_process_load(|| {
            resident::with_wait(Duration::from_secs(20), || {
                mail.similar("where is my package", 5)
            })
        })
        .unwrap();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        maintainer.join().unwrap();
        assert!(found.notes.is_empty(), "{:?}", found.notes);
        assert_eq!(found.value[0].message, format!("{parcel:x}"));
        assert_eq!(found.value[0].subject, PARCEL_SUBJECT);
        assert!(
            (found.value[0].score.unwrap() - 1.0).abs() < 0.01,
            "{:?}",
            found.value
        );
        assert!(
            found.value[1..].iter().all(|hit| hit.score.unwrap() < 0.5),
            "{:?}",
            found.value
        );
        // Add an unindexed third mail so partial-index notes coexist with truncation.
        // Parcel has both subject & body indexed and must still count as 1 projection (total = 2).
        mail.observe_synthetic(
            3,
            &message("pending@example.test", "Pending unindexed", "Not yet embedded."),
        )
        .unwrap();
        let capped = forbid_in_process_load(|| {
            resident::with_wait(Duration::ZERO, || mail.similar("where is my package", 1))
        })
        .unwrap();
        assert_eq!(capped.value.len(), 1);
        assert!(
            capped.notes.iter().any(|n| n
                == "showing top 1 of 2 similar mail projection(s); pass a larger limit or limit=0 for all"),
            "{:?}",
            capped.notes
        );
        assert!(
            capped.notes.iter().any(|n| n.starts_with("(partial: 1 Mail commit(s)")),
            "{:?}",
            capped.notes
        );
        for lim in [2usize, 0usize] {
            let full = forbid_in_process_load(|| {
                resident::with_wait(Duration::ZERO, || mail.similar("where is my package", lim))
            })
            .unwrap();
            assert_eq!(full.value.len(), 2, "limit={lim}");
            assert!(
                !full.notes.iter().any(|n| n.contains("showing top ")),
                "limit={lim}: {:?}",
                full.notes
            );
            assert!(
                full.notes.iter().any(|n| n.starts_with("(partial: 1 Mail commit(s)")),
                "limit={lim}: {:?}",
                full.notes
            );
        }
        fixture.storage.close().unwrap();
    }

    /// `teams similar --text` finds a live Teams message by meaning, sharing
    /// no word with the query, through the resident maintainer and binding
    /// nothing.
    #[test]
    fn teams_similar_ranks_live_messages_by_meaning_without_loading_a_model() {
        if !isolated("teams_similar_ranks_live_messages_by_meaning_without_loading_a_model") {
            return;
        }
        use crate::teams::{
            coverage_fragment, observation_fragment, source_fragment, MessageObservationInput,
            Teams,
        };
        use triblespace::prelude::inlineencodings::NsTAIInterval;
        use triblespace::prelude::TryToInline;

        let fixture = fixture();
        let _env = fixture.env();
        let tenant = "tenant.example";
        let source = source_fragment(tenant).root().unwrap();
        let point = |secs: f64| -> Inline<NsTAIInterval> {
            let ep = hifitime::Epoch::from_unix_seconds(1_700_000_000.0 + secs);
            (ep, ep).try_to_inline().unwrap()
        };
        let (mut frag, obs1) = observation_fragment(
            tenant,
            source,
            MessageObservationInput {
                chat_id: "chat-ops".to_owned(),
                message_id: "msg-ship".to_owned(),
                raw: std::collections::BTreeSet::from(["{\"id\":\"msg-ship\"}".to_owned()]),
                author_user_id: None,
                author_name: Some("Alice".to_owned()),
                content: Some(TEAMS_SHIP_BODY.to_owned()),
                created_at: Some(point(1.0)),
                modified_at: point(1.0),
                deleted_at: None,
                etag: "e1".to_owned(),
                attachments: Vec::new(),
            },
        )
        .unwrap();
        let (frag2, obs2) = observation_fragment(
            tenant,
            source,
            MessageObservationInput {
                chat_id: "chat-ops".to_owned(),
                message_id: "msg-lunch".to_owned(),
                raw: std::collections::BTreeSet::from(["{\"id\":\"msg-lunch\"}".to_owned()]),
                author_user_id: None,
                author_name: Some("Bob".to_owned()),
                content: Some("Shall we meet for coffee at noon?".to_owned()),
                created_at: Some(point(2.0)),
                modified_at: point(2.0),
                deleted_at: None,
                etag: "e2".to_owned(),
                attachments: Vec::new(),
            },
        )
        .unwrap();
        frag += frag2;
        frag += coverage_fragment(
            source,
            1,
            [],
            "https://graph.example/delta-1",
            "https://graph.example/delta-1",
            "delta",
            [obs1, obs2],
        )
        .unwrap();
        fixture
            .storage
            .with_store(|store, signer, runtime| {
                let col = fixture.storage.open_collection_write(
                    store,
                    crate::schemas::teams::DEFAULT_SCOPE_ID,
                    signer.verifying_key(),
                    runtime,
                )?;
                store.commit(col, signer, frag)?;
                runtime.block_on(crate::storage::ensure_downstream(store, col, signer))?;
                Ok::<_, anyhow::Error>(())
            })
            .unwrap();
        assert_ne!(
            axis(TEAMS_SHIP_BODY.as_bytes()),
            axis(b"Shall we meet for coffee at noon?")
        );
        seed_synthetic_wemm(
            &fixture.storage,
            fixture.identity,
            vec![(
                crate::schemas::teams::DEFAULT_SCOPE_ID,
                crate::teams::index::text_attributes().to_vec(),
            )],
        );
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let maintainer = {
            let (storage, stop) = (fixture.storage.clone(), stop.clone());
            std::thread::spawn(move || {
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    serve_once(&storage);
                    std::thread::sleep(Duration::from_millis(10));
                }
            })
        };
        let teams = Teams::with_storage(fixture.storage.clone());
        let found = forbid_in_process_load(|| {
            resident::with_wait(Duration::from_secs(20), || {
                teams.similar("did the delivery leave", 5)
            })
        })
        .unwrap();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        maintainer.join().unwrap();
        assert!(found.notes.is_empty(), "{:?}", found.notes);
        assert_eq!(found.value[0].message, "msg-ship");
        assert!(
            (found.value[0].score.unwrap() - 1.0).abs() < 0.01,
            "{:?}",
            found.value
        );
        assert!(
            found.value[1..].iter().all(|hit| hit.score.unwrap() < 0.5),
            "{:?}",
            found.value
        );
        // Add an indexed message in a second tenant (`other.example`) so we can
        // verify tenant-scoped exact-fit prints no footer even when the collection-wide
        // index holds more scored entries, plus an unindexed commit for partial_note.
        let other_tenant = "other.example";
        let other_src_frag = source_fragment(other_tenant);
        let other_source = other_src_frag.root().unwrap();
        let (other_obs_frag, other_obs) = observation_fragment(
            other_tenant,
            other_source,
            MessageObservationInput {
                chat_id: "chat-other".to_owned(),
                message_id: "msg-other".to_owned(),
                raw: std::collections::BTreeSet::from(["{\"id\":\"msg-other\"}".to_owned()]),
                author_user_id: None,
                author_name: Some("Dana".to_owned()),
                content: Some("Second tenant courier update".to_owned()),
                created_at: Some(point(2.5)),
                modified_at: point(2.5),
                deleted_at: None,
                etag: "e-other".to_owned(),
                attachments: Vec::new(),
            },
        )
        .unwrap();
        let mut other_frag = other_src_frag;
        other_frag += other_obs_frag;
        other_frag += coverage_fragment(
            other_source,
            1,
            [],
            "https://graph.example/other-delta-1",
            "https://graph.example/other-delta-1",
            "delta",
            [other_obs],
        )
        .unwrap();
        fixture
            .storage
            .with_store(|store, signer, runtime| {
                let col = fixture.storage.open_collection_write(
                    store,
                    crate::schemas::teams::DEFAULT_SCOPE_ID,
                    signer.verifying_key(),
                    runtime,
                )?;
                store.commit(col, signer, other_frag)?;
                runtime.block_on(crate::storage::ensure_downstream(store, col, signer))?;
                Ok::<_, anyhow::Error>(())
            })
            .unwrap();
        seed_synthetic_wemm(
            &fixture.storage,
            fixture.identity,
            vec![(
                crate::schemas::teams::DEFAULT_SCOPE_ID,
                crate::teams::index::text_attributes().to_vec(),
            )],
        );

        let (frag3, obs3) = observation_fragment(
            tenant,
            source,
            MessageObservationInput {
                chat_id: "chat-ops".to_owned(),
                message_id: "msg-pending".to_owned(),
                raw: std::collections::BTreeSet::from(["{\"id\":\"msg-pending\"}".to_owned()]),
                author_user_id: None,
                author_name: Some("Carol".to_owned()),
                content: Some("Pending unindexed Teams message".to_owned()),
                created_at: Some(point(3.0)),
                modified_at: point(3.0),
                deleted_at: None,
                etag: "e3".to_owned(),
                attachments: Vec::new(),
            },
        )
        .unwrap();
        let mut pending_frag = frag3;
        pending_frag += coverage_fragment(
            source,
            2,
            [],
            "https://graph.example/delta-2",
            "https://graph.example/delta-2",
            "delta",
            [obs3],
        )
        .unwrap();
        fixture
            .storage
            .with_store(|store, signer, runtime| {
                let col = fixture.storage.open_collection_write(
                    store,
                    crate::schemas::teams::DEFAULT_SCOPE_ID,
                    signer.verifying_key(),
                    runtime,
                )?;
                store.commit(col, signer, pending_frag)?;
                runtime.block_on(crate::storage::ensure_downstream(store, col, signer))?;
                Ok::<_, anyhow::Error>(())
            })
            .unwrap();

        // Unfiltered across both tenants: 3 indexed versions.
        let capped = forbid_in_process_load(|| {
            resident::with_wait(Duration::ZERO, || teams.similar("did the delivery leave", 1))
        })
        .unwrap();
        assert_eq!(capped.value.len(), 1);
        assert!(
            capped.notes.iter().any(|n| n
                == "showing top 1 of 3 similar Teams message version(s); pass a larger limit or limit=0 for all"),
            "{:?}",
            capped.notes
        );
        assert!(
            capped.notes.iter().any(|n| n.starts_with("(partial: 1 Teams commit(s)")),
            "{:?}",
            capped.notes
        );

        // Tenant-filtered `tenant.example`: 2 indexed versions -> limit=1 warns 1 of 2.
        let t1_teams = Teams::with_storage(fixture.storage.clone())
            .with_tenant(Some(tenant.to_owned()));
        let t1_one = forbid_in_process_load(|| {
            resident::with_wait(Duration::ZERO, || {
                t1_teams.similar("did the delivery leave", 1)
            })
        })
        .unwrap();
        assert_eq!(t1_one.value.len(), 1);
        assert!(
            t1_one.notes.iter().any(|n| n
                == "showing top 1 of 2 similar Teams message version(s); pass a larger limit or limit=0 for all"),
            "{:?}",
            t1_one.notes
        );

        // Tenant-filtered `other.example`: 1 indexed version -> limit=1 is an exact fit
        // (NO truncation footer even though the collection-wide index holds 3 entries).
        let t2_teams = Teams::with_storage(fixture.storage.clone())
            .with_tenant(Some(other_tenant.to_owned()));
        let t2_exact = forbid_in_process_load(|| {
            resident::with_wait(Duration::ZERO, || {
                t2_teams.similar("did the delivery leave", 1)
            })
        })
        .unwrap();
        assert_eq!(t2_exact.value.len(), 1);
        assert_eq!(t2_exact.value[0].message, "msg-other");
        assert!(
            !t2_exact.notes.iter().any(|n| n.contains("showing top ")),
            "{:?}",
            t2_exact.notes
        );

        for lim in [3usize, 0usize] {
            let full = forbid_in_process_load(|| {
                resident::with_wait(Duration::ZERO, || {
                    teams.similar("did the delivery leave", lim)
                })
            })
            .unwrap();
            assert_eq!(full.value.len(), 3, "limit={lim}");
            assert!(
                !full.notes.iter().any(|n| n.contains("showing top ")),
                "limit={lim}: {:?}",
                full.notes
            );
            assert!(
                full.notes.iter().any(|n| n.starts_with("(partial: 1 Teams commit(s)")),
                "limit={lim}: {:?}",
                full.notes
            );
        }
        fixture.storage.close().unwrap();
    }

    /// `discord similar --text` finds a live Discord message by meaning,
    /// excluding superseded pre-edit bodies, through the resident maintainer
    /// without loading a model in this process.
    #[test]
    fn discord_similar_ranks_live_messages_by_meaning_without_loading_a_model() {
        if !isolated("discord_similar_ranks_live_messages_by_meaning_without_loading_a_model") {
            return;
        }
        use crate::discord::{channel_fragment, message_anchor_fragment, user_fragment, Discord};
        use crate::schemas::archive::archive;
        use crate::schemas::discord::discord as schema;
        use triblespace::core::metadata;
        use triblespace::prelude::inlineencodings::NsTAIInterval;
        use triblespace::prelude::TryToInline;

        let fixture = fixture();
        let _env = fixture.env();
        let point = |secs: f64| -> Inline<NsTAIInterval> {
            let ep = hifitime::Epoch::from_unix_seconds(1_700_000_000.0 + secs);
            (ep, ep).try_to_inline().unwrap()
        };
        let make = |msg: &str, body: &str, created: f64, edited: Option<f64>| {
            let mut f = message_anchor_fragment(msg).unwrap();
            let anchor = f.root().unwrap();
            let ch = channel_fragment("100000000000000010").unwrap();
            let ch_id = ch.root().unwrap();
            f += ch;
            let u = user_fragment("100000000000000001").unwrap();
            let u_id = u.root().unwrap();
            f += u;
            f += entity! { _ @
                metadata::tag: schema::kind_user_profile,
                schema::user: u_id,
                archive::author_name: "Alice".to_owned(),
            };
            f += entity! { _ @
                metadata::tag: archive::kind_message,
                schema::message: anchor,
                schema::channel: ch_id,
                archive::author: u_id,
                archive::content: body.to_owned(),
                metadata::created_at: point(created),
                archive::edited_at?: edited.map(point),
            };
            f
        };

        let mut frag = make("300000000000000001", DISCORD_SHIP_BODY, 1.0, None);
        // Superseded pre-edit body that shares the target text must NOT match after edit.
        frag += make("300000000000000002", DISCORD_SHIP_BODY, 2.0, None);
        frag += make(
            "300000000000000002",
            "Shall we meet for lunch on Friday?",
            2.0,
            Some(9.0),
        );
        fixture
            .storage
            .with_store(|store, signer, runtime| {
                let col = fixture.storage.open_collection_write(
                    store,
                    crate::schemas::discord::DEFAULT_SCOPE_ID,
                    signer.verifying_key(),
                    runtime,
                )?;
                store.commit(col, signer, frag)?;
                runtime.block_on(crate::storage::ensure_downstream(store, col, signer))?;
                Ok::<_, anyhow::Error>(())
            })
            .unwrap();
        assert_ne!(
            axis(DISCORD_SHIP_BODY.as_bytes()),
            axis(b"Shall we meet for lunch on Friday?")
        );
        seed_synthetic_wemm(
            &fixture.storage,
            fixture.identity,
            vec![(
                crate::schemas::discord::DEFAULT_SCOPE_ID,
                crate::discord::index::text_attributes().to_vec(),
            )],
        );
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let maintainer = {
            let (storage, stop) = (fixture.storage.clone(), stop.clone());
            std::thread::spawn(move || {
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    serve_once(&storage);
                    std::thread::sleep(Duration::from_millis(10));
                }
            })
        };
        let discord = Discord::with_storage(fixture.storage.clone());
        let found = forbid_in_process_load(|| {
            resident::with_wait(Duration::from_secs(20), || {
                discord.similar(None, "did the courier arrive", 5)
            })
        })
        .unwrap();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        maintainer.join().unwrap();
        assert!(found.notes.is_empty(), "{:?}", found.notes);
        assert_eq!(found.value[0].message, "300000000000000001");
        assert!(
            (found.value[0].score.unwrap() - 1.0).abs() < 0.01,
            "{:?}",
            found.value
        );
        assert!(
            found.value[1..].iter().all(|hit| hit.score.unwrap() < 0.5),
            "{:?}",
            found.value
        );
        // Add an indexed message in a second channel (100000000000000020) and an
        // unindexed message in the first channel so we test global (3), per-channel
        // (2 and 1), limit=0 unlimited, and partial-index preservation side-by-side.
        let make_in = |ch_raw: &str, msg: &str, body: &str, created: f64| {
            let mut f = message_anchor_fragment(msg).unwrap();
            let anchor = f.root().unwrap();
            let ch = channel_fragment(ch_raw).unwrap();
            let ch_id = ch.root().unwrap();
            f += ch;
            let u = user_fragment("100000000000000001").unwrap();
            let u_id = u.root().unwrap();
            f += u;
            f += entity! { _ @
                metadata::tag: archive::kind_message,
                schema::message: anchor,
                schema::channel: ch_id,
                archive::author: u_id,
                archive::content: body.to_owned(),
                metadata::created_at: point(created),
            };
            f
        };
        let ch2_frag = make_in(
            "100000000000000020",
            "300000000000000003",
            "Second channel delivery note",
            3.0,
        );
        fixture
            .storage
            .with_store(|store, signer, runtime| {
                let col = fixture.storage.open_collection_write(
                    store,
                    crate::schemas::discord::DEFAULT_SCOPE_ID,
                    signer.verifying_key(),
                    runtime,
                )?;
                store.commit(col, signer, ch2_frag)?;
                runtime.block_on(crate::storage::ensure_downstream(store, col, signer))?;
                Ok::<_, anyhow::Error>(())
            })
            .unwrap();
        seed_synthetic_wemm(
            &fixture.storage,
            fixture.identity,
            vec![(
                crate::schemas::discord::DEFAULT_SCOPE_ID,
                crate::discord::index::text_attributes().to_vec(),
            )],
        );
        let unindexed_frag = make_in(
            "100000000000000010",
            "300000000000000004",
            "Pending unindexed Discord message",
            4.0,
        );
        fixture
            .storage
            .with_store(|store, signer, runtime| {
                let col = fixture.storage.open_collection_write(
                    store,
                    crate::schemas::discord::DEFAULT_SCOPE_ID,
                    signer.verifying_key(),
                    runtime,
                )?;
                store.commit(col, signer, unindexed_frag)?;
                runtime.block_on(crate::storage::ensure_downstream(store, col, signer))?;
                Ok::<_, anyhow::Error>(())
            })
            .unwrap();

        let global_one = forbid_in_process_load(|| {
            resident::with_wait(Duration::ZERO, || {
                discord.similar(None, "did the courier arrive", 1)
            })
        })
        .unwrap();
        assert_eq!(global_one.value.len(), 1);
        assert!(
            global_one.notes.iter().any(|n| n
                == "showing top 1 of 3 similar Discord message version(s); pass a larger limit or limit=0 for all"),
            "{:?}",
            global_one.notes
        );
        assert!(
            global_one.notes.iter().any(|n| n.starts_with("(partial: 1 Discord commit(s)")),
            "{:?}",
            global_one.notes
        );

        let ch1_one = forbid_in_process_load(|| {
            resident::with_wait(Duration::ZERO, || {
                discord.similar(Some("100000000000000010"), "did the courier arrive", 1)
            })
        })
        .unwrap();
        assert_eq!(ch1_one.value.len(), 1);
        assert!(
            ch1_one.notes.iter().any(|n| n
                == "showing top 1 of 2 similar Discord message version(s); pass a larger limit or limit=0 for all"),
            "{:?}",
            ch1_one.notes
        );

        let ch2_exact = forbid_in_process_load(|| {
            resident::with_wait(Duration::ZERO, || {
                discord.similar(Some("100000000000000020"), "did the courier arrive", 1)
            })
        })
        .unwrap();
        assert_eq!(ch2_exact.value.len(), 1);
        assert!(
            !ch2_exact.notes.iter().any(|n| n.contains("showing top ")),
            "{:?}",
            ch2_exact.notes
        );

        for lim in [3usize, 0usize] {
            let full = forbid_in_process_load(|| {
                resident::with_wait(Duration::ZERO, || {
                    discord.similar(None, "did the courier arrive", lim)
                })
            })
            .unwrap();
            assert_eq!(full.value.len(), 3, "limit={lim}");
            assert!(
                !full.notes.iter().any(|n| n.contains("showing top ")),
                "limit={lim}: {:?}",
                full.notes
            );
            assert!(
                full.notes.iter().any(|n| n.starts_with("(partial: 1 Discord commit(s)")),
                "limit={lim}: {:?}",
                full.notes
            );
        }
        fixture.storage.close().unwrap();
    }

    /// With the maintainer answering, every text call site gets the
    /// resident's embedding and ranks by it, binding nothing; asked again
    /// with no maintainer at all, each is a cache hit that writes nothing.
    #[test]
    fn a_resident_answer_serves_every_text_call_site_and_is_cached() {
        if !isolated("a_resident_answer_serves_every_text_call_site_and_is_cached") {
            return;
        }
        let fixture = fixture();
        let _env = fixture.env();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let maintainer = {
            let (storage, stop) = (fixture.storage.clone(), stop.clone());
            std::thread::spawn(move || {
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    serve_once(&storage);
                    std::thread::sleep(Duration::from_millis(10));
                }
            })
        };
        let ask = || {
            let memory = text_of(|out| fixture.memory.similar("baking bread", out)).unwrap();
            assert!(
                memory
                    .find("Sourdough")
                    .zip(memory.find("bicycle"))
                    .is_some_and(|(first, second)| first < second),
                "memory similar ranks by the resident's embedding: {memory}"
            );
            let knowledge = fixture.knowledge.similar("ownership").unwrap();
            assert!(
                format!("{knowledge:?}").contains("Borrowing"),
                "{knowledge:?}"
            );
            let files =
                text_of(|out| fixture.files.similar(&files_text("tax receipts"), out)).unwrap();
            assert!(files.contains("taxes.txt"), "{files}");
            let about = crate::memory::CoverOpts {
                about: Some("baking bread".to_owned()),
                ..crate::memory::CoverOpts::plain(4000)
            };
            let report = fixture.memory.context(&about).unwrap();
            assert!(
                !report.diagnostics.iter().any(|d| d.contains("WeMM")),
                "{:?}",
                report.diagnostics
            );
            assert!(report.text.contains("Sourdough") && !report.text.contains("bicycle"));
            let topic = crate::orient::Orient::with_storage(fixture.storage.clone())
                .topic("baking bread", 4000);
            assert!(
                topic.memory_contents.is_some() && topic.knowledge_contents.is_some(),
                "{:?}",
                topic.diagnostics
            );
            assert!(
                topic
                    .diagnostics
                    .iter()
                    .any(|d| d.contains("resident maintainer")),
                "{:?}",
                topic.diagnostics
            );
        };
        forbid_in_process_load(|| resident::with_wait(Duration::from_secs(20), ask));
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        maintainer.join().unwrap();
        assert_eq!(fixture.queries(), 3);

        let before = fixture.pile_len();
        forbid_in_process_load(|| resident::with_wait(Duration::ZERO, ask));
        assert_eq!(
            fixture.pile_len(),
            before,
            "a query already answered writes nothing"
        );
        fixture.storage.close().unwrap();
    }

    /// A text the model refuses is answered with the refusal, once: the
    /// asker reads it as an error, and it is never embedded again.
    #[test]
    fn a_refusal_is_an_answer_and_is_not_asked_again() {
        let fixture = fixture();
        let asked = |wait| {
            resident::with_wait(wait, || {
                resident::text_embedding(
                    &fixture.storage,
                    fixture.identity,
                    "too long for the model",
                    resident::SIMILAR_WAIT,
                )
            })
        };
        assert!(asked(Duration::ZERO).is_err());
        assert_eq!(serve_once(&fixture.storage), 1);
        assert_eq!(serve_once(&fixture.storage), 0);
        let error = format!("{:#}", asked(Duration::ZERO).unwrap_err());
        assert!(error.contains("token limit"), "{error}");
        assert_eq!(fixture.queries(), 1);
        fixture.storage.close().unwrap();
    }

    /// The query collection's stored Rank9 index, as `serve` and `lookup`
    /// read it: the answers' handles found through the index alone.
    fn answers_through_index(fixture: &Fixture) -> usize {
        fixture
            .storage
            .with_store(|store, signer, runtime| {
                let collection = store.collection(
                    resident::COLLECTION_NAME,
                    crate::collection_names::private_policy(signer.verifying_key()),
                )?;
                let reader =
                    crate::storage::AcquiringReader::new(store.snapshot()?, runtime.clone());
                let facts = crate::storage::acquire_attached_facts(&crate::storage::stored_facts(
                    &reader, collection,
                )?)?;
                Ok(find!(
                    query: Id,
                    pattern!(&facts, [{ _?answer @ crate::schemas::wemm_query::answers: ?query }])
                )
                .count())
            })
            .unwrap()
    }

    /// Asking and answering keep the query collection's Rank9 index current
    /// (each writer's `ensure_downstream`), so an answer is found through
    /// the index, before and after the maintainer's carry; and a serve or
    /// a cached lookup with nothing new to do writes nothing.
    #[test]
    fn the_query_exchange_is_read_through_its_stored_index() {
        let fixture = fixture();
        let ask = || {
            resident::with_wait(Duration::ZERO, || {
                resident::text_embedding(
                    &fixture.storage,
                    fixture.identity,
                    "through the index",
                    resident::SIMILAR_WAIT,
                )
            })
        };
        assert!(ask().is_err(), "nothing answers yet");
        assert_eq!(serve_once(&fixture.storage), 1);
        assert_eq!(answers_through_index(&fixture), 1);

        let before = fixture.pile_len();
        assert_eq!(serve_once(&fixture.storage), 0);
        assert_eq!(ask().unwrap(), unit("through the index".len()));
        assert_eq!(
            fixture.pile_len(),
            before,
            "a serve with nothing pending and a cached lookup write nothing"
        );

        fixture
            .storage
            .with_store(|store, signer, runtime| {
                let collection = store.collection(
                    resident::COLLECTION_NAME,
                    crate::collection_names::private_policy(signer.verifying_key()),
                )?;
                runtime.block_on(crate::storage::maintain_downstream(
                    store, collection, signer,
                ))?;
                Ok(())
            })
            .unwrap();
        assert_eq!(answers_through_index(&fixture), 1, "after the carry");
        assert_eq!(ask().unwrap(), unit("through the index".len()));
        fixture.storage.close().unwrap();
    }

    /// An answer committed but not yet attached (its writer stopped between
    /// the commit and its upkeep) is not answered again: `serve` decides
    /// only over a complete read. The next ask's upkeep attaches it, and
    /// the asker finds it.
    #[test]
    fn an_answer_not_yet_attached_is_not_answered_twice() {
        let fixture = fixture();
        let text = "answered before its upkeep";
        let query = resident::ask_without_text(&fixture.storage, fixture.identity, text);
        resident::answer_without_upkeep(&fixture.storage, query, unit(text.len()));
        assert_eq!(
            serve_once(&fixture.storage),
            0,
            "decided over an incomplete read"
        );
        let found = resident::with_wait(Duration::from_secs(5), || {
            resident::text_embedding(
                &fixture.storage,
                fixture.identity,
                text,
                resident::SIMILAR_WAIT,
            )
        })
        .unwrap();
        assert_eq!(found, unit(text.len()));
        assert_eq!(serve_once(&fixture.storage), 0);
        assert_eq!(answers_through_index(&fixture), 1);
        fixture.storage.close().unwrap();
    }

    const CHILD_ENV: &str = "FACULTIES_RESIDENT_CHILD";

    /// Stop `pid` as the maintainer's yield unit does (`wemm-yield.sh`): a
    /// stop is kept only while the process holds no file lock
    /// (`/proc/locks`), since a stopped holder of the pile's lock would stall
    /// every writer and reader of the pile, whatever their own waits.
    #[cfg(unix)]
    fn pause_outside_a_pile_lock(pid: libc::pid_t) {
        let holds = || {
            std::fs::read_to_string("/proc/locks")
                .unwrap()
                .lines()
                .any(|line| line.split_whitespace().nth(4) == Some(pid.to_string().as_str()))
        };
        let stopped = || {
            std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .unwrap()
                .rsplit(')')
                .next()
                .is_some_and(|rest| rest.trim_start().starts_with('T'))
        };
        for _ in 0..500 {
            // SAFETY: signals to our own child process, which is alive.
            assert_eq!(unsafe { libc::kill(pid, libc::SIGSTOP) }, 0);
            while !stopped() {
                std::thread::sleep(Duration::from_millis(1));
            }
            if !holds() {
                return;
            }
            assert_eq!(unsafe { libc::kill(pid, libc::SIGCONT) }, 0);
            std::thread::sleep(Duration::from_millis(7));
        }
        panic!("could not stop the child outside a pile lock");
    }

    /// The stand-in maintainer as a process of its own, for
    /// [`a_stopped_maintainer_leaves_the_asker_to_its_wait`]: serves the
    /// pile and key `CHILD_ENV` names until the stop file beside it exists.
    #[test]
    fn resident_serving_child() {
        let Some(paths) = std::env::var_os(CHILD_ENV) else {
            return;
        };
        let paths = PathBuf::from(paths);
        let storage = crate::storage::Storage::shared_local(
            paths.join("scratch.pile"),
            Some(paths.join("scratch.key")),
        );
        while !paths.join("stop").exists() {
            serve_once(&storage);
            std::thread::sleep(Duration::from_millis(20));
        }
        storage.close().unwrap();
    }

    /// A maintainer that is alive but stopped (SIGSTOP, as its yield unit
    /// does during voice) answers nothing, and the asker gives up at the
    /// end of its own wait: no lock or presence decides. Continued, it
    /// answers what was asked meanwhile.
    #[cfg(unix)]
    #[test]
    fn a_stopped_maintainer_leaves_the_asker_to_its_wait() {
        let fixture = fixture();
        let dir = fixture.pile.parent().unwrap().to_path_buf();
        assert_eq!(fixture.key, dir.join("scratch.key"));
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "wemm::tests::resident_serving_child",
                "--nocapture",
            ])
            .env(CHILD_ENV, &dir)
            .stdin(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let ask = |text: &str, wait| {
            resident::with_wait(wait, || {
                resident::text_embedding(
                    &fixture.storage,
                    fixture.identity,
                    text,
                    resident::WAKE_WAIT,
                )
            })
        };
        let first = ask("before the stop", Duration::from_secs(60)).unwrap();
        assert_eq!(first, unit("before the stop".len()));

        let pid = child.id() as libc::pid_t;
        pause_outside_a_pile_lock(pid);
        let started = Instant::now();
        let error = format!(
            "{:#}",
            ask("while stopped", Duration::from_millis(500)).unwrap_err()
        );
        let waited = started.elapsed();
        assert!(error.contains("did not answer"), "{error}");
        assert!(
            waited >= Duration::from_millis(500) && waited < Duration::from_secs(5),
            "{waited:?}"
        );

        assert_eq!(unsafe { libc::kill(pid, libc::SIGCONT) }, 0);
        let after = ask("while stopped", Duration::from_secs(60)).unwrap();
        assert_eq!(after, unit("while stopped".len()));
        assert_eq!(fixture.queries(), 2, "the stopped wait asked once");

        std::fs::write(dir.join("stop"), b"").unwrap();
        assert!(child.wait().unwrap().success());
        fixture.storage.close().unwrap();
    }

    /// Workspace-routed `memory similar` must refuse when the workspace lacks a
    /// `models` role or READ admission on it (without writing any query), and
    /// succeed via the workspace's explicit `models` route once admitted.
    #[test]
    fn workspace_memory_similar_routes_models_role_checks_read_and_ranks() {
        if !isolated("workspace_memory_similar_routes_models_role_checks_read_and_ranks") {
            return;
        }
        use crate::memory::Memory;
        use crate::schemas::{memory, models};
        use std::collections::BTreeMap;

        let fixture = fixture();
        let _env = fixture.env();
        // Remove ambient TRIBLESPACE_COLLECTION_MODELS to prove workspace routing
        // resolves the explicit models role rather than falling back to env.
        unsafe {
            std::env::remove_var("TRIBLESPACE_COLLECTION_MODELS");
        }

        let mem_handle = fixture
            .storage
            .with_store(|store, signer, _| {
                let col = crate::collection_names::open_configured(
                    store,
                    memory::DEFAULT_SCOPE_ID,
                    signer.verifying_key(),
                )?;
                Ok(col.handle())
            })
            .unwrap();

        // 1) Workspace without a models role fails closed before asking.
        let mut no_models = BTreeMap::new();
        no_models.insert(memory::DEFAULT_SCOPE_ID, mem_handle);
        let ws_no_models = fixture.storage.clone().with_collections(no_models);
        let err = Memory::with_storage(ws_no_models)
            .similar("baking bread", &mut crate::out::Out::new(&mut |_| Ok(())))
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("no models role"),
            "missing models role should fail closed: {err:#}"
        );
        assert_eq!(fixture.queries(), 0, "refused call must write no query");

        // 2) Workspace whose models role denies READ to this signer fails closed.
        let denied_models = fixture
            .storage
            .with_store(|store, _, _| {
                let foreign = SigningKey::from_bytes(&[0x99; 32]);
                let policy = crate::collection_names::private_policy(foreign.verifying_key());
                let col = store.collection("models-foreign", policy)?;
                Ok(col.handle())
            })
            .unwrap();
        let mut denied_routes = BTreeMap::new();
        denied_routes.insert(memory::DEFAULT_SCOPE_ID, mem_handle);
        denied_routes.insert(models::COLLECTION_SCOPE_ID, denied_models);
        let ws_denied = fixture.storage.clone().with_collections(denied_routes);
        let err = Memory::with_storage(ws_denied)
            .similar("baking bread", &mut crate::out::Out::new(&mut |_| Ok(())))
            .unwrap_err();
        assert!(
            !format!("{err:#}").contains("did not answer"),
            "unauthorized models role must fail on READ admission, not wait: {err:#}"
        );
        assert_eq!(
            fixture.queries(),
            0,
            "unauthorized call must write no query"
        );

        // 3) Admitted workspace models + Memory routes succeed without loading a model.
        let mut admitted_routes = BTreeMap::new();
        admitted_routes.insert(memory::DEFAULT_SCOPE_ID, mem_handle);
        admitted_routes.insert(
            models::COLLECTION_SCOPE_ID,
            fixture.identity.model_collection,
        );
        let ws_admitted = fixture.storage.clone().with_collections(admitted_routes);

        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let maintainer = {
            let (storage, stop) = (fixture.storage.clone(), stop.clone());
            std::thread::spawn(move || {
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    serve_once(&storage);
                    std::thread::sleep(Duration::from_millis(10));
                }
            })
        };

        let output = forbid_in_process_load(|| {
            resident::with_wait(Duration::from_secs(20), || {
                text_of(|out| Memory::with_storage(ws_admitted).similar("baking bread", out))
            })
        })
        .unwrap();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        maintainer.join().unwrap();
        let first_hit = output
            .lines()
            .find(|line| line.contains(SOURDOUGH) || line.contains(BICYCLE))
            .expect("workspace memory similar must return ranked hits");
        assert!(
            first_hit.contains(SOURDOUGH),
            "SOURDOUGH must rank first for 'baking bread', got:\n{output}"
        );
        assert_eq!(fixture.queries(), 1);
        fixture.storage.close().unwrap();
    }

    /// Combining two distinct semantic queries in one `memory context` call
    /// (e.g., `--remove` and `--about` over same-span alternatives) must cache
    /// per query string rather than reusing the first `Asked` answer for the
    /// second query.
    #[test]
    fn memory_context_caches_distinct_semantic_queries_independently() {
        if !isolated("memory_context_caches_distinct_semantic_queries_independently") {
            return;
        }
        use crate::memory::Memory;
        use crate::memory_cover::CoverOpts;
        use crate::schemas::{memory, models};
        use std::collections::BTreeMap;

        let fixture = fixture();
        let _env = fixture.env();
        unsafe {
            std::env::remove_var("TRIBLESPACE_COLLECTION_MODELS");
        }

        let mem_handle = fixture
            .storage
            .with_store(|store, signer, _| {
                let col = crate::collection_names::open_configured(
                    store,
                    memory::DEFAULT_SCOPE_ID,
                    signer.verifying_key(),
                )?;
                Ok(col.handle())
            })
            .unwrap();
        let mut routes = BTreeMap::new();
        routes.insert(memory::DEFAULT_SCOPE_ID, mem_handle);
        routes.insert(
            models::COLLECTION_SCOPE_ID,
            fixture.identity.model_collection,
        );
        let ws_storage = fixture.storage.clone().with_collections(routes);

        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let maintainer = {
            let (storage, stop) = (fixture.storage.clone(), stop.clone());
            std::thread::spawn(move || {
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    serve_once(&storage);
                    std::thread::sleep(Duration::from_millis(10));
                }
            })
        };

        let opts = CoverOpts {
            remove: Some("ownership".to_owned()),
            about: Some("baking bread".to_owned()),
            sim_threshold: 0.5,
            ..CoverOpts::plain(20_000)
        };
        let report = forbid_in_process_load(|| {
            resident::with_wait(Duration::from_secs(20), || {
                Memory::with_storage(ws_storage).context(&opts)
            })
        })
        .unwrap();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        maintainer.join().unwrap();

        assert!(
            report
                .diagnostics
                .iter()
                .all(|d| !d.contains("WeMM unavailable") && !d.contains("scores only the query")),
            "distinct queries in one cover render must not collide: {:?}",
            report.diagnostics
        );
        assert!(
            report.text.contains(SOURDOUGH),
            "--about 'baking bread' must select SOURDOUGH over same-span BICYCLE:\n{}",
            report.text
        );
        assert!(
            !report.text.contains(BICYCLE),
            "same-span alternative BICYCLE must not be selected alongside SOURDOUGH:\n{}",
            report.text
        );
        assert_eq!(
            fixture.queries(),
            2,
            "both distinct queries (--remove and --about) should be asked once each"
        );
        fixture.storage.close().unwrap();
    }
}
