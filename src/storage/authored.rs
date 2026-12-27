//! The node key a Storage writes as, and the one write path that signs with it.
//!
//! A faculty moved onto [`Storage::with_authored`](super::Storage::with_authored)
//! never sees a key. [`Authored::commit`] signs as the node: an unswitched
//! node with its legacy Ed25519 key exactly as the compatibility path does,
//! a switched node with its typed ML-DSA-44 key as a `KeyedCommit`, after
//! WRITE was decided Met for that key on the exact destination. A refusal,
//! or evidence the store cannot read, appends nothing.
//!
//! The compatibility path, [`Storage::with_store`](super::Storage::with_store),
//! still loads the legacy secret and signs with it, also on a switched node
//! (the retained `self.ed25519.key`). It is retired faculty by faculty under
//! goal 5924d7ad.

use anyhow::{anyhow, bail, Context, Result};
use ed25519_dalek::{SigningKey, VerifyingKey};
use std::path::{Path, PathBuf};
use triblespace::core::blob::encodings::simplearchive::SimpleArchive;
use triblespace::core::blob::Blob;
use triblespace::core::capability::keyed::Principal;
use triblespace::core::capability::{CapabilityResource, QuorumOutcome};
use triblespace::core::collection::successor::{decide_keyed_writer, AdmissionDependency};
use triblespace::core::collection::{
    Collection, CollectionCommit, CollectionHandle, CollectionStoreExt, KeyedCommit,
    KeyedCommitStoreExt,
};
use triblespace::core::repo::{KeyedProofRead, SnapshotSource};
use triblespace::core::signing::{Signer, SigningPublicKey, SCHEME_ED25519, SCHEME_ML_DSA_44};
use triblespace::core::signing_key_file::switch::{NEXT_NAME, RETIRED_NAME};
use triblespace::core::signing_key_file::{self, LoadedKey};
use triblespace::core::trible::Fragment;

/// The key a Storage writes as, read from the node's key directory.
#[derive(Clone)]
pub enum NodeKey {
    /// An untyped legacy Ed25519 `self.key` and neither switch name beside
    /// it: an unswitched node, whose every write is today's.
    Legacy(SigningKey),
    /// A typed ML-DSA-44 `self.key`.
    Keyed(KeyedNode),
}

/// A node whose `self.key` is a typed ML-DSA-44 key.
#[derive(Clone)]
pub struct KeyedNode {
    // Preserve the caller when a helper borrows the key and reopens its writer.
    pub(super) run_scope: Option<RunScope>,
    signer: std::sync::Arc<Signer>,
    public: Blob<SigningPublicKey>,
    place: Option<VerifyingKey>,
}

impl KeyedNode {
    /// The only constructor: refuses any scheme but ML-DSA-44, because core's
    /// `Signer` admits Ed25519 too and no other scheme may author a keyed
    /// write.
    pub fn new(
        signer: impl Into<std::sync::Arc<Signer>>,
        place: Option<VerifyingKey>,
    ) -> Result<Self> {
        let signer = signer.into();
        if signer.scheme() != SCHEME_ML_DSA_44 {
            bail!(
                "a keyed node signs with ML-DSA-44; this key's scheme is {:X}",
                signer.scheme()
            );
        }
        let public = signer.public_key();
        Ok(Self {
            run_scope: None,
            signer,
            public,
            place,
        })
    }

    /// The canonical public key blob, from which the keyed configuration and
    /// private descriptors are derived.
    pub fn public_key(&self) -> &Blob<SigningPublicKey> {
        &self.public
    }

    /// H: the key blob's handle. The author of every keyed write, and what
    /// admission decides about.
    pub fn handle(&self) -> Principal {
        self.public.get_handle()
    }

    /// The retained Ed25519 public key, as a placement name only (spawn's
    /// `Place::Host`) and as the historical subject legacy collections name.
    /// It grants nothing by itself and never stands for H. `None` on a
    /// typed-only node, where operations that need it refuse.
    pub fn place(&self) -> Option<VerifyingKey> {
        self.place
    }

    pub fn id(&self) -> NodeId {
        NodeId::Keyed {
            public: self.public.clone(),
            place: self.place,
        }
    }

