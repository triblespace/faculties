//! Collection registration, publication, and maintained reads for Secrets.
//!
//! This module deliberately has no vault registry or access inbox. Callers
//! configure the collection descriptors they use. Authorization evidence is
//! interpreted by TribleSpace; Secrets consumes the audience of the immutable
//! resource pinned by each envelope. Collection READ governs encrypted-evidence
//! replication, never key delivery. Historical envelopes remain decryptable;
//! they do not implicitly acquire a new resource or a new delivery authority.

use anyhow::{anyhow, bail, Context, Result};
use ed25519_dalek::SigningKey;
use hifitime::Epoch;
use triblespace::core::blob::encodings::simplearchive::SimpleArchive;
use triblespace::core::blob::encodings::succinctarchive::{
    Rank9AcceleratedSuccinctArchiveBlob, SuccinctArchiveBlob,
};
use triblespace::core::collection::succinctarchive_union::raw_to_rank9;
use triblespace::core::collection::succinctarchive_union::simple_to_succinct;

use triblespace::core::collection::{
    succinctarchive_union, Collection, CollectionHandle, CollectionPolicy,
    CollectionRealizationError, CollectionSnapshotExt, CollectionStoreExt,
};
use triblespace::core::repo::async_store::AsyncBlobStoreAcquire;
use triblespace::core::repo::SnapshotSource;
use triblespace::core::repo::{
    BlobStoreGet, CapabilityProofRead, KeyedProofRead, Store, StoreRead,
};
use triblespace::core::signing::Signer;
use triblespace::macros::{find, pattern};

use super::resource::{SealOwner, SecretTarget};
use super::{IntervalValue, SecretsLag, SecretsSnapshot};

/// One logical Secrets policy boundary and its ordinary maintained encodings.
///
/// The source is the only commit target and the only policy boundary. The
/// Succinct and Rank9 collections are attached to it: indexes of its nodes
/// built by the store's host, with no policy of their own; neither is a
/// vault, custody epoch, or authorization boundary.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SecretsCollection {
    source: Collection<SimpleArchive>,
    succinct: Collection<SuccinctArchiveBlob>,
    rank9: Collection<Rank9AcceleratedSuccinctArchiveBlob>,
}

impl SecretsCollection {
    /// Register the encrypted-evidence collection and its query encodings.
    pub fn register<S>(store: &mut S, name: &str, policy: CollectionPolicy) -> Result<Self>
    where
        S: CollectionStoreExt + SnapshotSource,
        S::Snapshot: BlobStoreGet,
    {
        let source = store
            .collection(name, policy)
            .map_err(|error| anyhow!("register Secrets source collection: {error}"))?;
        Self::from_source(store, source)
    }

    /// Attach the canonical query encodings to one existing source.
    ///
    /// An attached descriptor is the source's handle and the mapping, with
    /// no policy, so the same pair is registered on every host. Delivery
    /// policies belong to secret resources, so old source descriptors stay
    /// valid.
    pub fn from_source<S>(store: &mut S, source: Collection<SimpleArchive>) -> Result<Self>
    where
        S: CollectionStoreExt + SnapshotSource,
        S::Snapshot: BlobStoreGet,
    {
        let succinct = store
            .attach(source, simple_to_succinct())
            .map_err(|error| anyhow!("attach Succinct Secrets collection: {error}"))?;
        let rank9 = store
            .attach(source, raw_to_rank9(succinct))
            .map_err(|error| anyhow!("attach Rank9 Secrets collection: {error}"))?;
        Ok(Self {
            source,
            succinct,
            rank9,
        })
    }

    pub const fn source(self) -> Collection<SimpleArchive> {
        self.source
    }

    pub const fn handle(self) -> CollectionHandle {
        self.source.handle()
    }

    pub const fn succinct(self) -> Collection<SuccinctArchiveBlob> {
        self.succinct
    }

    pub const fn rank9(self) -> Collection<Rank9AcceleratedSuccinctArchiveBlob> {
        self.rank9
    }

    /// Attach the source's current frontier into both encodings, Succinct
    /// first, without carrying the source. The store must be opened as
    /// `signer`: only its host's ATTACHes are believed.
    pub async fn ensure<S>(self, store: &mut S, signer: &SigningKey) -> Result<S::Snapshot>
    where
        S: Store + CollectionStoreExt + AsyncBlobStoreAcquire + Send,
    {
        drop(
            store
                .ensure_attached(self.succinct, signer)
                .await
                .context("ensure Succinct Secrets collection")?,
        );
        store
            .ensure_attached(self.rank9, signer)
            .await
            .context("ensure Rank9 Secrets collection")
    }

    /// Carry the source and attach what the carry leaves into both
    /// encodings, Succinct first.
    pub async fn maintain<S>(self, store: &mut S, signer: &SigningKey) -> Result<S::Snapshot>
    where
        S: Store + CollectionStoreExt + AsyncBlobStoreAcquire + Send,
    {
        drop(
            store
                .maintain_attached(self.succinct, signer)
                .await
                .context("maintain Succinct Secrets collection")?,
        );
        store
            .maintain_attached(self.rank9, signer)
            .await
            .context("maintain Rank9 Secrets collection")
    }
}

/// Read the configured collection at one immutable store boundary.
///
/// This never performs maintenance. It reads only the stored attachments the
/// snapshot holds and reports how many foundations each encoding has no
/// attachment for ([`SecretsLag`]). Even resident raw source bytes remain
/// pending until explicit host upkeep publishes their attachments.
pub fn snapshot<R>(store_snapshot: R, collection: SecretsCollection) -> Result<SecretsSnapshot<R>>
where
    R: StoreRead,
{
    snapshot_with(store_snapshot, collection, false)
}

/// Select encrypted evidence and proof records once, acquiring exact bytes
/// required by that selection through the supplied reader. Replication and
/// maintenance retain the passive [`snapshot`] boundary; this is the explicit
/// foreground read path. Acquisition does not grant delivery authority.
pub fn snapshot_acquiring<R>(
    store_snapshot: R,
    collection: SecretsCollection,
) -> Result<SecretsSnapshot<R>>
where
    R: StoreRead,
{
    snapshot_with(store_snapshot, collection, true)
}

fn snapshot_with<R>(
    store_snapshot: R,
    collection: SecretsCollection,
    acquire: bool,
) -> Result<SecretsSnapshot<R>>
where
    R: StoreRead,
{
    let observed = if acquire {
        store_snapshot.attached_acquiring(collection.rank9)
    } else {
        store_snapshot.attached(collection.rank9)
    }
    .context("observe maintained Secrets collection")?;
    let succinct = if acquire {
        store_snapshot.attached_acquiring(collection.succinct)
    } else {
        store_snapshot.attached(collection.succinct)
    }
    .context("observe maintained Succinct Secrets collection")?;
    let lag = SecretsLag {
        succinct: succinct.residual().len(),
        rank9: observed.residual().len(),
    };
    let (support, facts) = if observed.cover().is_empty() && observed.residual().is_empty() {
        (observed.support().clone(), None)
    } else {
        let read = if acquire {
            succinctarchive_union::read_attached_acquiring(&observed)
        } else {
            succinctarchive_union::read_attached(&observed)
        };
        let (facts, unread) = read
            .context("read maintained Secrets collection")?
            .into_parts();
        // What the facts stand for: the stored attachments' foundations.
        // Stored-only readers leave every raw residual foundation unread.
        let read = observed
            .residual()
            .difference(&unread)
            .and_then(|read| observed.support().union(&read))
            .map_err(|error| anyhow!("combine the Secrets read's support: {error}"))?;
        (read, Some(facts))
    };
    Ok(SecretsSnapshot::new(
        store_snapshot,
        collection.handle(),
        support,
        lag,
        facts,
    ))
}

/// Maintain the configured collection, then attach its actual resulting snapshot.
pub async fn maintain_and_snapshot<S>(
    store: &mut S,
    collection: SecretsCollection,
    signer: &SigningKey,
) -> Result<SecretsSnapshot<S::Snapshot>>
where
    S: Store + CollectionStoreExt + AsyncBlobStoreAcquire + Send,
{
    let store_snapshot = collection.maintain(store, signer).await?;
    snapshot(store_snapshot, collection)
}

/// Attach the source's current frontier, then read the actual resulting
/// snapshot.
///
/// A read never refuses for lagging. A key that is not the store's host
/// cannot attach, and reads only the attachments present; the snapshot's
/// [`SecretsSnapshot::lag`] counts the source
/// foundations no attachment reaches. Other errors propagate. Nothing is
/// carried.
pub async fn ensure_and_snapshot<S>(
    store: &mut S,
    collection: SecretsCollection,
    signer: &SigningKey,
) -> Result<SecretsSnapshot<S::Snapshot>>
where
    S: Store + CollectionStoreExt + AsyncBlobStoreAcquire + Send,
{
    let store_snapshot = match collection.ensure(store, signer).await {
        Ok(snapshot) => snapshot,
        Err(error)
            if matches!(
                error.downcast_ref::<CollectionRealizationError>(),
                Some(CollectionRealizationError::HostMismatch { .. })
            ) =>
        {
            store
                .snapshot()
                .context("freeze resident Secrets target after unavailable upkeep")?
        }
        Err(error) => return Err(error),
    };
    snapshot(store_snapshot, collection)
}

/// Publish one immutable version to the source collection.
///
/// The adding signer is the new resource's delivery root and first recipient.
/// Generic collection admission independently decides whether this commit is
/// in the view; authoring an envelope does not grant collection WRITE or READ.
pub fn add_secret<S>(
    store: &mut S,
    signing_key: &SigningKey,
    collection: SecretsCollection,
    name: &str,
    plaintext: &[u8],
    created_at: IntervalValue,
) -> Result<triblespace::core::id::Id>
where
    S: Store + CollectionStoreExt,
{
    let sealed = super::resource::seal_version(
        signing_key,
        name,
        plaintext,
        created_at,
        crate::record::Delivery::Own,
    )?;
    let secret = sealed.secret;
    store
        .commit(collection.source, signing_key, sealed.fragment)
        .map_err(|error| anyhow!("publish encrypted secret version: {error}"))?;
    Ok(secret)
}

/// Publish a structured item and all its ciphertext dependencies in one COMMIT.
pub fn add_item<S>(
    store: &mut S,
    signing_key: &SigningKey,
    collection: SecretsCollection,
    public_label: &str,
    input: super::item::ItemInput<'_>,
    created_at: IntervalValue,
) -> Result<triblespace::core::id::Id>
where
    S: Store + CollectionStoreExt,
{
    let sealed = super::item::prepare(
        signing_key,
        public_label,
        input,
        created_at,
        crate::record::Delivery::Own,
    )?;
    let secret = sealed.secret;
    store
        .commit(collection.source, signing_key, sealed.fragment)
        .map_err(|error| anyhow!("publish encrypted structured item: {error}"))?;
    Ok(secret)
}

/// Add missing envelopes across every secret in one policy boundary.
///
/// The supplied snapshot fixes both the secrets and self-contained key-delivery
/// proofs to inspect. Concurrent grants and secrets wait for the next additive
/// maintenance call. `now` is the caller's explicit delivery evaluation time,
/// independent of when that storage observation was acquired.
pub fn maintain_recipient_envelopes<S, R>(
    store: &mut S,
    signing_key: &SigningKey,
    secrets: &SecretsSnapshot<R>,
    collection: SecretsCollection,
    holder: &SigningKey,
    now: Epoch,
) -> Result<usize>
where
    S: Store + CollectionStoreExt,
    R: BlobStoreGet + CapabilityProofRead + KeyedProofRead,
{
    maintain_selected_recipient_envelopes(store, signing_key, secrets, collection, holder, &[], now)
}

/// Maintain only the selected versions/resources; an empty selection visits
/// every bound resource this holder can open. Other writers' secrets and legacy
/// unbound envelopes remain untouched rather than failing the whole pass.
///
/// Delivery proofs are read from the whole local store. Another host receives
/// them by grant gossip when it takes part in R (a root of R or a key named on
/// a grant over R), whichever collection declares the version; a replica of
/// this collection's records alone holds no proof over R and delivers nothing
/// until one arrives.
pub fn maintain_selected_recipient_envelopes<S, R>(
    store: &mut S,
    signing_key: &SigningKey,
    secrets: &SecretsSnapshot<R>,
    collection: SecretsCollection,
    holder: &SigningKey,
    selected: &[SecretTarget],
    now: Epoch,
) -> Result<usize>
where
    S: Store + CollectionStoreExt,
    R: BlobStoreGet + CapabilityProofRead + KeyedProofRead,
{
    let (fragment, count) =
        prepare_recipient_envelopes(secrets, collection, holder, selected, now)?;
    if count == 0 {
        return Ok(0);
    }
    store
        .commit(collection.source, signing_key, fragment)
        .map_err(|error| anyhow!("publish additive recipient envelopes: {error}"))?;
    Ok(count)
}

/// Compute missing wraps under the existing resource policies. The holder
/// opens envelopes only. The caller publishes this fragment to the same
/// collection with its own admitted writer, skipping an empty result.
pub fn prepare_recipient_envelopes<R>(
    secrets: &SecretsSnapshot<R>,
    collection: SecretsCollection,
    holder: &SigningKey,
    selected: &[SecretTarget],
    now: Epoch,
) -> Result<(triblespace::core::trible::Fragment, usize)>
where
    R: BlobStoreGet + CapabilityProofRead + KeyedProofRead,
{
    if secrets.collection() != collection.handle() {
        bail!("Secrets snapshot belongs to a different collection");
    }
    let Some(facts) = secrets.facts() else {
        return Ok((triblespace::core::trible::Fragment::empty(), 0));
    };
    let secret_ids = find!(
        id: triblespace::core::id::Id,
        pattern!(facts, [{
            ?id @ triblespace::core::metadata::tag: super::schema::KIND_SECRET,
        }])
    )
    .chain(find!(id: triblespace::core::id::Id,
        pattern!(facts, [{ ?id @ triblespace::core::metadata::tag: super::schema::KIND_ITEM_VERSION }])))
    .collect::<std::collections::BTreeSet<_>>();
    let mut fragment = triblespace::core::trible::Fragment::empty();
    let mut count = 0usize;
    for secret in secret_ids {
        for binding in
            super::envelope::recover_all(secrets.store_snapshot(), facts, secret, holder)?
        {
            if !selected.is_empty()
                && !selected.iter().any(|target| match target {
                    SecretTarget::Secret(id) => *id == secret,
                    SecretTarget::Resource(handle) => *handle == binding.resource,
                })
            {
                continue;
            }
            let recipients =
                super::resource::recipients(secrets.store_snapshot(), facts, &binding, now)?;
            let envelopes =
                super::envelope::missing(secrets.store_snapshot(), facts, &binding, recipients)?;
            count += envelopes.recipients.len();
            fragment += envelopes.fragment;
        }
    }
    Ok((fragment, count))
}

/// The colony vault of one Secrets collection: found in the observed facts,
/// or prepared (not yet published) when absent.
pub struct ColonyVault {
    pub resource: CollectionHandle,
    /// The vault's descriptor and public entity, when no colony vault was
    /// found. Publish it in the same commit as its first member. Concurrent
    /// preparation on several hosts yields identical bytes.
    pub created: Option<triblespace::core::trible::Fragment>,
}

/// Find or prepare the colony vault: a vault whose key-delivery policy is
/// this collection's own READ policy, so every host that may replicate the
/// collection is also a delivery recipient of its members.
///
/// Works uniformly for both legacy Ed25519 Secrets collections and keyed
/// ML-DSA-44 Secrets collections. Finding is a query over vault entities in
/// the observed collection whose descriptor carries the colony marker and
/// exactly this policy, never a lookup of a computed handle. Duplicates are
/// allowed; the smallest handle wins. An Open READ policy names no finite
/// recipients and is refused.
pub fn colony_vault<R: BlobStoreGet>(
    secrets: &SecretsSnapshot<R>,
    collection: SecretsCollection,
) -> Result<ColonyVault> {
    if secrets.collection() != collection.handle() {
        bail!("Secrets snapshot belongs to a different collection");
    }
    if let Some(desc) =
        super::key_binding::read_descriptor(secrets.store_snapshot(), collection.handle())
    {
        if super::key_binding::descriptor_has_ml_dsa_44_bindings(&desc) {
            let policy = super::resource::keyed_colony_policy(
                secrets.store_snapshot(),
                collection.handle(),
            )?;
            if let Some(resource) = secrets.facts().and_then(|facts| {
                super::resource::find_keyed_colony_vault(secrets.store_snapshot(), facts, &policy)
            }) {
                return Ok(ColonyVault {
                    resource,
                    created: None,
                });
            }
            let vault = super::resource::keyed_colony_vault(secrets.store_snapshot(), &policy)?;
            return Ok(ColonyVault {
                resource: vault.resource,
                created: Some(vault.fragment),
            });
        }
    }
    let read = collection
        .source
        .policy(secrets.store_snapshot())
        .map_err(|error| anyhow!("read the Secrets collection's READ policy: {error}"))?;
    let policy = super::resource::colony_policy(read.read())?;
    if let Some(resource) = secrets.facts().and_then(|facts| {
        super::resource::find_colony_vault(secrets.store_snapshot(), facts, &policy)
    }) {
        return Ok(ColonyVault {
            resource,
            created: None,
        });
    }
    let vault = super::resource::colony_vault(&policy);
    Ok(ColonyVault {
        resource: vault.resource,
        created: Some(vault.fragment),
    })
}

/// Receipt in the error of a colony add whose version was published but
/// whose delivery (or the observation before it) failed. The version is
/// final; `maintain` completes delivery. Recover it with
/// `error.downcast_ref::<CommittedUndelivered>()`.
#[derive(Clone, Copy, Debug)]
pub struct CommittedUndelivered {
    pub secret: triblespace::core::id::Id,
    pub vault: CollectionHandle,
}

impl std::fmt::Display for CommittedUndelivered {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "version {:x} was committed into colony vault blake3:{}, but its delivery did not \
             complete; run `secrets maintain --secret {:x}`",
            self.secret,
            self.vault
                .raw
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>(),
            self.secret
        )
    }
}

/// One version sealed into the colony vault and delivered right after.
#[derive(Clone, Copy, Debug)]
pub struct ColonyAdd {
    pub secret: triblespace::core::id::Id,
    pub vault: CollectionHandle,
    /// Envelopes added for the vault's other recipients after the commit.
    pub delivered: usize,
}

/// Seal into the colony vault (creating it in the same commit when absent)
/// together with the version's own descriptor, publish via `publish`, then
/// wrap the new DEK for every recipient the vault admits. When `keyed_signer`
/// is supplied, also ensures the author's ML-DSA-44 encryption-key binding is
/// published in the same commit so peers can wrap to this host.
#[allow(clippy::too_many_arguments)]
pub fn seal_into_colony_with<C, R>(
    ctx: &mut C,
    holder: &SigningKey,
    keyed_signer: Option<&Signer>,
    collection: SecretsCollection,
    mut observe: impl FnMut(&mut C) -> Result<SecretsSnapshot<R>>,
    mut publish: impl FnMut(&mut C, triblespace::core::trible::Fragment) -> Result<()>,
    now: Epoch,
    seal: impl FnOnce(&SealOwner, super::record::Delivery) -> Result<super::SealedVersion>,
) -> Result<ColonyAdd>
where
    R: BlobStoreGet + CapabilityProofRead + KeyedProofRead,
{
    let before = observe(ctx)?;
    let vault = colony_vault(&before, collection)?;
    let binding_fragment = match keyed_signer {
        Some(signer) => super::key_binding::ensure_binding(
            before.store_snapshot(),
            before.facts(),
            signer,
            holder.verifying_key(),
        )?
        .map(|(_, frag)| frag),
        None => None,
    };
    drop(before);
    let owner = match keyed_signer {
        Some(signer) => SealOwner::Keyed {
            public_key: signer.public_key(),
            encryption_key: holder.verifying_key(),
        },
        None => SealOwner::Legacy(holder.verifying_key()),
    };
    // The shape adopt leaves: an own descriptor binding, so one version can
    // still be granted by itself, plus the colony-vault binding.
    let sealed = seal(&owner, super::record::Delivery::OwnAndVault(vault.resource))?;
    let secret = sealed.secret;
    let mut fragment = sealed.fragment;
    if let Some(created) = vault.created {
        fragment += created;
    }
    if let Some(binding_frag) = binding_fragment {
        fragment += binding_frag;
    }
    publish(ctx, fragment).context("publish encrypted colony version")?;
    let receipt = CommittedUndelivered {
        secret,
        vault: vault.resource,
    };
    let observed = observe(ctx).context(receipt)?;
    let (envelopes, delivered) = prepare_recipient_envelopes(
        &observed,
        collection,
        holder,
        &[SecretTarget::Secret(secret)],
        now,
    )
    .context(receipt)?;
    drop(observed);
    if delivered != 0 {
        publish(ctx, envelopes)
            .context("publish additive recipient envelopes")
            .context(receipt)?;
    }
    Ok(ColonyAdd {
        secret,
        vault: vault.resource,
        delivered,
    })
}