    pub(crate) fn signer(&self) -> &Signer {
        &self.signer
    }
}

/// A node's identity without its secret: what a workspace pin, a session's
/// fold and the node's configuration are keyed by.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NodeId {
    Legacy(VerifyingKey),
    Keyed {
        public: Blob<SigningPublicKey>,
        place: Option<VerifyingKey>,
    },
}

impl From<VerifyingKey> for NodeId {
    fn from(key: VerifyingKey) -> Self {
        Self::Legacy(key)
    }
}

impl NodeId {
    /// The fold host a store opened for this node believes: a switched
    /// node's, with the retained key its own key directory validated, also
    /// believes that key's MERGEs and ATTACHes on legacy collections; a
    /// typed-only node's believes H alone.
    pub fn host(&self) -> Host {
        match self {
            Self::Legacy(key) => Host::Legacy(*key),
            Self::Keyed {
                public,
                place: Some(place),
            } => Host::Switched {
                place: *place,
                handle: public.get_handle(),
            },
            Self::Keyed {
                public,
                place: None,
            } => Host::Keyed(public.get_handle()),
        }
    }

    pub fn author(&self) -> Author {
        match self {
            Self::Legacy(key) => Author::Legacy(*key),
            Self::Keyed { public, .. } => Author::Keyed(public.get_handle()),
        }
    }

    /// The node's own configuration collection: the legacy one named by its
    /// Ed25519 key, or the keyed successor derived from its key blob.
    pub fn config_handle(&self) -> Result<CollectionHandle> {
        match self {
            Self::Legacy(key) => Ok(crate::config::handle(*key)),
            Self::Keyed { public, .. } => {
                triblespace::core::collection::selection::keyed_config_handle(public)
                    .map_err(|error| anyhow!("derive the keyed configuration: {error}"))
            }
        }
    }

    /// The placement name (spawn's `Place::Host`): the legacy key itself, or
    /// the retained key's public half on a switched node. A name only; it
    /// grants nothing and never stands for H. `None` on a typed-only node.
    pub fn place(&self) -> Option<VerifyingKey> {
        match self {
            Self::Legacy(key) => Some(*key),
            Self::Keyed { place, .. } => *place,
        }
    }
}

/// The key a store's fold believes: MERGEs and legacy ATTACHes of a legacy
/// key, the keyed ATTACHes of H only, or on a switched node both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Host {
    Legacy(VerifyingKey),
    /// A typed-only node: H's keyed ATTACHes alone.
    Keyed(Principal),
    /// A switched node ([`Pile::open_as_switched`]): H's keyed ATTACHes,
    /// and the MERGEs and legacy ATTACHes of `place`, the retained key from
    /// the node's own key directory, on legacy collections only. Nothing new
    /// is signed with `place` on a moved path; the compatibility path
    /// ([`super::Storage::with_store`]) still does until goal 5924d7ad.
    ///
    /// [`Pile::open_as_switched`]: triblespace::core::repo::pile::Pile::open_as_switched
    Switched {
        place: VerifyingKey,
        handle: Principal,
    },
}

impl From<VerifyingKey> for Host {
    fn from(key: VerifyingKey) -> Self {
        Self::Legacy(key)
    }
}

impl std::fmt::Display for Host {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Legacy(key) => write!(f, "legacy {}", hex::encode(key.as_bytes())),
            Self::Keyed(handle) => write!(f, "keyed {}", hex::encode(handle.raw)),
            Self::Switched { place, handle } => write!(
                f,
                "switched {} (retained {})",
                hex::encode(handle.raw),
                hex::encode(place.as_bytes())
            ),
        }
    }
}

pub use triblespace::core::reactive::collection::Author;
use triblespace::core::reactive::collection::{PublishError, Publisher};