fn seal_into_colony<S, R>(
    store: &mut S,
    signing_key: &SigningKey,
    collection: SecretsCollection,
    observe: impl FnMut(&mut S) -> Result<SecretsSnapshot<R>>,
    now: Epoch,
    seal: impl FnOnce(super::record::Delivery) -> Result<super::SealedVersion>,
) -> Result<ColonyAdd>
where
    S: Store + CollectionStoreExt,
    R: BlobStoreGet + CapabilityProofRead + KeyedProofRead,
{
    seal_into_colony_with(
        store,
        signing_key,
        None,
        collection,
        observe,
        |store, fragment| {
            store
                .commit(collection.source, signing_key, fragment)
                .map_err(|error| anyhow!("commit colony secret fragment: {error}"))?;
            Ok(())
        },
        now,
        |_, delivery| seal(delivery),
    )
}

/// Publish one raw version into the colony vault with caller-supplied commit
/// signing (legacy or keyed ML-DSA-44) and deliver it at once.
#[allow(clippy::too_many_arguments)]
pub fn add_secret_to_colony_with<C, R>(
    ctx: &mut C,
    holder: &SigningKey,
    keyed_signer: Option<&Signer>,
    collection: SecretsCollection,
    observe: impl FnMut(&mut C) -> Result<SecretsSnapshot<R>>,
    publish: impl FnMut(&mut C, triblespace::core::trible::Fragment) -> Result<()>,
    name: &str,
    plaintext: &[u8],
    created_at: IntervalValue,
    now: Epoch,
) -> Result<ColonyAdd>
where
    R: BlobStoreGet + CapabilityProofRead + KeyedProofRead,
{
    seal_into_colony_with(
        ctx,
        holder,
        keyed_signer,
        collection,
        observe,
        publish,
        now,
        |owner, delivery| {
            super::resource::seal_version_as(owner, name, plaintext, created_at, delivery)
        },
    )
}

/// Publish one raw version into the colony vault and deliver it at once.
#[allow(clippy::too_many_arguments)]
pub fn add_secret_to_colony<S, R>(
    store: &mut S,
    signing_key: &SigningKey,
    collection: SecretsCollection,
    observe: impl FnMut(&mut S) -> Result<SecretsSnapshot<R>>,
    name: &str,
    plaintext: &[u8],
    created_at: IntervalValue,
    now: Epoch,
) -> Result<ColonyAdd>
where
    S: Store + CollectionStoreExt,
    R: BlobStoreGet + CapabilityProofRead + KeyedProofRead,
{
    seal_into_colony(store, signing_key, collection, observe, now, |delivery| {
        super::resource::seal_version(signing_key, name, plaintext, created_at, delivery)
    })
}

/// Publish one structured item into the colony vault with caller-supplied
/// commit signing (legacy or keyed ML-DSA-44) and deliver it at once.
#[allow(clippy::too_many_arguments)]
pub fn add_item_to_colony_with<C, R>(
    ctx: &mut C,
    holder: &SigningKey,
    keyed_signer: Option<&Signer>,
    collection: SecretsCollection,
    observe: impl FnMut(&mut C) -> Result<SecretsSnapshot<R>>,
    publish: impl FnMut(&mut C, triblespace::core::trible::Fragment) -> Result<()>,
    public_label: &str,
    input: super::item::ItemInput<'_>,
    created_at: IntervalValue,
    now: Epoch,
) -> Result<ColonyAdd>
where
    R: BlobStoreGet + CapabilityProofRead + KeyedProofRead,
{
    seal_into_colony_with(
        ctx,
        holder,
        keyed_signer,
        collection,
        observe,
        publish,
        now,
        |owner, delivery| super::item::prepare_as(owner, public_label, input, created_at, delivery),
    )
}

/// Publish one structured item into the colony vault and deliver it at once.
#[allow(clippy::too_many_arguments)]
pub fn add_item_to_colony<S, R>(
    store: &mut S,
    signing_key: &SigningKey,
    collection: SecretsCollection,
    observe: impl FnMut(&mut S) -> Result<SecretsSnapshot<R>>,
    public_label: &str,
    input: super::item::ItemInput<'_>,
    created_at: IntervalValue,
    now: Epoch,
) -> Result<ColonyAdd>
where
    S: Store + CollectionStoreExt,
    R: BlobStoreGet + CapabilityProofRead + KeyedProofRead,
{
    seal_into_colony(store, signing_key, collection, observe, now, |delivery| {
        super::item::prepare(signing_key, public_label, input, created_at, delivery)
    })
}

/// Publish one request into this collection. Returns its id.
pub fn declare_request<S>(
    store: &mut S,
    signing_key: &SigningKey,
    collection: SecretsCollection,
    input: super::request::RequestInput<'_>,
) -> Result<triblespace::core::id::Id>
where
    S: Store + CollectionStoreExt,
{
    let (id, fragment) = super::request::declare(collection.handle(), input)?;
    store
        .commit(collection.source, signing_key, fragment)
        .map_err(|error| anyhow!("publish secret request: {error}"))?;
    Ok(id)
}

/// The outcome of saving a request. `reused` means an earlier save already
/// fulfilled it and nothing was written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fulfilment {
    pub items: Vec<triblespace::core::id::Id>,
    pub reused: bool,
    pub delivered: usize,
}

/// Save one request: one structured item in the colony vault, and in the
/// same commit the fact that it fulfils the request. Idempotent per request:
/// when this view already shows a fulfilment, nothing is written and the
/// existing item ids are returned. Refuses a lagging view, a declined
/// request, another destination, unknown or repeated field values, and a
/// missing required value, a request naming another workspace than
/// `workspace` (the selected one), and fields other than `expected_fields` (the
/// field ids the form showed, in order). No value is echoed in any error.
/// Save one request into the colony vault using caller-supplied commit signing
/// (legacy or keyed ML-DSA-44).
#[allow(clippy::too_many_arguments)]
pub fn fulfil_request_in_colony_with<C, R>(
    ctx: &mut C,
    holder: &SigningKey,
    keyed_signer: Option<&Signer>,
    collection: SecretsCollection,
    mut observe: impl FnMut(&mut C) -> Result<SecretsSnapshot<R>>,
    publish: impl FnMut(&mut C, triblespace::core::trible::Fragment) -> Result<()>,
    request: triblespace::core::id::Id,
    workspace: Option<triblespace::core::id::Id>,
    expected_fields: &[triblespace::core::id::Id],
    values: &[super::request::ProvidedValue<'_>],
    added: &[super::request::AddedField<'_>],
    by: Option<triblespace::core::id::Id>,
    created_at: IntervalValue,
    now: Epoch,
) -> Result<Fulfilment>
where
    R: BlobStoreGet + CapabilityProofRead + KeyedProofRead,
{
    let view = observe(ctx)?;
    if !view.lag().is_current() {
        bail!(
            "the Secrets view lags its source ({}); retry once it is current",
            view.lag()
        );
    }
    let facts = view
        .facts()
        .ok_or_else(|| anyhow!("request {request:X} is not in this collection's view"))?;
    let existing = super::request::fulfilments(facts, request);
    if !existing.is_empty() {
        return Ok(Fulfilment {
            items: existing,
            reused: true,
            delivered: 0,
        });
    }
    let mut names = Vec::new();
    let (label, laid) = super::request::layout(
        facts,
        view.store_snapshot(),
        collection.handle(),
        request,
        workspace,
        expected_fields,
        values,
        added,
        &mut names,
    )?;
    drop(view);
    let added = seal_into_colony_with(
        ctx,
        holder,
        keyed_signer,
        collection,
        observe,
        publish,
        now,
        |owner, delivery| {
            let mut sealed =
                super::item::prepare_laid_out_as(owner, &label, &laid, created_at, delivery)?;
            sealed.fragment += super::request::fulfils_fragment(sealed.secret, request, by);
            Ok(sealed)
        },
    )?;
    Ok(Fulfilment {
        items: vec![added.secret],
        reused: false,
        delivered: added.delivered,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn fulfil_request_in_colony<S, R>(
    store: &mut S,
    signing_key: &SigningKey,
    collection: SecretsCollection,
    observe: impl FnMut(&mut S) -> Result<SecretsSnapshot<R>>,
    request: triblespace::core::id::Id,
    workspace: Option<triblespace::core::id::Id>,
    expected_fields: &[triblespace::core::id::Id],
    values: &[super::request::ProvidedValue<'_>],
    added: &[super::request::AddedField<'_>],
    by: Option<triblespace::core::id::Id>,
    created_at: IntervalValue,
    now: Epoch,
) -> Result<Fulfilment>
where
    S: Store + CollectionStoreExt,
    R: BlobStoreGet + CapabilityProofRead + KeyedProofRead,
{
    fulfil_request_in_colony_with(
        store,
        signing_key,
        None,
        collection,
        observe,
        |store, fragment| {
            store
                .commit(collection.source, signing_key, fragment)
                .map_err(|error| anyhow!("commit request fulfilment: {error}"))?;
            Ok(())
        },
        request,
        workspace,
        expected_fields,
        values,
        added,
        by,
        created_at,
        now,
    )
}

/// Save one request as a user-protected structured item (no node wrap, no
/// colony recipient delivery), with the fact that it fulfils the request in
/// the same commit. Enforces the same idempotency, freshness, destination,
/// workspace, field-set, and required-value checks as
/// [`fulfil_request_in_colony`]. No secret or passphrase is echoed in errors.
#[allow(clippy::too_many_arguments)]
pub fn fulfil_request_protected<S, R>(
    store: &mut S,
    signing_key: &SigningKey,
    collection: SecretsCollection,
    mut observe: impl FnMut(&mut S) -> Result<SecretsSnapshot<R>>,
    request: triblespace::core::id::Id,
    workspace: Option<triblespace::core::id::Id>,
    expected_fields: &[triblespace::core::id::Id],
    values: &[super::request::ProvidedValue<'_>],
    added: &[super::request::AddedField<'_>],
    by: Option<triblespace::core::id::Id>,
    created_at: IntervalValue,
    protection: super::protected::Protection<'_>,
) -> Result<Fulfilment>
where
    S: Store + CollectionStoreExt,
    R: BlobStoreGet + CapabilityProofRead,
{
    fulfil_protected_with(
        observe(store)?,
        collection,
        request,
        workspace,
        expected_fields,
        values,
        added,
        by,
        created_at,
        protection,
        |sealed| {
            store
                .commit(collection.source, signing_key, sealed.fragment)
                .map_err(|error| anyhow!("publish protected secret request fulfilment: {error}"))?;
            Ok(())
        },
    )
}

/// Validate and seal a protected reply against one observation. The caller
/// signs the complete fragment in the selected collection, only on first save.
#[allow(clippy::too_many_arguments)]
pub fn fulfil_protected_with<R: BlobStoreGet>(
    view: SecretsSnapshot<R>,
    collection: SecretsCollection,
    request: triblespace::core::id::Id,
    workspace: Option<triblespace::core::id::Id>,
    expected_fields: &[triblespace::core::id::Id],
    values: &[super::request::ProvidedValue<'_>],
    added: &[super::request::AddedField<'_>],
    by: Option<triblespace::core::id::Id>,
    created_at: IntervalValue,
    protection: super::protected::Protection<'_>,
    publish: impl FnOnce(super::SealedVersion) -> Result<()>,
) -> Result<Fulfilment> {
    if !view.lag().is_current() {
        bail!(
            "the Secrets view lags its source ({}); retry once it is current",
            view.lag()
        );
    }
    let facts = view
        .facts()
        .ok_or_else(|| anyhow!("request {request:X} is not in this collection's view"))?;
    let existing = super::request::fulfilments(facts, request);
    if !existing.is_empty() {
        return Ok(Fulfilment {
            items: existing,
            reused: true,
            delivered: 0,
        });
    }
    let mut names = Vec::new();
    let (label, laid) = super::request::layout(
        facts,
        view.store_snapshot(),
        collection.handle(),
        request,
        workspace,
        expected_fields,
        values,
        added,
        &mut names,
    )?;
    drop(view);
    let mut sealed = super::protected::prepare_laid_out(&label, &laid, created_at, protection)?;
    sealed.fragment += super::request::fulfils_fragment(sealed.secret, request, by);
    let item = sealed.secret;
    publish(sealed)?;
    Ok(Fulfilment {
        items: vec![item],
        reused: false,
        delivered: 0,
    })
}

/// Durably decline one request. Refuses a fulfilled one; declining twice
/// writes the same intrinsic facts again.
pub fn decline_request<S, R>(
    store: &mut S,
    signing_key: &SigningKey,
    collection: SecretsCollection,
    mut observe: impl FnMut(&mut S) -> Result<SecretsSnapshot<R>>,
    request: triblespace::core::id::Id,
    by: Option<triblespace::core::id::Id>,
) -> Result<()>
where
    S: Store + CollectionStoreExt,
    R: BlobStoreGet + CapabilityProofRead,
{
    let view = observe(store)?;
    let fragment = checked_decline(&view, collection, request, by)?;
    drop(view);
    store
        .commit(collection.source, signing_key, fragment)
        .map_err(|error| anyhow!("publish request decline: {error}"))?;
    Ok(())
}

/// Prepare a decline only for a request in the selected destination that
/// has no visible fulfilment. The publisher supplies its own signing scheme.
pub fn checked_decline<R>(
    view: &SecretsSnapshot<R>,
    collection: SecretsCollection,
    request: triblespace::core::id::Id,
    by: Option<triblespace::core::id::Id>,
) -> Result<super::Fragment> {
    let facts = view
        .facts()
        .ok_or_else(|| anyhow!("request {request:X} is not in this collection's view"))?;
    let rows: Vec<_> = super::request::requests(facts, None)
        .into_iter()
        .filter(|row| row.id == request)
        .collect();
    if rows.is_empty() {
        bail!("request {request:X} is not in this collection's view");
    }
    if rows
        .iter()
        .any(|row| row.destination != collection.handle())
    {
        bail!("request {request:X} names another destination than this collection");
    }
    if !super::request::fulfilments(facts, request).is_empty() {
        bail!("request {request:X} is already fulfilled");
    }
    Ok(super::request::decline_fragment(request, by))
}

/// One existing version bound to the colony vault by adoption.
#[derive(Clone, Debug)]
pub struct Adoption {
    pub secret: triblespace::core::id::Id,
    pub body: super::BytesHandle,
    /// A structured item/record version rather than a raw secret.
    pub structured: bool,
    /// The public label, when its bytes are here. Never plaintext.
    pub name: Option<String>,
}

#[derive(Clone, Debug)]
pub struct ColonyAdoption {
    pub vault: CollectionHandle,
    /// The colony vault did not exist and was (or would be) created.
    pub vault_created: bool,
    pub adopted: Vec<Adoption>,
    /// Whether anything was published (false for a dry run).
    pub committed: bool,
    /// Envelopes added for the vault's recipients after the commit.
    pub delivered: usize,
    /// Versions left alone because what adoption must know about them could
    /// not be read, with the reason. Retry once the bytes are here.
    pub skipped: Vec<AdoptionSkip>,
}

/// One version adoption declined to judge.
#[derive(Clone, Debug)]
pub struct AdoptionSkip {
    pub secret: triblespace::core::id::Id,
    pub reason: String,
}

/// Bind existing versions to the colony vault, keeping their version ids.
///
/// For every version this key opens through an ordinary node envelope, that
/// is not protected and not already bound to any vault, adoption adds a
/// second binding: an envelope for the same secret id, body and DEK bound to
/// the colony vault, plus the `resource_handle` fact naming it. The original
/// binding stays as it was. Versions in another vault (Care's) keep that
/// vault's audience. A version with any bound descriptor that cannot be read
/// is not judged: it is reported in `skipped` with the reason, never adopted.
/// With `commit` false there is no adoption commit and the plan is returned
/// (observing may still fetch or cache blobs). With `commit` true the
/// bindings are published in one commit and delivery maintenance runs for
/// the vault. A second run adopts nothing, because the holder's colony
/// binding is then present. Plaintext is never returned, but bodies are
/// decrypted internally to authenticate each recovered key.
/// Bind existing versions to the colony vault with caller-supplied commit
/// signing (legacy or keyed ML-DSA-44). On a keyed Secrets collection,
/// versions bound to a retired legacy colony vault are also eligible for
/// additive binding to the keyed colony vault while non-colony vaults (e.g.
/// Care) remain untouched.
#[allow(clippy::too_many_arguments)]
pub fn adopt_into_colony_with<C, R>(
    ctx: &mut C,
    holder: &SigningKey,
    keyed_signer: Option<&Signer>,
    collection: SecretsCollection,
    mut observe: impl FnMut(&mut C) -> Result<SecretsSnapshot<R>>,
    mut publish: impl FnMut(&mut C, triblespace::core::trible::Fragment) -> Result<()>,
    now: Epoch,
    commit: bool,
) -> Result<ColonyAdoption>
where
    R: BlobStoreGet + CapabilityProofRead + KeyedProofRead,
{
    use triblespace::core::capability::policy::resource_handle;
    use triblespace::core::id::{ExclusiveId, Id};
    use triblespace::core::metadata;
    use triblespace::macros::{entity, exists};

    let observed = observe(ctx)?;
    let vault = colony_vault(&observed, collection)?;
    let binding_fragment = match keyed_signer {
        Some(signer) => super::key_binding::ensure_binding(
            observed.store_snapshot(),
            observed.facts(),
            signer,
            holder.verifying_key(),
        )?
        .map(|(_, frag)| frag),
        None => None,
    };
    let mut report = ColonyAdoption {
        vault: vault.resource,
        vault_created: vault.created.is_some(),
        adopted: Vec::new(),
        committed: false,
        delivered: 0,
        skipped: Vec::new(),
    };
    let mut fragment = triblespace::core::trible::Fragment::empty();
    if let Some(facts) = observed.facts() {
        let reader = observed.store_snapshot();
        let raw =
            find!(id: Id, pattern!(facts, [{ ?id @ metadata::tag: super::schema::KIND_SECRET }]));
        let structured = find!(id: Id,
            pattern!(facts, [{ ?id @ metadata::tag: super::schema::KIND_ITEM_VERSION }]));
        let versions = raw
            .map(|id| (id, false))
            .chain(structured.map(|id| (id, true)))
            .collect::<std::collections::BTreeSet<_>>();
        for (secret, is_structured) in versions {
            if exists!(
                pattern!(facts, [{ secret @ super::schema::protected_envelope: _?envelope }])
            ) {
                continue;
            }
            let bindings = super::envelope::recover_all(reader, facts, secret, holder)?;
            if bindings.is_empty() {
                continue;
            }
            // Every bound descriptor must be read before judging: an
            // unreadable one may be a vault (Care's, or the colony vault
            // itself), and "unknown" must never read as "not in a vault".
            let mut in_vault = false;
            let mut unknown = None;
            for binding in &bindings {
                if binding.resource == vault.resource {
                    in_vault = true;
                    continue;
                }
                match super::resource::vault_status(reader, binding.resource) {
                    Ok(true) => {
                        let retired_colony = keyed_signer.is_some()
                            && super::resource::is_colony_vault_descriptor(
                                reader,
                                binding.resource,
                            );
                        if !retired_colony {
                            in_vault = true;
                        }
                    }
                    Ok(false) => {}
                    Err(error) => {
                        unknown.get_or_insert(format!(
                            "bound resource blake3:{} is unavailable ({error}); retry once it is here",
                            binding
                                .resource
                                .raw
                                .iter()
                                .map(|byte| format!("{byte:02x}"))
                                .collect::<String>()
                        ));
                    }
                }
            }
            if in_vault {
                continue;
            }
            if let Some(reason) = unknown {
                report.skipped.push(AdoptionSkip { secret, reason });
                continue;
            }
            let mut bodies = std::collections::BTreeSet::new();
            for binding in bindings {
                if !bodies.insert(binding.body) {
                    continue;
                }
                fragment += super::envelope::fragment(
                    &super::envelope::BoundKey {
                        secret,
                        body: binding.body,
                        resource: vault.resource,
                        dek: binding.dek,
                    },
                    holder.verifying_key().to_bytes(),
                )?;
                let name = if is_structured {
                    super::item::rows(facts)
                        .into_iter()
                        .find(|row| row.id == secret && row.body.raw == binding.body.raw)
                        .map(|row| row.name)
                } else {
                    super::secret_rows_for(facts, secret)
                        .into_iter()
                        .find(|row| row.body == binding.body)
                        .map(|row| row.name)
                };
                report.adopted.push(Adoption {
                    secret,
                    body: binding.body,
                    structured: is_structured,
                    name: name.and_then(|name| super::read_text(reader, name).ok()),
                });
            }
            fragment +=
                entity! { ExclusiveId::force_ref(&secret) @ resource_handle: vault.resource };
        }
    }
    drop(observed);
    if !commit {
        return Ok(report);
    }
    if !report.adopted.is_empty() {
        if let Some(created) = vault.created {
            fragment += created;
        }
        if let Some(binding_frag) = binding_fragment {
            fragment += binding_frag;
        }
        publish(ctx, fragment).context("publish colony adoption")?;
    } else {
        if let Some(binding_frag) = binding_fragment {
            publish(ctx, binding_frag).context("publish encryption-key binding")?;
        }
        report.vault_created = false;
    }
    report.committed = !report.adopted.is_empty();
    let vault_hex = vault
        .resource
        .raw
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let pending = if report.committed {
        format!(
            "adoption of {} version(s) into colony vault blake3:{vault_hex} was committed, but its \
             delivery did not complete; run `secrets maintain --resource {vault_hex}`",
            report.adopted.len()
        )
    } else {
        format!("colony delivery did not complete; run `secrets maintain --resource {vault_hex}`")
    };
    let observed = observe(ctx).context(pending.clone())?;
    let (envelopes, delivered) = prepare_recipient_envelopes(
        &observed,
        collection,
        holder,
        &[SecretTarget::Resource(vault.resource)],
        now,
    )
    .context(pending.clone())?;
    drop(observed);
    if delivered != 0 {
        publish(ctx, envelopes)
            .context("publish additive recipient envelopes")
            .context(pending)?;
    }
    report.delivered = delivered;
    Ok(report)
}

pub fn adopt_into_colony<S, R>(
    store: &mut S,
    signing_key: &SigningKey,
    collection: SecretsCollection,
    observe: impl FnMut(&mut S) -> Result<SecretsSnapshot<R>>,
    now: Epoch,
    commit: bool,
) -> Result<ColonyAdoption>
where
    S: Store + CollectionStoreExt,
    R: BlobStoreGet + CapabilityProofRead + KeyedProofRead,
{
    adopt_into_colony_with(
        store,
        signing_key,
        None,
        collection,
        observe,
        |store, fragment| {
            store
                .commit(collection.source, signing_key, fragment)
                .map_err(|error| anyhow!("commit colony adoption fragment: {error}"))?;
            Ok(())
        },
        now,
        commit,
    )
}

#[cfg(test)]
#[path = "vault_tests.rs"]
mod vault_tests;

#[cfg(test)]
#[path = "keyed_tests.rs"]
mod keyed_tests;

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::convert::Infallible;

    use anybytes::Bytes;
    use dryoc::types::NewByteArray;
    use ed25519_dalek::VerifyingKey;
    use hifitime::Epoch;
    use rand_core::OsRng;
    use triblespace::core::blob::encodings::UnknownBlob;
    use triblespace::core::blob::{Blob, BlobEncoding, IntoBlob};
    use triblespace::core::capability::{CapabilityProof, CapabilityResource};
    use triblespace::core::collection::{
        grant_collection_capability, grant_collection_read, grant_collection_write,
        write_capability, AdmissionPolicy, CollectionCommit, CollectionData, CollectionPolicy,
        CollectionRead, CollectionRecord, CollectionStore,
    };
    use triblespace::core::inline::encodings::hash::Handle;
    use triblespace::core::inline::{Inline, InlineEncoding};
    use triblespace::core::metadata;
    use triblespace::core::repo::memoryrepo::{MemoryRepo, MemoryRepoSnapshot};
    use triblespace::core::repo::{
        BlobStoreList, BlobStorePut, CapabilityProofStore, SnapshotSource, WantRead,
    };
    use triblespace::prelude::TryToInline;

    use super::super::resource::{self, DeliveryLimits, SecretTarget};
    use super::super::{key_delivery_capability, seal_version};
    use super::*;

    fn at(second: i64) -> IntervalValue {
        let epoch = Epoch::from_unix_seconds(second as f64);
        (epoch, epoch).try_to_inline().unwrap()
    }

    fn direct_policy(key: VerifyingKey) -> CollectionPolicy {
        CollectionPolicy::new(AdmissionPolicy::direct(key), AdmissionPolicy::direct(key))
            .with_capability(
                super::super::key_delivery_definition(),
                AdmissionPolicy::direct(key),
            )
    }

    struct AcquiringStore {
        inner: MemoryRepo,
        offered: BTreeMap<CollectionData, Bytes>,
        acquired: Vec<CollectionData>,
    }

    impl AcquiringStore {
        fn for_host(host: VerifyingKey) -> Self {
            Self {
                inner: MemoryRepo::for_host(host),
                offered: BTreeMap::new(),
                acquired: Vec::new(),
            }
        }
    }

    impl SnapshotSource for AcquiringStore {
        type Snapshot = MemoryRepoSnapshot;
        type SnapshotError = Infallible;

        fn snapshot(&mut self) -> std::result::Result<Self::Snapshot, Self::SnapshotError> {
            self.inner.snapshot()
        }
    }

    impl BlobStorePut for AcquiringStore {
        type PutError = <MemoryRepo as BlobStorePut>::PutError;

        fn put<S, T>(&mut self, item: T) -> std::result::Result<Inline<Handle<S>>, Self::PutError>
        where
            S: BlobEncoding + 'static,
            T: IntoBlob<S>,
            Handle<S>: InlineEncoding,
        {
            self.inner.put(item)
        }
    }

    impl CollectionStore for AcquiringStore {
        type InsertError = <MemoryRepo as CollectionStore>::InsertError;

        fn insert(
            &mut self,
            record: CollectionRecord,
        ) -> std::result::Result<(), Self::InsertError> {
            self.inner.insert(record)
        }
    }

    impl CapabilityProofStore for AcquiringStore {
        type InsertError = <MemoryRepo as CapabilityProofStore>::InsertError;

        fn insert_proof(
            &mut self,
            proof: CapabilityProof,
        ) -> std::result::Result<(), Self::InsertError> {
            self.inner.insert_proof(proof)
        }
    }

    impl AsyncBlobStoreAcquire for AcquiringStore {
        type AcquireError = Infallible;

        fn acquire(
            &mut self,
            handle: Inline<Handle<UnknownBlob>>,
        ) -> impl std::future::Future<Output = std::result::Result<Option<Bytes>, Self::AcquireError>>
               + Send {
            let data = Handle::<UnknownBlob>::to_hash(handle);
            self.acquired.push(data);
            let bytes = self.offered.get(&data).cloned();
            if let Some(bytes) = &bytes {
                self.inner.put::<UnknownBlob, _>(bytes.clone()).unwrap();
            }
            std::future::ready(Ok(bytes))
        }
    }

    fn detached_secret_commit(
        collection: Collection<SimpleArchive>,
        signing_key: &SigningKey,
        name: &str,
        plaintext: &[u8],
        created_at: IntervalValue,
    ) -> (
        triblespace::core::id::Id,
        CollectionCommit,
        Vec<Blob<UnknownBlob>>,
    ) {
        let sealed =
            seal_version(name, plaintext, [signing_key.verifying_key()], created_at).unwrap();
        let secret = sealed.secret;
        let mut staging = MemoryRepo::default();
        staging
            .commit(collection, signing_key, sealed.fragment)
            .unwrap();
        let snapshot = staging.snapshot().unwrap();
        let commit = snapshot
            .records()
            .unwrap()
            .find_map(|record| match record.unwrap() {
                CollectionRecord::Commit(commit) => Some(commit),
                _ => None,
            })
            .expect("staging one fragment publishes one commit");
        let blobs = snapshot
            .blobs()
            .map(|info| {
                let info = info.unwrap();
                snapshot
                    .get(info.handle)
                    .expect("listed staging blob remains readable")
            })
            .collect();
        (secret, commit, blobs)
    }

    /// A replica believes only its own host's ATTACHes. Another key's
    /// attachments of a commit whose payload is not here read as nothing;
    /// the host attaches only nodes it holds, fetching nothing and recording
    /// no WANT, and once the payload arrives the host attaches the commit
    /// and reads it.
    #[test]
    fn a_replica_uses_only_its_hosts_attachments_and_attaches_once_the_payload_arrives() {
        pollster::block_on(async {
            let authority = SigningKey::generate(&mut OsRng);
            let writer = SigningKey::generate(&mut OsRng);
            let mut staging = MemoryRepo::for_host(writer.verifying_key());
            let collection = SecretsCollection::register(
                &mut staging,
                "attached-elsewhere",
                direct_policy(authority.verifying_key()),
            )
            .unwrap();
            let (secret, commit, blobs) = detached_secret_commit(
                collection.source(),
                &writer,
                "attached",
                b"resident attached value",
                at(40),
            );
            for blob in &blobs {
                staging.put::<UnknownBlob, _>(blob.clone()).unwrap();
            }
            staging.insert(CollectionRecord::Commit(commit)).unwrap();
            let source_grant = CapabilityProof::new(
                CapabilityResource::from(collection.handle()),
                &authority,
                write_capability(),
                writer.verifying_key(),
            );
            staging.insert_proof(source_grant.clone()).unwrap();
            let attached = collection.ensure(&mut staging, &writer).await.unwrap();
            assert!(snapshot(attached, collection).unwrap().contains(secret));

            // Replicate the writer's records, its ATTACHes among them, and its
            // attachments, but not the commit's payload.
            let realized = staging.snapshot().unwrap();
            let mut store = AcquiringStore::for_host(authority.verifying_key());
            for info in realized.blobs() {
                let info = info.unwrap();
                if Handle::<UnknownBlob>::to_hash(info.handle) != commit.data() {
                    store
                        .inner
                        .put::<UnknownBlob, _>(
                            realized.get::<Blob<UnknownBlob>, _>(info.handle).unwrap(),
                        )
                        .unwrap();
                }
            }
            for record in realized.records().unwrap() {
                store.inner.insert(record.unwrap()).unwrap();
            }
            store.insert_proof(source_grant).unwrap();
            let before = store.snapshot().unwrap();
            let records_before = before.records().unwrap().count();
            let read = snapshot(before, collection).unwrap();
            assert!(
                !read.contains(secret),
                "another key's ATTACHes are not used"
            );
            assert_eq!(
                read.lag(),
                SecretsLag {
                    succinct: 1,
                    rank9: 1
                }
            );

            let observed = ensure_and_snapshot(&mut store, collection, &authority)
                .await
                .unwrap();
            assert!(!observed.contains(secret));
            assert!(store.acquired.is_empty(), "nothing is fetched");
            assert_eq!(store.snapshot().unwrap().wants().unwrap().count(), 0);
            assert_eq!(
                store.snapshot().unwrap().records().unwrap().count(),
                records_before,
                "nothing is attached without the payload"
            );

            // The payload arrives, as sync would bring it.
            let payload = blobs
                .iter()
                .find(|blob| Handle::<UnknownBlob>::to_hash(blob.get_handle()) == commit.data())
                .expect("the staged commit's payload")
                .clone();
            store.inner.put::<UnknownBlob, _>(payload).unwrap();
            let observed = ensure_and_snapshot(&mut store, collection, &authority)
                .await
                .unwrap();
            assert!(observed.contains(secret));
            assert!(observed.lag().is_current());
            assert_eq!(observed.support().len(), 1);
        });
    }

    /// A key that is not the store's host cannot attach. Its read takes only
    /// the attachments present, leaves the unattached commit unread and
    /// publishes nothing; explicit maintenance by it names the mismatch, and
    /// the host's next pass attaches what it wrote.
    #[test]
    fn a_key_that_is_not_the_host_reads_only_what_is_attached_and_publishes_nothing() {
        pollster::block_on(async {
            let owner = SigningKey::generate(&mut OsRng);
            let writer = SigningKey::generate(&mut OsRng);
            let mut store = AcquiringStore::for_host(owner.verifying_key());
            let collection = SecretsCollection::register(
                &mut store,
                "reader-not-host",
                direct_policy(owner.verifying_key()),
            )
            .unwrap();
            let old = add_secret(&mut store, &owner, collection, "old", b"old", at(50)).unwrap();
            let warm = ensure_and_snapshot(&mut store, collection, &owner)
                .await
                .unwrap();
            let support = warm.support().clone();
            assert!(warm.lag().is_current());
            grant_collection_write(
                &mut store,
                collection.handle(),
                &owner,
                writer.verifying_key(),
            )
            .unwrap();
            let new = add_secret(&mut store, &writer, collection, "new", b"new", at(51)).unwrap();
            let records_before = store.snapshot().unwrap().records().unwrap().count();

            let observed = ensure_and_snapshot(&mut store, collection, &writer)
                .await
                .unwrap();
            assert!(observed.contains(old));
            assert!(!observed.contains(new), "not attached, so not read");
            // The support is what the facts stand for: only the attached
            // commit; the unattached one stays unread.
            assert!(support.is_subset(observed.support()).unwrap());
            assert_eq!(observed.support().len(), support.len());
            assert_eq!(
                observed.lag(),
                SecretsLag {
                    succinct: 1,
                    rank9: 1
                }
            );
            assert_eq!(
                store.snapshot().unwrap().records().unwrap().count(),
                records_before,
            );
            assert!(store.acquired.is_empty());

            let error = maintain_and_snapshot(&mut store, collection, &writer)
                .await
                .err()
                .expect("maintenance by a key that is not the host is refused");
            assert!(matches!(
                error.downcast_ref::<CollectionRealizationError>(),
                Some(CollectionRealizationError::HostMismatch { .. }),
            ));

            let hosted = ensure_and_snapshot(&mut store, collection, &owner)
                .await
                .unwrap();
            assert!(hosted.contains(new));
            assert!(hosted.lag().is_current());
        });
    }

    /// An own commit whose payload is not here has no attachment. The read
    /// still attaches what is present; nothing is fetched and no WANT is
    /// recorded. The commit is admitted all the same, so the read counts it
    /// as lag and a lookup of its secret says the view lags rather than that
    /// the secret does not exist.
    #[test]
    fn ordinary_read_attaches_what_is_present_when_an_own_payload_is_nowhere() {
        pollster::block_on(async {
            let owner = SigningKey::generate(&mut OsRng);
            let mut store = AcquiringStore::for_host(owner.verifying_key());
            let collection = SecretsCollection::register(
                &mut store,
                "missing-source-payload",
                direct_policy(owner.verifying_key()),
            )
            .unwrap();
            let (secret, commit, _) =
                detached_secret_commit(collection.source(), &owner, "cold", b"unavailable", at(60));
            store.insert(CollectionRecord::Commit(commit)).unwrap();

            let observed = ensure_and_snapshot(&mut store, collection, &owner)
                .await
                .unwrap();
            assert!(!observed.contains(secret));
            assert_eq!(
                observed.lag(),
                SecretsLag {
                    succinct: 1,
                    rank9: 1
                }
            );
            let error = observed.open(secret, &owner).unwrap_err().to_string();
            assert!(error.contains("lags its source"), "{error}");
            assert!(store.acquired.is_empty());
            assert_eq!(store.snapshot().unwrap().wants().unwrap().count(), 0);
        });
    }

    fn observed(
        store: &mut MemoryRepo,
        collection: SecretsCollection,
        owner: &SigningKey,
    ) -> SecretsSnapshot<MemoryRepoSnapshot> {
        drop(pollster::block_on(ensure_and_snapshot(store, collection, owner)).unwrap());
        snapshot(store.snapshot().unwrap(), collection).unwrap()
    }

    fn resource_of(
        secrets: &SecretsSnapshot<MemoryRepoSnapshot>,
        secret: triblespace::core::id::Id,
        holder: &SigningKey,
    ) -> CollectionHandle {
        super::super::envelope::recover(
            secrets.store_snapshot(),
            secrets.facts().unwrap(),
            secret,
            holder,
        )
        .unwrap()
        .into_iter()
        .next()
        .unwrap()
        .resource
    }

    #[test]
    fn collection_read_and_old_collection_delivery_grants_do_not_deliver_new_secrets() {
        let owner = SigningKey::generate(&mut OsRng);
        let bob = SigningKey::generate(&mut OsRng);
        let mut store = MemoryRepo::for_host(owner.verifying_key());
        let collection = SecretsCollection::register(
            &mut store,
            "secrets",
            direct_policy(owner.verifying_key()),
        )
        .unwrap();
        grant_collection_read(&mut store, collection.handle(), &owner, bob.verifying_key())
            .unwrap();
        grant_collection_capability(
            &mut store,
            collection.handle(),
            key_delivery_capability(),
            &owner,
            bob.verifying_key(),
        )
        .unwrap();
        let secret = add_secret(&mut store, &owner, collection, "token", b"value", at(1)).unwrap();
        let before = observed(&mut store, collection, &owner);
        assert_eq!(before.open(secret, &owner).unwrap(), b"value");
        assert!(before.open(secret, &bob).is_err());
        assert_eq!(
            maintain_recipient_envelopes(
                &mut store,
                &owner,
                &before,
                collection,
                &owner,
                Epoch::from_unix_seconds(10.0),
            )
            .unwrap(),
            0
        );
        assert!(collection
            .source()
            .reader_is_admitted(before.store_snapshot(), bob.verifying_key())
            .unwrap());
        resource::grant(
            &mut store,
            &owner,
            &before,
            SecretTarget::Secret(secret),
            bob.verifying_key(),
            DeliveryLimits::default(),
            false,
        )
        .unwrap();
        assert_eq!(
            maintain_recipient_envelopes(
                &mut store,
                &owner,
                &before,
                collection,
                &owner,
                Epoch::from_unix_seconds(10.0),
            )
            .unwrap(),
            0,
            "frozen AUTH frontier"
        );
        let current = observed(&mut store, collection, &owner);
        assert_eq!(
            maintain_recipient_envelopes(
                &mut store,
                &owner,
                &current,
                collection,
                &owner,
                Epoch::from_unix_seconds(11.0),
            )
            .unwrap(),
            1
        );
        let after = observed(&mut store, collection, &owner);
        assert_eq!(after.open(secret, &bob).unwrap(), b"value");
        assert_eq!(
            maintain_recipient_envelopes(
                &mut store,
                &owner,
                &after,
                collection,
                &owner,
                Epoch::from_unix_seconds(12.0),
            )
            .unwrap(),
            0
        );
        assert_eq!(
            super::super::secret_rows_for(before.facts().unwrap(), secret)[0].body,
            super::super::secret_rows_for(after.facts().unwrap(), secret)[0].body
        );
    }

    #[test]
    fn historical_collection_descriptor_and_open_replication_need_no_delivery_binding() {
        let owner = SigningKey::generate(&mut OsRng);
        let mut store = MemoryRepo::for_host(owner.verifying_key());
        let source = store
            .collection(
                "historical",
                CollectionPolicy::new(
                    AdmissionPolicy::Open,
                    AdmissionPolicy::direct(owner.verifying_key()),
                ),
            )
            .unwrap();
        let handle = source.handle();
        let collection = SecretsCollection::from_source(&mut store, source).unwrap();
        assert_eq!(collection.handle(), handle);
        let secret =
            add_secret(&mut store, &owner, collection, "token", b"private", at(2)).unwrap();
        assert_eq!(
            observed(&mut store, collection, &owner)
                .open(secret, &owner)
                .unwrap(),
            b"private"
        );
    }

    #[test]
    fn legacy_envelopes_open_but_cannot_infer_new_delivery_roots() {
        let owner = SigningKey::generate(&mut OsRng);
        let bob = SigningKey::generate(&mut OsRng);
        let mut store = MemoryRepo::for_host(owner.verifying_key());
        let collection =
            SecretsCollection::register(&mut store, "legacy", direct_policy(owner.verifying_key()))
                .unwrap();
        let sealed = seal_version(
            "old",
            b"already delivered",
            [owner.verifying_key(), bob.verifying_key()],
            at(3),
        )
        .unwrap();
        let secret = sealed.secret;
        store
            .commit(collection.source(), &owner, sealed.fragment)
            .unwrap();
        let current = observed(&mut store, collection, &owner);
        assert_eq!(current.open(secret, &bob).unwrap(), b"already delivered");
        assert_eq!(
            maintain_recipient_envelopes(
                &mut store,
                &owner,
                &current,
                collection,
                &owner,
                Epoch::from_unix_seconds(500.0),
            )
            .unwrap(),
            0
        );
        assert!(resource::grant(
            &mut store,
            &owner,
            &current,
            SecretTarget::Secret(secret),
            bob.verifying_key(),
            DeliveryLimits::default(),
            false
        )
        .is_err());
    }

    #[test]
    fn an_offline_commit_preserves_its_own_adding_signer_after_write_admission() {
        let owner = SigningKey::generate(&mut OsRng);
        let writer = SigningKey::generate(&mut OsRng);
        let mut store = MemoryRepo::for_host(owner.verifying_key());
        let collection = SecretsCollection::register(
            &mut store,
            "offline",
            direct_policy(owner.verifying_key()),
        )
        .unwrap();
        let secret =
            add_secret(&mut store, &writer, collection, "token", b"offline", at(3)).unwrap();
        assert!(!observed(&mut store, collection, &owner).contains(secret));
        grant_collection_write(
            &mut store,
            collection.handle(),
            &owner,
            writer.verifying_key(),
        )
        .unwrap();
        // Admitted to the source, the commit is a node of it like any other:
        // the host attaches it on its next read, and nobody needs WRITE on
        // the encodings.
        let after = observed(&mut store, collection, &owner);
        assert!(after.lag().is_current());
        assert_eq!(after.open(secret, &writer).unwrap(), b"offline");
        assert!(
            after.open(secret, &owner).is_err(),
            "collection owner is not every secret's recipient"
        );
        assert_eq!(
            maintain_recipient_envelopes(
                &mut store,
                &owner,
                &after,
                collection,
                &owner,
                Epoch::from_unix_seconds(10.0),
            )
            .unwrap(),
            0
        );
    }

    #[test]
    fn selected_maintenance_and_grants_do_not_cross_secret_versions() {
        let alice = SigningKey::generate(&mut OsRng);
        let bob = SigningKey::generate(&mut OsRng);
        let mut store = MemoryRepo::for_host(alice.verifying_key());
        let collection = SecretsCollection::register(
            &mut store,
            "selected",
            direct_policy(alice.verifying_key()),
        )
        .unwrap();
        let first = add_secret(&mut store, &alice, collection, "token", b"first", at(1)).unwrap();
        let second = add_secret(&mut store, &alice, collection, "token", b"second", at(2)).unwrap();
        let before = observed(&mut store, collection, &alice);
        for secret in [first, second] {
            resource::grant(
                &mut store,
                &alice,
                &before,
                SecretTarget::Secret(secret),
                bob.verifying_key(),
                DeliveryLimits::default(),
                false,
            )
            .unwrap();
        }
        let current = observed(&mut store, collection, &alice);
        assert_eq!(
            maintain_selected_recipient_envelopes(
                &mut store,
                &alice,
                &current,
                collection,
                &alice,
                &[SecretTarget::Secret(first)],
                Epoch::from_unix_seconds(10.0),
            )
            .unwrap(),
            1
        );
        let after = observed(&mut store, collection, &alice);
        assert_eq!(after.open(first, &bob).unwrap(), b"first");
        assert!(after.open(second, &bob).is_err());
        let resource = resource_of(&after, second, &alice);
        assert_eq!(
            maintain_selected_recipient_envelopes(
                &mut store,
                &alice,
                &after,
                collection,
                &alice,
                &[SecretTarget::Resource(resource)],
                Epoch::from_unix_seconds(10.0),
            )
            .unwrap(),
            1
        );
        let third = add_secret(&mut store, &alice, collection, "token", b"third", at(3)).unwrap();
        let current = observed(&mut store, collection, &alice);
        assert_eq!(
            maintain_recipient_envelopes(
                &mut store,
                &alice,
                &current,
                collection,
                &alice,
                Epoch::from_unix_seconds(10.0),
            )
            .unwrap(),
            0
        );
        assert!(current.open(third, &bob).is_err());
    }

    #[test]
    fn resource_delegation_needs_no_dek_and_ancestor_deadlines_limit_only_new_delivery() {
        let alice = SigningKey::generate(&mut OsRng);
        let bob = SigningKey::generate(&mut OsRng);
        let carol = SigningKey::generate(&mut OsRng);
        let dave = SigningKey::generate(&mut OsRng);
        let mut store = MemoryRepo::for_host(alice.verifying_key());
        let collection =
            SecretsCollection::register(&mut store, "expiry", direct_policy(alice.verifying_key()))
                .unwrap();
        let secret = add_secret(&mut store, &alice, collection, "token", b"kept", at(1)).unwrap();
        let before = observed(&mut store, collection, &alice);
        let resource = resource_of(&before, secret, &alice);
        resource::grant(
            &mut store,
            &alice,
            &before,
            SecretTarget::Secret(secret),
            bob.verifying_key(),
            DeliveryLimits {
                not_before: Some(Epoch::from_unix_seconds(50.0)),
                expires_at: Some(Epoch::from_unix_seconds(150.0)),
            },
            true,
        )
        .unwrap();
        let delegated = observed(&mut store, collection, &alice);
        assert!(delegated.open(secret, &bob).is_err());
        resource::grant(
            &mut store,
            &bob,
            &delegated,
            SecretTarget::Resource(resource),
            carol.verifying_key(),
            DeliveryLimits::default(),
            false,
        )
        .unwrap();
        let early = observed(&mut store, collection, &alice);
        assert_eq!(
            maintain_recipient_envelopes(
                &mut store,
                &alice,
                &early,
                collection,
                &alice,
                Epoch::from_unix_seconds(49.0),
            )
            .unwrap(),
            0
        );
        let expired = observed(&mut store, collection, &alice);
        assert_eq!(
            maintain_recipient_envelopes(
                &mut store,
                &alice,
                &expired,
                collection,
                &alice,
                Epoch::from_unix_seconds(150.0),
            )
            .unwrap(),
            0
        );
        let current = observed(&mut store, collection, &alice);
        assert_eq!(
            maintain_recipient_envelopes(
                &mut store,
                &alice,
                &current,
                collection,
                &alice,
                Epoch::from_unix_seconds(100.0),
            )
            .unwrap(),
            2
        );
        // A child without bounds cannot erase its parent's restriction.
        let later = observed(&mut store, collection, &alice);
        resource::grant(
            &mut store,
            &bob,
            &later,
            SecretTarget::Resource(resource),
            dave.verifying_key(),
            DeliveryLimits::default(),
            false,
        )
        .unwrap();
        let later = observed(&mut store, collection, &alice);
        assert_eq!(
            maintain_recipient_envelopes(
                &mut store,
                &alice,
                &later,
                collection,
                &alice,
                Epoch::from_unix_seconds(200.0),
            )
            .unwrap(),
            0
        );
        assert_eq!(later.open(secret, &bob).unwrap(), b"kept");
        assert_eq!(later.open(secret, &carol).unwrap(), b"kept");
        assert!(later.open(secret, &dave).is_err());
        assert!(!collection
            .source()
            .reader_is_admitted(later.store_snapshot(), bob.verifying_key())
            .unwrap());
        assert!(!collection
            .source()
            .writer_is_admitted(later.store_snapshot(), bob.verifying_key())
            .unwrap());
    }

    #[test]
    fn invocation_only_grant_cannot_delegate() {
        let alice = SigningKey::generate(&mut OsRng);
        let bob = SigningKey::generate(&mut OsRng);
        let carol = SigningKey::generate(&mut OsRng);
        let mut store = MemoryRepo::for_host(alice.verifying_key());
        let collection =
            SecretsCollection::register(&mut store, "invoke", direct_policy(alice.verifying_key()))
                .unwrap();
        let secret = add_secret(&mut store, &alice, collection, "token", b"value", at(1)).unwrap();
        let before = observed(&mut store, collection, &alice);
        let resource = resource_of(&before, secret, &alice);
        resource::grant(
            &mut store,
            &alice,
            &before,
            SecretTarget::Secret(secret),
            bob.verifying_key(),
            DeliveryLimits::default(),
            false,
        )
        .unwrap();
        let current = observed(&mut store, collection, &alice);
        assert!(resource::grant(
            &mut store,
            &bob,
            &current,
            SecretTarget::Resource(resource),
            carol.verifying_key(),
            DeliveryLimits::default(),
            false
        )
        .is_err());
    }

    #[test]
    fn arbitrary_policy_fact_and_self_rooted_descriptors_do_not_rebind_a_real_dek() {
        use crate::resource::retired::resource_collection;
        use triblespace::core::capability::policy::{resource_handle, resource_policy};
        use triblespace::prelude::*;
        let alice = SigningKey::generate(&mut OsRng);
        let attacker = SigningKey::generate(&mut OsRng);
        let mut store = MemoryRepo::for_host(alice.verifying_key());
        let collection =
            SecretsCollection::register(&mut store, "honest", direct_policy(alice.verifying_key()))
                .unwrap();
        let other = SecretsCollection::register(
            &mut store,
            "other",
            direct_policy(attacker.verifying_key()),
        )
        .unwrap();
        let secret = add_secret(
            &mut store,
            &alice,
            collection,
            "token",
            b"real secret",
            at(1),
        )
        .unwrap();
        let before = observed(&mut store, collection, &alice);
        let binding = super::super::envelope::recover(
            before.store_snapshot(),
            before.facts().unwrap(),
            secret,
            &alice,
        )
        .unwrap()
        .remove(0);
        let false_descriptor = entity! {
            metadata::tag: super::super::schema::KIND_SECRET_RESOURCE,
            super::super::schema::wrap_secret: secret,
            super::super::schema::secret_body: binding.body,
            resource_collection: other.handle(),
            resource_policy*: AdmissionPolicy::direct(attacker.verifying_key()).binding(key_delivery_capability()),
        };
        let false_resource = store
            .put::<SimpleArchive, _>(false_descriptor.facts().clone())
            .unwrap();
        let same_collection_descriptor = entity! {
            metadata::tag: super::super::schema::KIND_SECRET_RESOURCE,
            super::super::schema::wrap_secret: secret,
            super::super::schema::secret_body: binding.body,
            resource_collection: collection.handle(),
            resource_policy*: AdmissionPolicy::direct(attacker.verifying_key()).binding(key_delivery_capability()),
        };
        let same_collection_resource = store
            .put::<SimpleArchive, _>(same_collection_descriptor.facts().clone())
            .unwrap();
        grant_collection_write(
            &mut store,
            collection.handle(),
            &alice,
            attacker.verifying_key(),
        )
        .unwrap();
        store.commit(collection.source(), &attacker, entity! {
            ExclusiveId::force_ref(&secret) @ resource_handle*: [false_resource, same_collection_resource],
            resource_policy*: AdmissionPolicy::direct(attacker.verifying_key()).binding(key_delivery_capability()),
        }).unwrap();
        store
            .insert_proof(CapabilityProof::new(
                CapabilityResource::from(binding.resource),
                &attacker,
                key_delivery_capability(),
                attacker.verifying_key(),
            ))
            .unwrap();
        store
            .insert_proof(CapabilityProof::new(
                CapabilityResource::from(same_collection_resource),
                &attacker,
                key_delivery_capability(),
                attacker.verifying_key(),
            ))
            .unwrap();
        let current = observed(&mut store, collection, &alice);
        assert_eq!(
            maintain_recipient_envelopes(
                &mut store,
                &alice,
                &current,
                collection,
                &alice,
                Epoch::from_unix_seconds(10.0),
            )
            .unwrap(),
            0
        );
        assert!(current.open(secret, &attacker).is_err());
        // The attacker roots its own descriptors, so it may sign delivery for
        // them wherever they claim to live. That authority reaches no DEK.
        for own in [false_resource, same_collection_resource] {
            resource::grant(
                &mut store,
                &attacker,
                &current,
                SecretTarget::Resource(own),
                attacker.verifying_key(),
                DeliveryLimits::default(),
                false,
            )
            .unwrap();
        }
        for target in [
            SecretTarget::Resource(binding.resource),
            SecretTarget::Secret(secret),
        ] {
            assert!(resource::grant(
                &mut store,
                &attacker,
                &current,
                target,
                attacker.verifying_key(),
                DeliveryLimits::default(),
                false,
            )
            .is_err());
        }
        let current = observed(&mut store, collection, &alice);
        assert_eq!(
            maintain_recipient_envelopes(
                &mut store,
                &alice,
                &current,
                collection,
                &alice,
                Epoch::from_unix_seconds(10.0),
            )
            .unwrap(),
            0
        );
        assert!(current.open(secret, &attacker).is_err());
    }

    #[test]
    fn forged_well_shaped_recipient_wrap_does_not_suppress_delivery() {
        use triblespace::prelude::*;
        let alice = SigningKey::generate(&mut OsRng);
        let bob = SigningKey::generate(&mut OsRng);
        let mut store = MemoryRepo::for_host(alice.verifying_key());
        let collection = SecretsCollection::register(
            &mut store,
            "forged-wrap",
            direct_policy(alice.verifying_key()),
        )
        .unwrap();
        let secret = add_secret(&mut store, &alice, collection, "token", b"value", at(1)).unwrap();
        let before = observed(&mut store, collection, &alice);
        let binding = super::super::envelope::recover(
            before.store_snapshot(),
            before.facts().unwrap(),
            secret,
            &alice,
        )
        .unwrap()
        .remove(0);
        let false_binding = super::super::envelope::BoundKey {
            secret: binding.secret,
            body: binding.body,
            resource: binding.resource,
            dek: dryoc::dryocsecretbox::Key::gen(),
        };
        let fake =
            super::super::envelope::seal(&false_binding, bob.verifying_key().to_bytes()).unwrap();
        let fragment = super::super::recipient_wrap_fragment(
            genid().id,
            secret,
            bob.verifying_key().to_bytes(),
            fake,
        )
        .unwrap();
        store.commit(collection.source(), &alice, fragment).unwrap();
        resource::grant(
            &mut store,
            &alice,
            &before,
            SecretTarget::Secret(secret),
            bob.verifying_key(),
            DeliveryLimits::default(),
            false,
        )
        .unwrap();
        let current = observed(&mut store, collection, &alice);
        assert!(current.open(secret, &bob).is_err());
        assert_eq!(
            maintain_recipient_envelopes(
                &mut store,
                &alice,
                &current,
                collection,
                &alice,
                Epoch::from_unix_seconds(10.0),
            )
            .unwrap(),
            1
        );
        let after = observed(&mut store, collection, &alice);
        assert_eq!(after.open(secret, &bob).unwrap(), b"value");
        assert_eq!(
            maintain_recipient_envelopes(
                &mut store,
                &alice,
                &after,
                collection,
                &alice,
                Epoch::from_unix_seconds(10.0),
            )
            .unwrap(),
            0
        );
    }

    /// R names no collection. Carrying the version elsewhere, as adopt does,
    /// declares the same immutable R in a second collection; delivery there
    /// is decided by R's policy and the proofs over R, which reach every
    /// participant of R by grant gossip, whichever collection declares it.
    #[test]
    fn a_version_carried_into_another_collection_is_granted_and_maintained_there() {
        use crate::resource::retired::resource_collection;
        use triblespace::core::collection::migration::{carry, survey, Scope};
        use triblespace::prelude::*;
        let alice = SigningKey::generate(&mut OsRng);
        let bob = SigningKey::generate(&mut OsRng);
        let carol = SigningKey::generate(&mut OsRng);
        let mallory = SigningKey::generate(&mut OsRng);
        let reader = SigningKey::generate(&mut OsRng);
        let writer = SigningKey::generate(&mut OsRng);
        let delivery = SigningKey::generate(&mut OsRng);
        let mut store = MemoryRepo::for_host(alice.verifying_key());
        let private = SecretsCollection::register(
            &mut store,
            "private",
            direct_policy(alice.verifying_key()),
        )
        .unwrap();
        let shared =
            SecretsCollection::register(&mut store, "shared", direct_policy(alice.verifying_key()))
                .unwrap();
        grant_collection_read(&mut store, shared.handle(), &alice, reader.verifying_key()).unwrap();
        grant_collection_write(&mut store, shared.handle(), &alice, writer.verifying_key())
            .unwrap();
        grant_collection_capability(
            &mut store,
            shared.handle(),
            key_delivery_capability(),
            &alice,
            delivery.verifying_key(),
        )
        .unwrap();
        let secret = add_secret(&mut store, &alice, private, "token", b"moved", at(1)).unwrap();

        let snap = store.snapshot().unwrap();
        let carried = survey(
            &snap,
            &[private.handle()],
            shared.handle(),
            Some(alice.verifying_key()),
        )
        .unwrap();
        drop(snap);
        carry(
            &mut store,
            shared.handle(),
            &alice,
            &carried.net_new(Scope::Admitted),
        )
        .unwrap();

        let before = observed(&mut store, shared, &alice);
        let resource = resource_of(&before, secret, &alice);
        let facts: TribleSet = before.store_snapshot().get(resource).unwrap();
        assert!(
            !exists!(
                (home: Inline<inlineencodings::Handle<blobencodings::SimpleArchive>>),
                pattern!(&facts, [{ resource_collection: ?home }])
            ),
            "a new R names no collection"
        );

        resource::grant(
            &mut store,
            &alice,
            &before,
            SecretTarget::Secret(secret),
            bob.verifying_key(),
            DeliveryLimits::default(),
            true,
        )
        .unwrap();
        let current = observed(&mut store, shared, &alice);
        assert_eq!(
            maintain_recipient_envelopes(
                &mut store,
                &alice,
                &current,
                shared,
                &alice,
                Epoch::from_unix_seconds(10.0),
            )
            .unwrap(),
            1
        );
        let after = observed(&mut store, shared, &alice);
        assert_eq!(after.open(secret, &bob).unwrap(), b"moved");
        assert_eq!(
            maintain_recipient_envelopes(
                &mut store,
                &alice,
                &after,
                shared,
                &alice,
                Epoch::from_unix_seconds(10.0),
            )
            .unwrap(),
            0
        );

        // Delegation names R, wherever the version is declared.
        resource::grant(
            &mut store,
            &bob,
            &after,
            SecretTarget::Resource(resource),
            carol.verifying_key(),
            DeliveryLimits::default(),
            false,
        )
        .unwrap();
        let current = observed(&mut store, shared, &alice);
        assert_eq!(
            maintain_recipient_envelopes(
                &mut store,
                &alice,
                &current,
                shared,
                &alice,
                Epoch::from_unix_seconds(10.0),
            )
            .unwrap(),
            1
        );
        let after = observed(&mut store, shared, &alice);
        assert_eq!(after.open(secret, &carol).unwrap(), b"moved");

        // READ, WRITE and a collection-wide key-delivery grant on the second
        // collection are proofs over that collection, not over R.
        for key in [&reader, &writer, &delivery] {
            assert!(after.open(secret, key).is_err());
        }
        // Envelopes are written where maintenance ran; the home is untouched.
        assert!(observed(&mut store, private, &alice)
            .open(secret, &bob)
            .is_err());

        // A writer of the second collection seals its own DEK and body to
        // alice under another secret id while naming the genuine R. The S/H
        // binding keeps R's authority away from that version.
        let forged = genid().id;
        let dek = dryoc::dryocsecretbox::Key::gen();
        let nonce = dryoc::dryocsecretbox::Nonce::gen();
        let mut ciphertext = nonce.to_vec();
        ciphertext.extend_from_slice(
            &dryoc::dryocsecretbox::DryocSecretBox::encrypt_to_vecbox(b"forged", &nonce, &dek)
                .to_vec(),
        );
        let mut attack = Fragment::empty();
        let body = attack.put::<blobencodings::RawBytes, _>(ciphertext);
        let name = attack.put("token".to_owned());
        attack += super::super::secret_record(forged, name, body, at(2));
        attack += super::super::envelope::fragment(
            &super::super::envelope::BoundKey {
                secret: forged,
                body,
                resource,
                dek,
            },
            alice.verifying_key().to_bytes(),
        )
        .unwrap();
        store.commit(shared.source(), &writer, attack).unwrap();
        let attacked = observed(&mut store, shared, &alice);
        assert!(resource::grant(
            &mut store,
            &alice,
            &attacked,
            SecretTarget::Secret(forged),
            mallory.verifying_key(),
            DeliveryLimits::default(),
            false,
        )
        .is_err());
        assert_eq!(
            maintain_recipient_envelopes(
                &mut store,
                &alice,
                &attacked,
                shared,
                &alice,
                Epoch::from_unix_seconds(10.0),
            )
            .unwrap(),
            0
        );
        assert!(attacked.open(forged, &bob).is_err());
    }

    /// A version committed directly into one collection and no other.
    /// Delivery windows still apply, and a replica that holds only that
    /// collection's records has no proof over R until one arrives: it
    /// delivers nothing rather than guessing.
    #[test]
    fn a_version_declared_in_one_collection_keeps_its_window_and_needs_the_proofs() {
        let alice = SigningKey::generate(&mut OsRng);
        let bob = SigningKey::generate(&mut OsRng);
        let mut store = MemoryRepo::for_host(alice.verifying_key());
        let unrelated = SecretsCollection::register(
            &mut store,
            "unrelated",
            direct_policy(alice.verifying_key()),
        )
        .unwrap();
        let elsewhere = SecretsCollection::register(
            &mut store,
            "elsewhere",
            direct_policy(alice.verifying_key()),
        )
        .unwrap();
        let sealed = super::super::resource::seal_version(
            &alice,
            "token",
            b"declared",
            at(1),
            crate::record::Delivery::Own,
        )
        .unwrap();
        let secret = sealed.secret;
        store
            .commit(elsewhere.source(), &alice, sealed.fragment)
            .unwrap();
        let before = observed(&mut store, elsewhere, &alice);
        assert!(!observed(&mut store, unrelated, &alice).contains(secret));
        resource::grant(
            &mut store,
            &alice,
            &before,
            SecretTarget::Secret(secret),
            bob.verifying_key(),
            DeliveryLimits {
                not_before: Some(Epoch::from_unix_seconds(50.0)),
                expires_at: Some(Epoch::from_unix_seconds(150.0)),
            },
            false,
        )
        .unwrap();

        // A replica of every record and blob, without the proofs.
        let realized = store.snapshot().unwrap();
        let mut replica = MemoryRepo::for_host(alice.verifying_key());
        for info in realized.blobs() {
            let info = info.unwrap();
            replica
                .put::<UnknownBlob, _>(realized.get::<Blob<UnknownBlob>, _>(info.handle).unwrap())
                .unwrap();
        }
        for record in realized.records().unwrap() {
            replica.insert(record.unwrap()).unwrap();
        }
        let unproven = observed(&mut replica, elsewhere, &alice);
        assert_eq!(
            maintain_recipient_envelopes(
                &mut replica,
                &alice,
                &unproven,
                elsewhere,
                &alice,
                Epoch::from_unix_seconds(100.0),
            )
            .unwrap(),
            0
        );
        for proof in realized.proofs().unwrap() {
            replica.insert_proof(proof.unwrap()).unwrap();
        }
        let proven = observed(&mut replica, elsewhere, &alice);
        assert_eq!(
            maintain_recipient_envelopes(
                &mut replica,
                &alice,
                &proven,
                elsewhere,
                &alice,
                Epoch::from_unix_seconds(100.0),
            )
            .unwrap(),
            1
        );
        assert_eq!(
            observed(&mut replica, elsewhere, &alice)
                .open(secret, &bob)
                .unwrap(),
            b"declared"
        );

        for (instant, expected) in [(49.0, 0), (150.0, 0), (100.0, 1)] {
            let current = observed(&mut store, elsewhere, &alice);
            assert_eq!(
                maintain_recipient_envelopes(
                    &mut store,
                    &alice,
                    &current,
                    elsewhere,
                    &alice,
                    Epoch::from_unix_seconds(instant),
                )
                .unwrap(),
                expected,
                "delivery at t={instant}"
            );
        }
        assert_eq!(
            observed(&mut store, elsewhere, &alice)
                .open(secret, &bob)
                .unwrap(),
            b"declared"
        );
    }
}