impl NodeKey {
    /// The node key of the pile at `pile`, from `explicit` or the pile's
    /// resolved `self.key`, read by what the files hold, never by name alone.
    ///
    /// - a legacy key with neither `self.ed25519.key` nor `self.key.next`
    ///   beside it: [`NodeKey::Legacy`];
    /// - a typed ML-DSA-44 key with no `self.key.next`: [`NodeKey::Keyed`],
    ///   whose placement name is the retained legacy key's public half when
    ///   `self.ed25519.key` holds one, read once and the secret dropped;
    /// - anything else is an error naming what was found. An unfinished
    ///   switch is never taken for a typed-only node.
    pub fn load(pile: &Path, explicit: Option<&Path>) -> Result<Self> {
        let path = super::signer_path(pile, explicit);
        let sibling = |name: &str| path.with_file_name(name);
        let present = |p: &PathBuf| -> Result<bool> {
            match std::fs::symlink_metadata(p) {
                Ok(_) => Ok(true),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(e) => Err(anyhow!("cannot inspect {}: {e}", p.display())),
            }
        };
        let retained = sibling(RETIRED_NAME);
        let next = sibling(NEXT_NAME);
        let loaded = signing_key_file::load_any(&path)
            .with_context(|| format!("load durable signing key {}", path.display()))?;
        if present(&next)? {
            bail!(
                "{} is beside {}: a key switch is unfinished; finish or roll it back first",
                next.display(),
                path.display()
            );
        }
        match loaded {
            LoadedKey::Legacy(key) => {
                if present(&retained)? {
                    bail!(
                        "{} is a legacy key beside {}: a key switch is unfinished",
                        path.display(),
                        retained.display()
                    );
                }
                Ok(Self::Legacy(key))
            }
            LoadedKey::Typed(signer) if signer.scheme() == SCHEME_ML_DSA_44 => {
                let place = if present(&retained)? {
                    match signing_key_file::load_any(&retained)
                        .with_context(|| format!("load retained key {}", retained.display()))?
                    {
                        LoadedKey::Legacy(old) => Some(old.verifying_key()),
                        LoadedKey::Typed(_) => bail!(
                            "{} is a typed key, not the retained legacy Ed25519 key",
                            retained.display()
                        ),
                    }
                } else {
                    None
                };
                Ok(Self::Keyed(KeyedNode::new(signer, place)?))
            }
            LoadedKey::Typed(signer) if signer.scheme() == SCHEME_ED25519 => Err(anyhow!(
                "a typed Ed25519 key file is not supported; faculties open an untyped legacy \
                 Ed25519 key file or a typed ML-DSA-44 key file"
            )),
            LoadedKey::Typed(signer) => Err(anyhow!(
                "a typed key file of scheme {:X} is not supported",
                signer.scheme()
            )),
        }
    }

    pub fn author(&self) -> Author {
        self.id().author()
    }

    /// This key's identity, without its secret.
    pub fn id(&self) -> NodeId {
        match self {
            Self::Legacy(key) => NodeId::Legacy(key.verifying_key()),
            Self::Keyed(node) => NodeId::Keyed {
                public: node.public.clone(),
                place: node.place,
            },
        }
    }
}

/// One signed record a write appended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Commit {
    Legacy(CollectionCommit),
    Keyed(KeyedCommit),
}

impl Commit {
    pub fn data(&self) -> triblespace::core::collection::CollectionData {
        match self {
            Self::Legacy(record) => record.data(),
            Self::Keyed(record) => record.data(),
        }
    }

    pub fn collection(&self) -> CollectionHandle {
        match self {
            Self::Legacy(commit) => commit.collection(),
            Self::Keyed(commit) => commit.collection(),
        }
    }
}

/// A keyed write the destination refused, or could not decide.
#[derive(Debug)]
pub struct KeyedWriteRefused {
    pub collection: CollectionHandle,
    pub author: Principal,
    pub missing: Vec<AdmissionDependency>,
}

impl std::fmt::Display for KeyedWriteRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.missing.is_empty() {
            write!(
                f,
                "collection {} does not admit {} to WRITE; nothing was appended. A legacy \
                 collection takes keyed writes only through its keyed successor",
                hex::encode(self.collection.raw),
                hex::encode(self.author.raw)
            )
        } else {
            write!(
                f,
                "WRITE on collection {} for {} depends on evidence this store does not hold \
                 ({:?}); nothing was appended",
                hex::encode(self.collection.raw),
                hex::encode(self.author.raw),
                self.missing
            )
        }
    }
}

impl std::error::Error for KeyedWriteRefused {}

/// A restriction on a single authenticated invocation, not a signing key.
#[derive(Clone, Copy)]
pub(super) struct RunScope {
    pub(super) persona: triblespace::core::id::Id,
    pub(super) run: triblespace::core::id::Id,
    pub(super) writable: bool,
}

impl RunScope {
    pub(super) fn require_write(self) -> Result<()> {
        anyhow::ensure!(self.writable, "read-only run cannot write");
        Ok(())
    }

    fn attribute(self, fragment: &mut Fragment) -> Result<()> {
        use crate::schemas::spawn::spawn as attrs;
        use triblespace::prelude::*;
        // Only the node may put a run/persona assertion into signed metadata.
        // Payload facts (including references to other runs) are independent.
        anyhow::ensure!(
            !fragment
                .metafacts()
                .iter()
                .any(|t| t.a() == &attrs::persona.id()),
            "caller-supplied run attribution in commit metadata"
        );
        fragment.describe_with(entity! { ExclusiveId::force_ref(&self.run) @
            attrs::persona: self.persona,
        });
        Ok(())
    }
}

/// The store of one `with_authored` operation and the node key it writes as.
pub struct Authored<'a, S = super::FacultyStore> {
    store: &'a mut S,
    key: &'a NodeKey,
    run_scope: Option<RunScope>,
}

impl<'a, S> Authored<'a, S> {
    pub(crate) fn new(store: &'a mut S, key: &'a NodeKey) -> Self {
        let run_scope = match key {
            NodeKey::Keyed(node) => node.run_scope,
            NodeKey::Legacy(_) => None,
        };
        Self {
            store,
            key,
            run_scope,
        }
    }

    pub(crate) fn for_storage(
        store: &'a mut S,
        key: &'a NodeKey,
        storage: &super::Storage,
    ) -> Self {
        Self {
            store,
            key,
            run_scope: storage.run_scope,
        }
    }

    pub(crate) fn reborrow(&mut self) -> Authored<'_, S> {
        Authored {
            store: self.store,
            key: self.key,
            run_scope: self.run_scope,
        }
    }

    fn require_run_write(&self) -> Result<()> {
        if let Some(scope) = self.run_scope {
            scope.require_write()?;
        }
        Ok(())
    }

    /// The store, for reads and helpers that take one. It signs nothing.
    pub fn store(&mut self) -> &mut S {
        self.store
    }

    /// The node key this operation writes as. It outlives the borrow of
    /// `self`, so a caller can hold it across [`Self::store`].
    pub fn key(&self) -> &'a NodeKey {
        self.key
    }

    pub fn author(&self) -> Author {
        self.key.author()
    }
}

impl Authored<'_> {
    /// Check WRITE before an external effect. This grants no lease on the
    /// evidence: a keyed commit always checks the destination again.
    pub fn preflight_write(
        &mut self,
        collection: Collection<SimpleArchive>,
        runtime: &std::sync::Arc<tokio::runtime::Runtime>,
    ) -> Result<()> {
        self.require_run_write()?;
        match self.key {
            NodeKey::Keyed(node) => self.check_keyed_write(collection, node),
            NodeKey::Legacy(key) => {
                let reader = super::AcquiringReader::new(self.store.snapshot()?, runtime.clone());
                if !collection.writer_is_admitted(&reader, key.verifying_key())? {
                    bail!(
                        "durable signer is not admitted to WRITE collection {}",
                        hex::encode(collection.handle().raw)
                    );
                }
                Ok(())
            }
        }
    }
}

/// Decide exact WRITE on frozen evidence, without adding any missing key blobs.
pub(crate) fn decide_keyed_write_for<R: triblespace::core::repo::BlobStoreGet + KeyedProofRead>(
    snapshot: &R,
    collection: Collection<impl triblespace::core::collection::CollectionEncoding>,
    author: Principal,
) -> Result<()> {
    let proofs = snapshot
        .keyed_proofs(CapabilityResource::from(collection.handle()))
        .map_err(|error| anyhow!("read the collection's keyed proofs: {error:?}"))?;
    match decide_keyed_writer(snapshot, collection.handle(), author, &proofs) {
        QuorumOutcome::Met => {}
        QuorumOutcome::Unmet => {
            return Err(KeyedWriteRefused {
                collection: collection.handle(),
                author,
                missing: Vec::new(),
            }
            .into());
        }
        QuorumOutcome::Undefined(missing) => {
            return Err(KeyedWriteRefused {
                collection: collection.handle(),
                author,
                missing,
            }
            .into());
        }
    }

    Ok(())
}

impl<S> Authored<'_, S>
where
    S: triblespace::core::repo::Store + KeyedCommitStoreExt,
    S::Snapshot: KeyedProofRead,
{
    pub(crate) fn check_keyed_write(
        &mut self,
        collection: Collection<SimpleArchive>,
        node: &KeyedNode,
    ) -> Result<()> {
        self.require_run_write()?;
        // The author's own key blob is evidence the decision reads;
        // a first write has not stored it yet. Storing it again is a
        // no-op.
        self.store
            .put::<SigningPublicKey, _>(node.public_key().clone())
            .map_err(|error| anyhow!("store the node's public key blob: {error:?}"))?;
        let snapshot = self
            .store
            .snapshot()
            .context("freeze keyed WRITE evidence")?;
        decide_keyed_write_for(&snapshot, collection, node.handle())
    }

    /// Keep the signed batch in the caller's hands across an uncertain
    /// append. Admission is checked anew on every keyed attempt.
    pub fn commit_prepared(
        &mut self,
        collection: Collection<SimpleArchive>,
        batch: &mut triblespace::core::collection::PreparedCollectionCommit,
    ) -> Result<Commit> {
        self.require_run_write()?;
        // This opaque batch was frozen before admission and may already
        // carry a signature. Never relabel it or publish it unattributed.
        anyhow::ensure!(
            self.run_scope.is_none(),
            "run-scoped writes require an attributable fragment"
        );
        match self.key {
            NodeKey::Legacy(key) => Ok(Commit::Legacy(
                batch
                    .clone()
                    .stage_for(self.store, collection, key)?
                    .finalize()?,
            )),
            NodeKey::Keyed(node) => {
                self.check_keyed_write(collection, node)?;
                batch
                    .commit_keyed(self.store, collection, node.signer())
                    .map(Commit::Keyed)
                    .map_err(|error| anyhow!("commit as the keyed node key: {error}"))
            }
        }
    }

    /// Sign `fragment` into `collection` as the node.
    ///
    /// Legacy: exactly the compatibility path's `commit`. Keyed: WRITE is
    /// decided for H on a fresh snapshot of the exact destination first;
    /// anything but Met appends nothing.
    pub fn commit(
        &mut self,
        collection: Collection<SimpleArchive>,
        fragment: Fragment,
    ) -> Result<Commit> {
        self.commit_after(collection, fragment, || Ok(()))
    }

    /// The desktop can still cancel after admission, just before publication.
    pub(crate) fn commit_after(
        &mut self,
        collection: Collection<SimpleArchive>,
        fragment: Fragment,
        before_commit: impl FnOnce() -> Result<()>,
    ) -> Result<Commit> {
        self.require_run_write()?;
        if let NodeKey::Keyed(node) = self.key {
            self.check_keyed_write(collection, node)?;
        }
        before_commit()?;
        self.commit_admitted(collection, fragment)
    }

    fn commit_admitted(
        &mut self,
        collection: Collection<SimpleArchive>,
        mut fragment: Fragment,
    ) -> Result<Commit> {
        if let Some(scope) = self.run_scope {
            scope.require_write()?;
            scope.attribute(&mut fragment)?;
        }
        match self.key {
            NodeKey::Legacy(key) => self
                .store
                .commit(collection, key, fragment)
                .map(Commit::Legacy)
                .context("commit as the legacy node key"),
            NodeKey::Keyed(node) => self
                .store
                .commit_keyed_fragment(collection, node.signer(), fragment)
                .map(Commit::Keyed)
                .map_err(|error| anyhow!("commit as the keyed node key: {error}")),
        }
    }
}

/// Rule conclusions use the same node and admission decision as the inputs.
/// Keep refusal separate from uncertain insertion for the driver's retry pin.
impl<S> Publisher<S> for NodeKey
where
    S: triblespace::core::repo::Store + KeyedCommitStoreExt,
    S::Snapshot: KeyedProofRead,
{
    type Commit = Commit;

    fn author(&self) -> Author {
        NodeKey::author(self)
    }

    fn publish_batch(
        &self,
        store: &mut S,
        root: Collection<SimpleArchive>,
        batch: Fragment,
    ) -> Result<Commit, PublishError> {
        match self {
            Self::Legacy(key) => key.publish_batch(store, root, batch).map(Commit::Legacy),
            Self::Keyed(node) => {
                let mut writer = Authored::new(store, self);
                writer
                    .check_keyed_write(root, node)
                    .map_err(|e| PublishError::Admission(e.into()))?;
                writer
                    .commit_admitted(root, batch)
                    .map_err(|e| PublishError::Commit(e.into()))
            }
        }
    }
}

impl Authored<'_> {
    /// Publish one budgeted, resident-only pass. Unlike `maintain_attached`,
    /// this must not fetch missing parents beyond the caller's acquisition limit.
    pub fn prepare_attached<T>(
        &mut self,
        attached: Collection<T>,
        budget: triblespace::core::budget::Budget,
    ) -> Result<triblespace::core::budget::Progress>
    where
        T: triblespace::core::collection::CollectionAttachment,
    {
        use triblespace::core::collection::{
            prepare_attached, prepare_attached_keyed_with, CanonicalAttachment,
        };
        let snapshot = self.store.snapshot()?;
        let progress = match self.key {
            NodeKey::Legacy(key) => {
                let prepared = prepare_attached(&snapshot, attached, key, budget)?;
                let progress = prepared.progress();
                prepared.publish(self.store, key)?;
                progress
            }
            NodeKey::Keyed(node) => {
                let prepared = prepare_attached_keyed_with::<CanonicalAttachment<T>, _>(
                    &snapshot,
                    attached,
                    node.signer(),
                    budget,
                )?;
                let progress = prepared.progress();
                prepared.publish_keyed(self.store, node.signer())?;
                progress
            }
        };
        Ok(progress)
    }

    /// Boundedly ask the pile's owner acquisition socket for a small batch of
    /// missing remote foundation payload blobs (`unread`) before a
    /// resident-only [`Self::prepare_fact_indexes`] pass.
    ///
    /// Returns the number of missing foundations newly acquired locally. Does
    /// nothing and returns `Ok(0)` when the store does not acquire remotely,
    /// `unread` is empty, `unread` is too large for an inline burst, more than
    /// `max_foundations` payloads are non-resident, or every listed foundation
    /// is already resident.
    pub fn acquire_unread_foundations(
        &mut self,
        runtime: &std::sync::Arc<tokio::runtime::Runtime>,
        unread: &triblespace::core::collection::Support<SimpleArchive>,
        max_foundations: usize,
        timeout: std::time::Duration,
    ) -> Result<usize> {
        use triblespace::core::blob::encodings::UnknownBlob;
        use triblespace::core::inline::encodings::hash::Handle;
        use triblespace::core::inline::Inline;
        use triblespace::core::repo::async_store::AsyncBlobStoreAcquire;
        use triblespace::core::repo::BlobStoreList;

        let max_scan = max_foundations.saturating_mul(64);
        if !self.store.acquires_remotely()
            || max_foundations == 0
            || unread.is_empty()
            || unread.len() > max_scan
        {
            return Ok(0);
        }
        let snapshot = self.store.snapshot()?;
        let mut missing: Vec<Inline<Handle<UnknownBlob>>> = Vec::new();
        for handle in unread.members() {
            let unknown: Inline<Handle<UnknownBlob>> = Inline::new(handle.raw);
            if !snapshot.contains_blob(unknown)? {
                missing.push(unknown);
                if missing.len() > max_foundations {
                    return Ok(0);
                }
            }
        }
        drop(snapshot);
        if missing.is_empty() {
            return Ok(0);
        }
        let deadline = std::time::Instant::now() + timeout;
        let mut acquired = 0usize;
        for handle in missing {
            let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) else {
                break;
            };
            if remaining.is_zero() {
                break;
            }
            if let Ok(Ok(Some(_))) = runtime.block_on(async {
                tokio::time::timeout(remaining, self.store.acquire(handle)).await
            }) {
                acquired += 1;
            }
        }
        Ok(acquired)
    }

    /// Explicitly advance the canonical Succinct and Rank9 fact indexes for
    /// `source` with one bounded, resident-only durable pass.
    pub fn prepare_fact_indexes(
        &mut self,
        source: Collection<SimpleArchive>,
        budget: triblespace::core::budget::Budget,
    ) -> Result<triblespace::core::budget::Progress> {
        use triblespace::core::budget::Progress;
        let (succinct, rank9) = super::attach_fact_indexes(self.store, source)?;
        let s_prog = self.prepare_attached(succinct, budget)?;
        let r_prog = self.prepare_attached(rank9, budget)?;
        Ok(
            if s_prog == Progress::Complete && r_prog == Progress::Complete {
                Progress::Complete
            } else {
                Progress::Partial
            },
        )
    }

    /// Before an external effect, check WRITE with the same evidence as
    /// command publication. A legacy evidence fetch error must remain visible.
    pub(crate) fn preflight_command(
        &mut self,
        collection: Collection<SimpleArchive>,
        faculty: &str,
        reader_hint: &str,
        runtime: &std::sync::Arc<tokio::runtime::Runtime>,
    ) -> Result<()> {
        self.require_run_write()?;
        match self.key {
            NodeKey::Legacy(signer) => {
                crate::collection_names::require_command_write_admission_acquiring(
                    self.store,
                    collection,
                    signer,
                    faculty,
                    reader_hint,
                    runtime,
                )
            }
            NodeKey::Keyed(_) => self.preflight_write(collection, runtime),
        }
    }

    /// Publish a command after checking WRITE on its exact destination.
    /// Legacy commands acquire missing evidence and name the reader in a
    /// refusal. Keyed commits already check WRITE immediately before append.
    pub(crate) fn commit_command(
        &mut self,
        collection: Collection<SimpleArchive>,
        fragment: Fragment,
        faculty: &str,
        reader_hint: &str,
        runtime: &std::sync::Arc<tokio::runtime::Runtime>,
    ) -> Result<Commit> {
        if matches!(self.key, NodeKey::Legacy(_)) {
            self.preflight_command(collection, faculty, reader_hint, runtime)?;
        }
        self.commit(collection, fragment)
    }

    /// Index encrypted evidence as this host without opening any credentials.
    /// The caller reads its other collections from the very same snapshot.
    pub(crate) fn observe_secrets(
        &mut self,
        collection: crate::secrets::storage::SecretsCollection,
        runtime: &std::sync::Arc<tokio::runtime::Runtime>,
    ) -> Result<crate::secrets::SecretsSnapshot<super::AcquiringReader<super::FacultySnapshot>>>
    {
        let snapshot = match self.key {
            NodeKey::Legacy(signer) => runtime.block_on(collection.ensure(self.store, signer))?,
            NodeKey::Keyed(node) => runtime.block_on(async {
                let signer = node.signer();
                self.store
                    .ensure_attached_keyed(collection.succinct(), signer)
                    .await?;
                self.store
                    .ensure_attached_keyed(collection.rank9(), signer)
                    .await
            })?,
        };
        crate::secrets::storage::snapshot_acquiring(
            super::AcquiringReader::new(snapshot, runtime.clone()),
            collection,
        )
    }

    /// Bring `attached`'s cover up to its root's frontier as the node: a
    /// legacy node's ATTACH, as the compatibility path does, or a keyed
    /// node's keyed ATTACH by H, the only attachments its store believes.
    pub fn maintain_attached<T>(
        &mut self,
        attached: Collection<T>,
        runtime: &std::sync::Arc<tokio::runtime::Runtime>,
    ) -> Result<()>
    where
        T: triblespace::core::collection::CollectionAttachment,
        triblespace::core::inline::encodings::hash::Handle<T>:
            triblespace::core::inline::InlineEncoding,
    {
        match self.key {
            NodeKey::Legacy(key) => runtime
                .block_on(async { self.store.maintain_attached(attached, key).await })
                .map(|_| ())
                .or_else(|error| super::tolerate_own_lag::<()>(Err(error)))
                .map_err(anyhow::Error::from),
            NodeKey::Keyed(node) => runtime.block_on(super::seed_attached_keyed(
                self.store,
                attached,
                node.signer(),
            )),
        }
    }
}

impl<S> Authored<'_, S>
where
    S: triblespace::core::repo::Store
        + triblespace::core::repo::async_store::AsyncBlobStoreAcquire
        + triblespace::core::repo::KeyedAttachStore
        + Send,
{
    /// Advance a faculty-specific attachment alongside the standard fact indexes.
    /// Legacy upkeep discovers the attachment once seeded. Keyed upkeep needs
    /// the concrete mapping on every write, so advance it here each time.
    pub(crate) async fn ensure_downstream_with<T>(
        &mut self,
        source: Collection<SimpleArchive>,
        attached: Collection<T>,
    ) -> Result<()>
    where
        T: triblespace::core::collection::CollectionAttachment,
        triblespace::core::inline::encodings::hash::Handle<T>:
            triblespace::core::inline::InlineEncoding,
    {
        match self.key {
            NodeKey::Legacy(key) => {
                super::seed_attached(self.store, attached, key).await?;
                super::ensure_downstream(self.store, source, key).await?;
            }
            NodeKey::Keyed(node) => {
                super::seed_attached_keyed(self.store, attached, node.signer()).await?;
                super::ensure_downstream_keyed(
                    self.store,
                    source,
                    &[attached.handle()],
                    node.signer(),
                )
                .await?;
            }
        }
        Ok(())
    }
}

impl<S> Authored<'_, S>
where
    S: triblespace::core::repo::Store
        + triblespace::core::repo::async_store::AsyncBlobStoreAcquire
        + triblespace::core::repo::KeyedAttachStore
        + Send,
{
    /// Ensure `collection`'s downstream views after a write, as the node.
    /// Keyed: Succinct, Rank9, existing attribute BM25 indexes, and existing
    /// LWW/Latest registers by keyed ATTACH. Any other attached or derived
    /// view (including the unbounded Archive BM25 mapping) is reported not
    /// maintained, never signed with a legacy key (DERIVE has no keyed form).
    pub fn ensure_downstream(&mut self, collection: Collection<SimpleArchive>) -> Result<()> {
        pollster::block_on(self.ensure_downstream_report(collection)).map(drop)
    }

    /// Keep registers current for tools sharing this root with the native
    /// Archive. Leave its unbounded keyed text mapping to search and maintenance.
    /// The caller checks the checkpoint's own Rank9 coverage after this pass.
    pub async fn ensure_archive_checkpoint(
        &mut self,
        collection: Collection<SimpleArchive>,
    ) -> Result<Vec<String>> {
        self.ensure_downstream_report(collection).await
    }

    /// Keep individual view failures for callers diagnosing an incomplete read.
    pub async fn ensure_downstream_report(
        &mut self,
        collection: Collection<SimpleArchive>,
    ) -> Result<Vec<String>> {
        match self.key {
            NodeKey::Legacy(key) => {
                let report = super::ensure_downstream(self.store, collection, key).await?;
                Ok(report
                    .failed_attached
                    .into_iter()
                    .map(|(_, why)| why)
                    .chain(report.failed.into_iter().map(|(_, why)| why))
                    .collect())
            }
            NodeKey::Keyed(node) => {
                let report =
                    super::ensure_keyed_views(self.store, collection, &[], node.signer()).await?;
                Ok(report
                    .not_maintained
                    .into_iter()
                    .map(|handle| {
                        format!("keyed upkeep does not maintain {}", hex::encode(handle.raw))
                    })
                    .collect())
            }
        }
    }
}

#[cfg(test)]
#[path = "authored_tests.rs"]
mod tests;
