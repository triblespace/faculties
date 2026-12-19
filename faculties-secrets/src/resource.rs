//! Secret-specific authority carried by an immutable resource descriptor.
//!
//! Collection facts declare which resource a version uses, but never choose the
//! delivery policy for a recovered DEK: the opened envelope supplies R. A new R
//! names no collection; the grants over it reach every participant of R by
//! grant gossip, whichever collection declares the version.
//!
//! A vault is an R that binds no single version: its descriptor carries one
//! key-delivery policy, every version whose envelope binds it is a member,
//! and a grant over it covers every member. There is no vault key: each
//! member's DEK is still wrapped directly to each recipient.
//!
//! The colony vault is the vault whose policy is the Secrets collection's own
//! READ policy, so every host that replicates the collection can also open
//! what is sealed into it. Ordinary adds seal into it and also keep their own
//! direct(signer) descriptor, so a grant naming one version still works and
//! never widens to the vault. Its descriptor is
//! intrinsic, so every host prepares the same bytes. A delivered key cannot
//! be taken back: removing a host from the policy stops future delivery
//! only, and rotation (a new version) is the answer to a host that must lose
//! access.

use std::num::NonZeroUsize;

use triblespace::core::capability::keyed::{KeyedCapabilityProof, Principal};
use triblespace::core::capability::policy::{
    capability_handle, resource_handle, resource_policies, resource_policy, AdmissionPolicy,
    KIND_ADMISSION_POLICY_OPEN,
};
use triblespace::core::capability::{
    capability_action, capability_delegate_action, capability_quorum_authorized_subjects_if,
    CapabilityHandle, CapabilityProof, CapabilityProofId, CapabilityProofPrefix, CapabilityRequest,
    CapabilityResource, QuorumOutcome,
};
use triblespace::core::collection::successor::{
    decide_resource_action_if, ml_dsa_44_bindings, ml_dsa_44_grant_roots,
    ml_dsa_44_resource_bindings, quorum_binding,
};
use triblespace::core::collection::{descriptor as collection_descriptor, ACTION_READ};
use triblespace::core::repo::{
    BlobStorePut, CapabilityProofRead, CapabilityProofStore, KeyedProofRead, KeyedProofStore,
    SnapshotSource,
};
use triblespace::core::signing::{
    PublicKey, Signer, SigningPublicKey, SigningSignature, SCHEME_ML_DSA_44,
};

use super::*;
use crate::record::Delivery;
use crate::schema::{
    delivery_expires_at, delivery_not_before, ACTION_KEY_DELIVERY, KIND_SECRET_RESOURCE,
};

/// The retired routing backlink, which versions sealed before grant gossip
/// carry and nothing reads: declared for tests that write such an old R. It is
/// an anchored attribute, so anchor and encoding are its identity and this
/// declaration has the published attribute's id.
#[cfg(test)]
pub(crate) mod retired {
    use triblespace::macros::attributes;
    use triblespace::prelude::*;

    attributes! {
        "62E951EC3ABB7F9B7F123BB7DE2F9F99" as pub resource_collection: inlineencodings::Handle<blobencodings::SimpleArchive>;
    }
}

/// The selected immutable version, or its exact resource descriptor handle.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum SecretTarget {
    Secret(Id),
    Resource(CollectionHandle),
}

/// Restrictions on future delivery, not on possession of an existing envelope.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DeliveryLimits {
    pub not_before: Option<Epoch>,
    pub expires_at: Option<Epoch>,
}

impl DeliveryLimits {
    pub fn validate(self) -> Result<()> {
        if let (Some(start), Some(end)) = (self.not_before, self.expires_at) {
            if start >= end {
                bail!("delivery expiry must be later than not-before");
            }
        }
        Ok(())
    }

    pub fn definition(self, delegate: bool) -> Result<Fragment> {
        self.validate()?;
        let point = |epoch: Epoch| -> Result<IntervalValue> {
            (epoch, epoch)
                .try_to_inline()
                .map_err(|error| anyhow!("encode delivery instant: {error:?}"))
        };
        Ok(entity! {
            capability_action: ACTION_KEY_DELIVERY,
            capability_delegate_action?: delegate.then_some(ACTION_KEY_DELIVERY),
            delivery_not_before?: self.not_before.map(point).transpose()?,
            delivery_expires_at?: self.expires_at.map(point).transpose()?,
        })
    }
}

/// Who owns a newly sealed secret's own resource descriptor and receives its
/// initial envelope. Neither variant performs any Ed25519 signing: envelopes
/// use X25519 box sealing derived from `encryption_key`.
#[derive(Clone)]
pub enum SealOwner {
    /// Legacy Ed25519-rooted resource descriptor; initial envelope wrapped to
    /// the same Ed25519 key.
    Legacy(VerifyingKey),
    /// Keyed ML-DSA-44-rooted resource descriptor (`public_key`); initial
    /// envelope wrapped to `encryption_key` (X25519, zero Ed25519 signing).
    Keyed {
        public_key: Blob<SigningPublicKey>,
        encryption_key: VerifyingKey,
    },
}

impl SealOwner {
    pub fn encryption_key(&self) -> VerifyingKey {
        match self {
            Self::Legacy(vk) => *vk,
            Self::Keyed { encryption_key, .. } => *encryption_key,
        }
    }
}

/// Interpret every restriction in one verified capability definition.
/// Repeated restrictions intersect; unknown facts do not invalidate a definition.
pub fn definition_is_current(facts: &TribleSet, now: Epoch) -> bool {
    let now = now.to_tai_duration().total_nanoseconds();
    let starts = find!(
        value: IntervalValue,
        pattern!(facts, [{ delivery_not_before: ?value }])
    );
    let ends = find!(
        value: IntervalValue,
        pattern!(facts, [{ delivery_expires_at: ?value }])
    );
    starts.into_iter().all(|value| {
        value
            .try_from_inline::<(i128, i128)>()
            .is_ok_and(|(lower, upper)| lower == upper && now >= lower)
    }) && ends.into_iter().all(|value| {
        value
            .try_from_inline::<(i128, i128)>()
            .is_ok_and(|(lower, upper)| lower == upper && now < upper)
    })
}

/// Interpret every restriction in every ancestor of this exact signed prefix.
/// Repeated restrictions intersect; unknown facts do not invalidate a definition.
pub fn delivery_prefix_is_current<R: BlobStoreGet>(
    reader: &R,
    prefix: CapabilityProofPrefix<'_>,
    now: Epoch,
) -> bool {
    prefix.capabilities().all(|handle| {
        reader
            .get::<TribleSet, _>(handle)
            .is_ok_and(|facts| definition_is_current(&facts, now))
    })
}

fn own_descriptor(
    owner: &SealOwner,
    fragment: &mut Fragment,
    build: impl FnOnce(Fragment) -> Fragment,
) -> Result<CollectionHandle> {
    match owner {
        SealOwner::Legacy(verifying) => {
            // Preserve the published capability definition bytes. The policy
            // belongs inside this descriptor, not in appendable facts about
            // the secret entity.
            let definition = key_delivery_definition();
            let capability =
                fragment.put::<blobencodings::SimpleArchive, _>(definition.facts().clone());
            *fragment += definition;
            let descriptor = build(AdmissionPolicy::direct(*verifying).binding(capability));
            Ok(fragment.put::<blobencodings::SimpleArchive, _>(descriptor.facts().clone()))
        }
        SealOwner::Keyed { public_key, .. } => {
            let binding = quorum_binding(key_delivery_definition(), [public_key.clone()], 1)
                .map_err(|error| anyhow!("keyed own secret resource binding: {error}"))?;
            let descriptor = build(binding);
            let resource =
                fragment.put::<blobencodings::SimpleArchive, _>(descriptor.facts().clone());
            fragment.blobs_mut().union(descriptor.blobs().clone());
            Ok(resource)
        }
    }
}

/// Prepare one bound raw secret and the owner's initial envelope without
/// publishing, using either a legacy Ed25519 or keyed ML-DSA-44 resource owner.
pub fn seal_version_as(
    owner: &SealOwner,
    name: &str,
    plaintext: &[u8],
    created_at: IntervalValue,
    delivery: Delivery,
) -> Result<SealedVersion> {
    validate_name("secret name", name)?;
    point_value("secret creation time", created_at)?;
    let secret = genid().id;
    let dek = Key::gen();
    let nonce = Nonce::gen();
    let mut body = nonce.to_vec();
    body.extend_from_slice(&DryocSecretBox::encrypt_to_vecbox(plaintext, &nonce, &dek).to_vec());
    let mut fragment = Fragment::empty();
    let body = fragment.put::<blobencodings::RawBytes, _>(body);
    let name = fragment.put(name.to_owned());
    fragment += secret_record(secret, name, body, created_at);

    let mut resources = Vec::with_capacity(2);
    if delivery.own() {
        resources.push(own_descriptor(owner, &mut fragment, |binding| {
            entity! {
                metadata::tag: KIND_SECRET_RESOURCE,
                wrap_secret: secret,
                secret_body: body,
                resource_policy*: binding,
            }
        })?);
    }
    resources.extend(delivery.vault());
    let recipient = owner.encryption_key();
    for resource in resources {
        fragment += entity! { ExclusiveId::force_ref(&secret) @ resource_handle: resource };
        let binding = envelope::BoundKey {
            secret,
            body,
            resource,
            dek: dek.clone(),
        };
        fragment += envelope::fragment(&binding, recipient.to_bytes())?;
    }
    Ok(SealedVersion {
        fragment,
        secret,
        recipients: vec![recipient],
    })
}

/// Prepare one bound raw secret and the signer's envelope without publishing.
/// With [`Delivery::Own`] a fresh immutable resource binds the opaque secret
/// id and exact body under `direct(signer)`; with [`Delivery::Vault`] the
/// envelope binds that vault's descriptor instead; with
/// [`Delivery::OwnAndVault`] the signer gets one envelope for each.
/// Callers may compose its fragment with dependent facts before one commit.
pub fn seal_version(
    signer: &SigningKey,
    name: &str,
    plaintext: &[u8],
    created_at: IntervalValue,
    delivery: Delivery,
) -> Result<SealedVersion> {
    seal_version_as(
        &SealOwner::Legacy(signer.verifying_key()),
        name,
        plaintext,
        created_at,
        delivery,
    )
}

/// Same immutable S/H/R/DEK envelope contract, with a distinct typed body:
/// a password-manager item with its own descriptor.
pub(crate) fn seal_item_bundle_as(
    owner: &SealOwner,
    name: &str,
    key: crate::encrypted::ItemKey,
    bundle: Bundle<crate::encrypted::Encrypted<SimpleArchive>>,
    created_at: IntervalValue,
    delivery: Delivery,
) -> Result<SealedVersion> {
    seal_structured_as(owner, name, key, bundle, created_at, delivery)
}

/// Publish-ready structured version S whose root H is `bundle`, delivered
/// under its own descriptor or a vault descriptor, with the owner's envelope.
pub(crate) fn seal_structured_as(
    owner: &SealOwner,
    name: &str,
    key: crate::encrypted::ItemKey,
    bundle: Bundle<crate::encrypted::Encrypted<SimpleArchive>>,
    created_at: IntervalValue,
    delivery: crate::record::Delivery,
) -> Result<SealedVersion> {
    use crate::schema::{structured_body, KIND_ITEM_VERSION};
    let secret = key.id();
    let body = bundle.root();
    let mut fragment = entity! { ExclusiveId::force_ref(&secret) @
        metadata::tag: KIND_ITEM_VERSION,
        metadata::name: name.to_owned(),
        metadata::created_at: created_at,
        structured_body*: bundle,
    };
    let mut resources = Vec::with_capacity(2);
    if delivery.own() {
        resources.push(own_descriptor(owner, &mut fragment, |binding| {
            entity! {
                metadata::tag: KIND_SECRET_RESOURCE,
                wrap_secret: secret,
                structured_body: body,
                resource_policy*: binding,
            }
        })?);
    }
    resources.extend(delivery.vault());
    let dek = key.into_dek();
    let recipient = owner.encryption_key();
    for resource in resources {
        fragment += entity! { ExclusiveId::force_ref(&secret) @ resource_handle: resource };
        fragment += envelope::fragment(
            &envelope::BoundKey {
                secret,
                body: body.transmute(),
                resource,
                dek: dek.clone(),
            },
            recipient.to_bytes(),
        )?;
    }
    Ok(SealedVersion {
        fragment,
        secret,
        recipients: vec![recipient],
    })
}

/// A new vault resource: one immutable descriptor carrying the vault's
/// key-delivery policy, plus its public vault entity.
pub struct SealedVault {
    pub fragment: Fragment,
    pub vault: Id,
    pub resource: CollectionHandle,
}

/// The descriptor of vault `vault` under `policy`, with the key-delivery
/// definition it binds. Content-addressed: equal inputs give equal bytes.
fn vault_descriptor(vault: Id, policy: &AdmissionPolicy) -> (Fragment, CollectionHandle) {
    use crate::schema::resource_vault;
    let mut fragment = Fragment::empty();
    let definition = key_delivery_definition();
    let capability = fragment.put::<SimpleArchive, _>(definition.facts().clone());
    fragment += definition;
    let descriptor = entity! {
        metadata::tag: KIND_SECRET_RESOURCE,
        resource_vault: vault,
        resource_policy*: policy.binding(capability),
    };
    let resource = fragment.put::<SimpleArchive, _>(descriptor.facts().clone());
    (fragment, resource)
}

/// Prepare a vault descriptor whose key-delivery policy is `policy`.
/// Versions sealed with `record::Delivery::Vault(resource)` are its members;
/// one grant over the resource covers them, and delivery maintenance reaches
/// each member under the vault's policy (future delivery only; delivered
/// wraps stay usable). Membership is every version admitted to the
/// collection whose authenticated envelope binds this descriptor, so it is
/// gated by collection WRITE admission like every other version.
pub fn create_vault(
    policy: &AdmissionPolicy,
    public_label: &str,
    created_at: IntervalValue,
) -> Result<SealedVault> {
    use crate::schema::KIND_SECRET_VAULT;
    validate_name("public vault label", public_label)?;
    point_value("vault creation time", created_at)?;
    let vault = genid().id;
    let (mut fragment, resource) = vault_descriptor(vault, policy);
    fragment += entity! { ExclusiveId::force_ref(&vault) @
        metadata::tag: KIND_SECRET_VAULT,
        metadata::name: public_label.to_owned(),
        metadata::created_at: created_at,
        resource_handle: resource,
    };
    Ok(SealedVault {
        fragment,
        vault,
        resource,
    })
}

/// A vault rooted at the signer alone (`direct(signer)`), as Care uses.
pub fn create_signer_vault(
    signer: &SigningKey,
    public_label: &str,
    created_at: IntervalValue,
) -> Result<SealedVault> {
    create_vault(
        &AdmissionPolicy::direct(signer.verifying_key()),
        public_label,
        created_at,
    )
}

/// A keyed vault descriptor whose key-delivery policy is one or more ML-DSA-44
/// quorum alternatives. Carries all root key blobs and definition blobs in the
/// returned fragment.
fn keyed_vault_descriptor(
    vault: Id,
    alternatives: &[(u32, Vec<Blob<SigningPublicKey>>)],
) -> Result<(Fragment, CollectionHandle)> {
    use crate::schema::resource_vault;
    let mut bindings = Fragment::empty();
    for (threshold, roots) in alternatives {
        bindings += quorum_binding(key_delivery_definition(), roots.iter().cloned(), *threshold)
            .map_err(|error| anyhow!("keyed vault binding: {error}"))?;
    }
    let descriptor = entity! {
        metadata::tag: KIND_SECRET_RESOURCE,
        resource_vault: vault,
        resource_policy*: bindings,
    };
    let mut fragment = Fragment::empty();
    let resource = fragment.put::<SimpleArchive, _>(descriptor.facts().clone());
    fragment.blobs_mut().union(descriptor.blobs().clone());
    Ok((fragment, resource))
}

/// A keyed vault rooted at one ML-DSA-44 key (`threshold = 1`), as Care uses
/// on switched nodes.
pub fn create_keyed_signer_vault(
    public_key: &Blob<SigningPublicKey>,
    public_label: &str,
    created_at: IntervalValue,
) -> Result<SealedVault> {
    use crate::schema::KIND_SECRET_VAULT;
    validate_name("public vault label", public_label)?;
    point_value("vault creation time", created_at)?;
    let vault = genid().id;
    let (mut fragment, resource) = keyed_vault_descriptor(vault, &[(1, vec![public_key.clone()])])?;
    fragment += entity! { ExclusiveId::force_ref(&vault) @
        metadata::tag: KIND_SECRET_VAULT,
        metadata::name: public_label.to_owned(),
        metadata::created_at: created_at,
        resource_handle: resource,
    };
    Ok(SealedVault {
        fragment,
        vault,
        resource,
    })
}

/// The colony vault's key-delivery policy for a keyed (ML-DSA-44) Secrets
/// collection: the exact set of `(threshold, roots)` READ quorum alternatives
/// declared on the collection descriptor.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KeyedColonyPolicy {
    pub alternatives: BTreeSet<(u32, BTreeSet<Principal>)>,
}

/// Derive the keyed colony vault policy from a keyed Secrets collection's
/// READ bindings. Refuses Open READ bindings, unreadable definitions, invalid
/// thresholds, or descriptors with no ML-DSA-44 READ quorum binding.
pub fn keyed_colony_policy<R: BlobStoreGet>(
    reader: &R,
    collection: CollectionHandle,
) -> Result<KeyedColonyPolicy> {
    let facts = crate::key_binding::read_descriptor(reader, collection)
        .ok_or_else(|| anyhow!("read keyed Secrets collection descriptor"))?;
    let entity = collection_descriptor::entity(&facts).map_err(|error| {
        anyhow!("keyed Secrets descriptor has no sole collection entity: {error:?}")
    })?;
    for def in find!(
        def: CapabilityHandle,
        pattern!(&facts, [
            { entity @ resource_policy: _?binding },
            { _?binding @ metadata::tag: KIND_ADMISSION_POLICY_OPEN, capability_handle: ?def },
        ])
    ) {
        let def_facts: TribleSet = reader.get(def).map_err(|error| {
            anyhow!("read Open policy definition on Secrets collection: {error}")
        })?;
        if exists!(pattern!(&def_facts, [{ capability_action: ACTION_READ }])) {
            bail!(
                "the Secrets collection's READ policy is Open, so it names no finite set of hosts \
                 to deliver keys to; colony sealing needs a quorum READ policy"
            );
        }
    }
    let mut alternatives = BTreeSet::new();
    for binding in ml_dsa_44_bindings(&facts) {
        let def_facts: TribleSet = reader.get(binding.definition).map_err(|error| {
            anyhow!("read ML-DSA-44 policy definition on Secrets collection: {error}")
        })?;
        if exists!(pattern!(&def_facts, [{ capability_action: ACTION_READ }])) {
            let Some(roots) = binding.roots else {
                bail!("keyed Secrets READ binding has invalid threshold");
            };
            alternatives.insert((binding.threshold, roots));
        }
    }
    if alternatives.is_empty() {
        bail!("keyed Secrets collection declares no valid ML-DSA-44 READ quorum policy");
    }
    Ok(KeyedColonyPolicy { alternatives })
}

/// Prepare the intrinsic keyed colony vault for `policy`. Two hosts preparing
/// it for the same policy produce identical descriptor bytes.
pub fn keyed_colony_vault<R: BlobStoreGet>(
    reader: &R,
    policy: &KeyedColonyPolicy,
) -> Result<SealedVault> {
    use crate::schema::{COLONY_VAULT, KIND_SECRET_VAULT};
    let mut alternatives = Vec::with_capacity(policy.alternatives.len());
    for (threshold, roots) in &policy.alternatives {
        let mut blobs = Vec::with_capacity(roots.len());
        for root in roots {
            let blob: Blob<SigningPublicKey> = reader.get(*root).map_err(|error| {
                let hex: String = root.raw.iter().map(|b| format!("{b:02x}")).collect();
                anyhow!("read ML-DSA-44 root key blob blake3:{hex} for keyed colony vault: {error}")
            })?;
            if blob.get_handle() != *root {
                bail!("ML-DSA-44 root key blob handle mismatch");
            }
            blobs.push(blob);
        }
        alternatives.push((*threshold, blobs));
    }
    let (mut fragment, resource) = keyed_vault_descriptor(COLONY_VAULT, &alternatives)?;
    fragment += entity! { ExclusiveId::force_ref(&COLONY_VAULT) @
        metadata::tag: KIND_SECRET_VAULT,
        metadata::name: COLONY_VAULT_LABEL.to_owned(),
        resource_handle: resource,
    };
    Ok(SealedVault {
        fragment,
        vault: COLONY_VAULT,
        resource,
    })
}

/// Find a keyed colony vault for `policy` among the vaults these facts declare.
/// Rejects any descriptor with unreadable definitions, legacy Ed25519/Open
/// key-delivery policies, extra ML-DSA-44 roots, or multiple policy carriers.
pub fn find_keyed_colony_vault<R: BlobStoreGet, P: TriblePattern>(
    reader: &R,
    facts: &P,
    policy: &KeyedColonyPolicy,
) -> Option<CollectionHandle> {
    use crate::schema::{resource_vault, COLONY_VAULT, KIND_SECRET_VAULT};
    find!(resource: CollectionHandle, pattern!(facts, [{
        _?vault @ metadata::tag: KIND_SECRET_VAULT, resource_handle: ?resource
    }]))
    .filter(|resource| {
        crate::key_binding::read_descriptor(reader, *resource).is_some_and(|descriptor| {
            let mut carriers = find!(entity: Id, pattern!(&descriptor, [{
                ?entity @ metadata::tag: KIND_SECRET_RESOURCE, resource_vault: COLONY_VAULT
            }]));
            let Some(carrier) = carriers.next() else {
                return false;
            };
            !carriers.any(|other| other != carrier)
                && certifies_only_keyed(reader, &descriptor, carrier, policy)
        })
    })
    .min()
}

fn certifies_only_keyed<R: BlobStoreGet>(
    reader: &R,
    descriptor: &TribleSet,
    carrier: Id,
    policy: &KeyedColonyPolicy,
) -> bool {
    // Reject any legacy Ed25519 or Open binding (or unreadable definition) on
    // any resource entity in the descriptor.
    for entity in find!(entity: Id, pattern!(descriptor, [{
        ?entity @ metadata::tag: KIND_SECRET_RESOURCE
    }])) {
        for (definition, _found) in resource_policies(descriptor, entity, None) {
            let Ok(def_facts) = reader.get::<TribleSet, _>(definition) else {
                return false;
            };
            if exists!(pattern!(&def_facts, [{ capability_action: ACTION_KEY_DELIVERY }])) {
                return false;
            }
        }
    }
    let bindings = ml_dsa_44_resource_bindings(descriptor, carrier);
    let mut found = BTreeSet::new();
    for binding in bindings {
        let Ok(def_facts) = reader.get::<TribleSet, _>(binding.definition) else {
            return false;
        };
        if exists!(pattern!(&def_facts, [{ capability_action: ACTION_KEY_DELIVERY }])) {
            let Some(roots) = binding.roots else {
                return false;
            };
            found.insert((binding.threshold, roots));
        }
    }
    !found.is_empty() && found == policy.alternatives
}

/// Public label of the colony vault entity.
pub const COLONY_VAULT_LABEL: &str = "colony";

/// The colony vault's key-delivery policy for a collection READ policy: the
/// same roots and invocation threshold. An Open READ policy names no finite
/// set of recipients to wrap a DEK for, so colony sealing refuses it.
pub fn colony_policy(read: &AdmissionPolicy) -> Result<AdmissionPolicy> {
    match read {
        AdmissionPolicy::Open => bail!(
            "the Secrets collection's READ policy is Open, so it names no finite set of hosts \
             to deliver keys to; colony sealing needs a quorum READ policy"
        ),
        AdmissionPolicy::Quorum(quorum) => AdmissionPolicy::quorum(
            quorum.roots().iter().copied(),
            quorum.invoke_threshold(),
            None,
        )
        .map_err(|error| anyhow!("colony vault policy: {error}")),
    }
}

/// Prepare the colony vault for `policy` (see [`colony_policy`]). Nothing in
/// it is fresh or time-dependent: the descriptor carries the minted colony
/// marker as its vault value, so two hosts preparing it for the same policy
/// produce the same descriptor and the same public facts, and concurrent
/// creation converges by idempotence.
pub fn colony_vault(policy: &AdmissionPolicy) -> SealedVault {
    use crate::schema::{COLONY_VAULT, KIND_SECRET_VAULT};
    let (mut fragment, resource) = vault_descriptor(COLONY_VAULT, policy);
    fragment += entity! { ExclusiveId::force_ref(&COLONY_VAULT) @
        metadata::tag: KIND_SECRET_VAULT,
        metadata::name: COLONY_VAULT_LABEL.to_owned(),
        resource_handle: resource,
    };
    SealedVault {
        fragment,
        vault: COLONY_VAULT,
        resource,
    }
}

/// Find a colony vault for `policy` among the vaults these facts declare:
/// a vault entity's descriptor that carries the colony marker and that
/// [`certifies_only`] `policy`. A query, never a lookup of a computed
/// handle. Duplicates may exist; the smallest eligible handle is chosen.
pub fn find_colony_vault<R: BlobStoreGet, P: TriblePattern>(
    reader: &R,
    facts: &P,
    policy: &AdmissionPolicy,
) -> Option<CollectionHandle> {
    use crate::schema::{resource_vault, COLONY_VAULT, KIND_SECRET_VAULT};
    find!(resource: CollectionHandle, pattern!(facts, [{
        _?vault @ metadata::tag: KIND_SECRET_VAULT, resource_handle: ?resource
    }]))
    .filter(|resource| {
        reader
            .get::<TribleSet, _>(*resource)
            .is_ok_and(|descriptor| {
                exists!(pattern!(&descriptor, [{
                    metadata::tag: KIND_SECRET_RESOURCE, resource_vault: COLONY_VAULT
                }])) && certifies_only(reader, &descriptor, policy)
            })
    })
    .min()
}

/// Strict read for choosing a destination: true only when every typed policy
/// binding on every resource entity of this descriptor has a readable
/// capability definition, at least one of them invokes key delivery, and
/// every one that does has exactly `policy`.
///
/// [`policies`] skips a definition it cannot read, which is right for
/// enumerating today's recipients and wrong for proving there is no other
/// one: a valid definition absent now can arrive later, and delivery would
/// then honour it for every version already bound here. So a binding whose
/// definition is not here makes the descriptor ineligible, never ignored.
/// Unknown policy kinds stay ignored, as delivery ignores them too.
fn certifies_only<R: BlobStoreGet>(
    reader: &R,
    descriptor: &TribleSet,
    policy: &AdmissionPolicy,
) -> bool {
    let entities: Vec<Id> = find!(entity: Id, pattern!(descriptor, [{
        ?entity @ metadata::tag: KIND_SECRET_RESOURCE
    }]))
    .collect();
    let mut delivers = false;
    for entity in entities {
        for (definition, found) in resource_policies(descriptor, entity, None) {
            let Ok(definition) = reader.get::<TribleSet, _>(definition) else {
                return false;
            };
            if exists!(pattern!(&definition, [{ capability_action: ACTION_KEY_DELIVERY }])) {
                if found != *policy {
                    return false;
                }
                delivers = true;
            }
        }
    }
    delivers
}

/// Whether this exact descriptor is a vault resource, or an error when its
/// bytes cannot be read: an unreadable descriptor is unknown, not "no vault".
pub fn vault_status<R: BlobStoreGet>(reader: &R, resource: CollectionHandle) -> Result<bool> {
    let facts = reader
        .get::<TribleSet, _>(resource)
        .map_err(|error| anyhow!("resource descriptor unavailable: {error}"))?;
    Ok(exists!(
        pattern!(&facts, [{ metadata::tag: KIND_SECRET_RESOURCE,
        crate::schema::resource_vault: _?vault }])
    ))
}

/// Whether this exact descriptor is a vault resource (false when unreadable;
/// use [`vault_status`] where unknown must not read as no).
pub fn is_vault<R: BlobStoreGet>(reader: &R, resource: CollectionHandle) -> bool {
    reader.get::<TribleSet, _>(resource).is_ok_and(|facts| {
        exists!(pattern!(&facts, [{ metadata::tag: KIND_SECRET_RESOURCE,
            crate::schema::resource_vault: _?vault }]))
    })
}

/// Whether this exact descriptor carries the colony vault marker.
pub fn is_colony_vault_descriptor<R: BlobStoreGet>(reader: &R, resource: CollectionHandle) -> bool {
    reader.get::<TribleSet, _>(resource).is_ok_and(|facts| {
        exists!(pattern!(&facts, [{ metadata::tag: KIND_SECRET_RESOURCE,
            crate::schema::resource_vault: crate::schema::COLONY_VAULT }]))
    })
}

/// Delivery is decided by R's own policy and the proofs over R, never by which
/// collection declares the version, so a version carried into another
/// collection keeps its delivery policy there. The policy grants delivery for
/// R, not access to any collection. An old R may still carry the retired
/// `resource_collection` annotation; nothing reads it.
///
/// A vault descriptor binds no single version: with `include_vaults` its
/// policy applies to any bound version (delivery), without it a grant naming
/// one version never widens to that version's whole vault.
fn policies<R: BlobStoreGet>(
    reader: &R,
    facts: &TribleSet,
    bound: Option<(Id, BytesHandle)>,
    include_vaults: bool,
) -> Vec<AdmissionPolicy> {
    let raw = find!(
        (entity: Id, secret: Id, body: BytesHandle),
        pattern!(facts, [{
            ?entity @ metadata::tag: KIND_SECRET_RESOURCE,
            wrap_secret: ?secret,
            secret_body: ?body,
        }])
    );
    let structured = find!(
        (entity: Id, secret: Id, body: crate::item::ItemBody),
        pattern!(facts, [{ ?entity @ metadata::tag: KIND_SECRET_RESOURCE,
            wrap_secret: ?secret, crate::schema::structured_body: ?body }])
    )
    .map(|(entity, secret, body)| (entity, secret, body.transmute()));
    let mut candidates: Vec<(Id, Option<(Id, BytesHandle)>)> = raw
        .chain(structured)
        .map(|(entity, secret, body)| (entity, Some((secret, body))))
        .collect();
    if include_vaults {
        candidates.extend(
            find!(entity: Id, pattern!(facts, [{ ?entity @ metadata::tag: KIND_SECRET_RESOURCE,
                crate::schema::resource_vault: _?vault }]))
            .map(|entity| (entity, None)),
        );
    }
    let mut policies = Vec::new();
    for (entity, binds) in candidates {
        if let (Some(expected), Some(binds)) = (bound, binds) {
            if expected != binds {
                continue;
            }
        }
        for (definition, policy) in resource_policies(facts, entity, None) {
            let Ok(definition) = reader.get::<TribleSet, _>(definition) else {
                continue;
            };
            if exists!(pattern!(&definition, [{ capability_action: ACTION_KEY_DELIVERY }])) {
                policies.push(policy);
            }
        }
    }
    policies
}

fn matching_resource_carriers(
    facts: &TribleSet,
    bound: Option<(Id, BytesHandle)>,
    include_vaults: bool,
) -> BTreeSet<Id> {
    let raw = find!(
        (entity: Id, secret: Id, body: BytesHandle),
        pattern!(facts, [{
            ?entity @ metadata::tag: KIND_SECRET_RESOURCE,
            wrap_secret: ?secret,
            secret_body: ?body,
        }])
    );
    let structured = find!(
        (entity: Id, secret: Id, body: crate::item::ItemBody),
        pattern!(facts, [{ ?entity @ metadata::tag: KIND_SECRET_RESOURCE,
            wrap_secret: ?secret, crate::schema::structured_body: ?body }])
    )
    .map(|(entity, secret, body)| (entity, secret, body.transmute()));
    let mut carriers = BTreeSet::new();
    for (entity, secret, body) in raw.chain(structured) {
        if bound.is_none_or(|expected| expected == (secret, body)) {
            carriers.insert(entity);
        }
    }
    if include_vaults {
        carriers.extend(find!(entity: Id, pattern!(facts, [{
            ?entity @ metadata::tag: KIND_SECRET_RESOURCE,
            crate::schema::resource_vault: _?vault
        }])));
    }
    carriers
}

pub(crate) fn recipients<R, P>(
    reader: &R,
    collection_facts: &P,
    binding: &envelope::BoundKey,
    now: Epoch,
) -> Result<Vec<VerifyingKey>>
where
    R: BlobStoreGet + CapabilityProofRead + KeyedProofRead,
    P: TriblePattern,
{
    let Some(descriptor_facts) = crate::key_binding::read_descriptor(reader, binding.resource)
    else {
        return Ok(Vec::new());
    };
    let mut recipients = BTreeSet::new();

    // Historical legacy Ed25519 delivery policies and proofs remain evaluable
    // so historical secrets stay deliverable under their original R_old.
    let legacy_policies = policies(
        reader,
        &descriptor_facts,
        Some((binding.secret, binding.body)),
        true,
    );
    if !legacy_policies.is_empty() {
        let proofs = reader
            .proofs()
            .map_err(|error| anyhow!("read delivery proofs: {error}"))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|error| anyhow!("read delivery proof: {error}"))?;
        for policy in legacy_policies {
            let AdmissionPolicy::Quorum(quorum) = policy else {
                // An open policy cannot enumerate public keys for finite envelopes.
                continue;
            };
            recipients.extend(
                capability_quorum_authorized_subjects_if(
                    reader,
                    proofs.iter(),
                    quorum.roots().iter().copied(),
                    CapabilityRequest::new(
                        CapabilityResource::from(binding.resource),
                        ACTION_KEY_DELIVERY,
                    ),
                    NonZeroUsize::new(quorum.invoke_threshold() as usize)
                        .expect("validated quorum"),
                    |prefix| delivery_prefix_is_current(reader, prefix, now),
                )
                .into_iter()
                .map(|key| key.to_bytes()),
            );
        }
    }

    // Keyed ML-DSA-44 delivery policies and proofs, resolved through
    // core::collection::successor::decide_resource_action_if and each
    // authorized subject's signed encryption-key binding.
    let grant_roots = ml_dsa_44_grant_roots(&descriptor_facts);
    if !grant_roots.is_empty() {
        let carriers = matching_resource_carriers(
            &descriptor_facts,
            Some((binding.secret, binding.body)),
            true,
        );
        if !carriers.is_empty() {
            let keyed_proofs = reader
                .keyed_proofs(CapabilityResource::from(binding.resource))
                .map_err(|error| anyhow!("read keyed delivery proofs: {error}"))?;
            let mut candidates: BTreeSet<Principal> = grant_roots;
            for proof in &keyed_proofs {
                candidates.extend(proof.delegates());
            }
            for carrier in carriers {
                for &candidate in &candidates {
                    if decide_resource_action_if(
                        reader,
                        binding.resource,
                        carrier,
                        candidate,
                        ACTION_KEY_DELIVERY,
                        &keyed_proofs,
                        |def| definition_is_current(def, now),
                    ) == QuorumOutcome::Met
                    {
                        match crate::key_binding::resolve_encryption_key(
                            reader,
                            collection_facts,
                            candidate,
                        ) {
                            crate::key_binding::EncryptionKeyResolution::Resolved {
                                key, ..
                            } => {
                                recipients.insert(key.to_bytes());
                            }
                            // Fail closed: withhold delivery for this subject when its
                            // binding is missing, conflicting, or has unavailable blobs
                            // (never fall back to an earlier readable binding).
                            crate::key_binding::EncryptionKeyResolution::Unavailable { .. }
                            | crate::key_binding::EncryptionKeyResolution::Conflict { .. }
                            | crate::key_binding::EncryptionKeyResolution::Missing => {}
                        }
                    }
                }
            }
        }
    }

    Ok(recipients
        .into_iter()
        .map(|bytes| VerifyingKey::from_bytes(&bytes).expect("validated key"))
        .collect())
}

/// Whether this holder has an authenticated envelope for exactly S/H/R and can
/// open that body. This reads possession evidence only: it grants no admission,
/// key delivery or onward delegation and does not infer R from public edges.
pub fn holder_has_binding<R: BlobStoreGet, P: TriblePattern>(
    reader: &R,
    facts: &P,
    secret: Id,
    body: BytesHandle,
    resource: CollectionHandle,
    holder: &SigningKey,
) -> Result<bool> {
    Ok(envelope::recover_all(reader, facts, secret, holder)?
        .into_iter()
        .any(|binding| binding.body == body && binding.resource == resource))
}

/// Open exactly one authenticated raw S/H/R binding held by this key. Other
/// raw bodies under S neither replace nor veto this explicit selection. This
/// is possession-based reading, not an admission or key-delivery grant.
pub fn open_bound_raw<R: BlobStoreGet, P: TriblePattern>(
    reader: &R,
    facts: &P,
    secret: Id,
    body: BytesHandle,
    resource: CollectionHandle,
    holder: &SigningKey,
) -> Result<Zeroizing<Vec<u8>>> {
    let binding = envelope::recover(reader, facts, secret, holder)?
        .into_iter()
        .find(|binding| binding.body == body && binding.resource == resource)
        .ok_or_else(|| anyhow!("no usable exact raw body/resource binding for this holder"))?;
    envelope::decrypt_body(reader, binding.body, &binding.dek)
}

pub fn grant<S, R>(
    store: &mut S,
    signer: &SigningKey,
    secrets: &SecretsSnapshot<R>,
    target: SecretTarget,
    recipient: VerifyingKey,
    limits: DeliveryLimits,
    delegate: bool,
) -> Result<Vec<CapabilityProofId>>
where
    S: BlobStorePut + CapabilityProofStore + SnapshotSource,
    S::Snapshot: BlobStoreGet,
    R: BlobStoreGet + CapabilityProofRead,
{
    if recipient.is_weak() || recipient.to_edwards().compress().to_bytes() != recipient.to_bytes() {
        bail!("recipient must be a canonical, non-weak Ed25519 key");
    }
    let resources = match target {
        SecretTarget::Resource(resource) => BTreeSet::from([(resource, None)]),
        SecretTarget::Secret(secret) => {
            let facts = secrets
                .facts()
                .ok_or_else(|| anyhow!("secret {secret} not found"))?;
            envelope::recover_all(secrets.store_snapshot(), facts, secret, signer)?
                .into_iter()
                .map(|binding| (binding.resource, Some((binding.secret, binding.body))))
                .collect()
        }
    };
    if resources.is_empty() {
        bail!("no bound resource for this holder; legacy envelopes remain readable but do not infer new authority");
    }
    let definition = limits.definition(delegate)?;
    let capability: CapabilityHandle = store
        .put(definition.facts().clone())
        .map_err(|error| anyhow!("store delivery capability definition: {error}"))?;
    let reader = store
        .snapshot()
        .map_err(|error| anyhow!("freeze delivery grant snapshot: {error}"))?;
    let existing = secrets
        .store_snapshot()
        .proofs()
        .map_err(|error| anyhow!("read delivery proofs: {error}"))?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|error| anyhow!("read delivery proof: {error}"))?;
    let mut issued = Vec::new();
    for (resource, bound) in resources {
        let facts: TribleSet = match reader.get(resource) {
            Ok(facts) => facts,
            Err(_) if bound.is_some() => continue,
            Err(error) => return Err(error).context("read selected secret resource"),
        };
        // Anybody can seal their own DEK/body to this signer and name an
        // unrelated R in that envelope. Grant-by-secret must preserve the
        // recovered S/H binding; only an explicit R target omits that check.
        let roots = policies(&reader, &facts, bound, bound.is_none())
            .into_iter()
            .filter_map(|policy| match policy {
                AdmissionPolicy::Quorum(quorum) => Some(quorum),
                _ => None,
            })
            .flat_map(|quorum| quorum.roots().to_vec())
            .map(|key| key.to_bytes())
            .collect::<BTreeSet<_>>();
        let request =
            CapabilityRequest::new(CapabilityResource::from(resource), ACTION_KEY_DELIVERY);
        if roots.contains(&signer.verifying_key().to_bytes()) {
            issued.push(CapabilityProof::new(
                request.resource(),
                signer,
                capability,
                recipient,
            ));
        }
        for proof in &existing {
            if proof.resource() != request.resource()
                || !roots.contains(&proof.root_key().to_bytes())
            {
                continue;
            }
            // A valid earlier delegation remains usable even when a later suffix
            // names somebody else. Prefix slicing preserves its original bytes.
            for prefix in proof
                .prefixes()
                .filter(|prefix| prefix.subject() == signer.verifying_key())
            {
                let Ok(parent) = CapabilityProof::from_bytes(prefix.as_bytes()) else {
                    continue;
                };
                let Ok(candidate) = parent.delegate(signer, capability, recipient) else {
                    continue;
                };
                if candidate.validate_delegation(&reader).is_ok() {
                    issued.push(candidate);
                }
            }
        }
    }
    drop(reader);
    if issued.is_empty() {
        bail!("signer has no delegation authority for the selected secret resource");
    }
    let mut ids = BTreeSet::new();
    for proof in issued {
        if ids.insert(proof.id()) {
            store
                .insert_proof(proof)
                .map_err(|error| anyhow!("publish delivery proof: {error}"))?;
        }
    }
    Ok(ids.into_iter().collect())
}

/// Issue ML-DSA-44 keyed delivery proofs for an explicit resource or held
/// secret without minting any Ed25519 signature.
///
/// `holder` is used strictly for X25519 envelope decryption when `target` is
/// [`SecretTarget::Secret`]; [`SecretTarget::Resource`] needs no decryption
/// key. When `target` is [`SecretTarget::Secret`], only non-vault own
/// descriptors matching the exact recovered `(secret, body)` are eligible,
/// so a single-secret grant never widens to a vault.
#[allow(clippy::too_many_arguments)]
pub fn grant_keyed<S, R>(
    store: &mut S,
    signer: &Signer,
    holder: Option<&SigningKey>,
    secrets: &SecretsSnapshot<R>,
    target: SecretTarget,
    recipient: Principal,
    limits: DeliveryLimits,
    delegate: bool,
) -> Result<Vec<CapabilityProofId>>
where
    S: BlobStorePut + KeyedProofStore + SnapshotSource,
    S::Snapshot: BlobStoreGet + KeyedProofRead,
    R: BlobStoreGet + KeyedProofRead,
{
    if signer.scheme() != SCHEME_ML_DSA_44 {
        bail!(
            "keyed delivery grant requires an ML-DSA-44 signer; got {:X}",
            signer.scheme()
        );
    }
    let signer_key_blob = signer.public_key();
    let signer_principal = signer_key_blob.get_handle();
    store
        .put::<SigningPublicKey, _>(signer_key_blob)
        .map_err(|error| anyhow!("store signer ML-DSA-44 key blob: {error}"))?;

    let resources = match target {
        SecretTarget::Resource(resource) => BTreeSet::from([(resource, None)]),
        SecretTarget::Secret(secret) => {
            let holder = holder.ok_or_else(|| {
                anyhow!("grant by secret requires this node's decryption key to recover exact bound resources")
            })?;
            let facts = secrets
                .facts()
                .ok_or_else(|| anyhow!("secret {secret} not found"))?;
            envelope::recover_all(secrets.store_snapshot(), facts, secret, holder)?
                .into_iter()
                .map(|binding| (binding.resource, Some((binding.secret, binding.body))))
                .collect()
        }
    };
    if resources.is_empty() {
        bail!("no bound resource for this holder; legacy envelopes remain readable but do not infer new authority");
    }

    let definition = limits.definition(delegate)?;
    let capability: CapabilityHandle = store
        .put(definition.facts().clone())
        .map_err(|error| anyhow!("store delivery capability definition: {error}"))?;
    let reader = store
        .snapshot()
        .map_err(|error| anyhow!("freeze keyed delivery grant snapshot: {error}"))?;

    // Validate recipient is a resident, canonical ML-DSA-44 public key.
    let recipient_blob: Blob<SigningPublicKey> = reader
        .get(recipient)
        .map_err(|error| anyhow!("recipient ML-DSA-44 public key blob unavailable: {error}"))?;
    if recipient_blob.get_handle() != recipient {
        bail!("recipient ML-DSA-44 public key blob handle mismatch");
    }
    let recipient_key = PublicKey::try_from_blob(recipient_blob)
        .map_err(|_| anyhow!("recipient key blob is not a valid SigningPublicKey"))?;
    if recipient_key.scheme() != SCHEME_ML_DSA_44.raw() || recipient_key.validate().is_err() {
        bail!("recipient must be a valid ML-DSA-44 key");
    }

    let mut issued: Vec<(KeyedCapabilityProof, Blob<SigningSignature>)> = Vec::new();
    for (resource, bound) in resources {
        let Some(facts) = crate::key_binding::read_descriptor(&reader, resource) else {
            if bound.is_some() {
                continue;
            }
            bail!("read selected secret resource descriptor");
        };
        let carriers = matching_resource_carriers(&facts, bound, bound.is_none());
        let mut roots = BTreeSet::new();
        for carrier in carriers {
            for binding in ml_dsa_44_resource_bindings(&facts, carrier) {
                let Ok(def_facts) = reader.get::<TribleSet, _>(binding.definition) else {
                    continue;
                };
                if exists!(pattern!(&def_facts, [{ capability_action: ACTION_KEY_DELIVERY }])) {
                    if let Some(binding_roots) = binding.roots {
                        roots.extend(binding_roots);
                    }
                }
            }
        }
        if roots.is_empty() {
            continue;
        }
        let cap_resource = CapabilityResource::from(resource);
        if roots.contains(&signer_principal) {
            let (proof, sig) =
                KeyedCapabilityProof::new(cap_resource, signer, capability, recipient)
                    .map_err(|error| anyhow!("sign keyed root delivery proof: {error}"))?;
            issued.push((proof, sig));
        }
        let existing = secrets
            .store_snapshot()
            .keyed_proofs(cap_resource)
            .map_err(|error| anyhow!("read existing keyed delivery proofs: {error}"))?;
        let mut seen_parents = BTreeSet::new();
        for proof in &existing {
            if proof.resource() != cap_resource || !roots.contains(&proof.root()) {
                continue;
            }
            // Inspect every occurrence of signer in the proof (including later
            // occurrences where a repeated delegate gained onward authority),
            // deduplicating identical parent prefixes across proofs so hedged
            // ML-DSA-44 signing does not emit duplicate proofs for one prefix.
            for parent in proof
                .prefixes()
                .filter(|prefix| prefix.subject() == signer_principal)
            {
                if !seen_parents.insert(parent.id()) {
                    continue;
                }
                if let Ok((candidate, sig)) = parent.delegate_checked(
                    &reader,
                    signer,
                    capability,
                    recipient,
                    SCHEME_ML_DSA_44,
                ) {
                    issued.push((candidate, sig));
                }
            }
        }
    }
    drop(reader);
    if issued.is_empty() {
        bail!("signer has no keyed delegation authority for the selected secret resource");
    }
    let mut ids = BTreeSet::new();
    for (proof, sig) in issued {
        if ids.insert(proof.id()) {
            store
                .put::<SigningSignature, _>(sig)
                .map_err(|error| anyhow!("store keyed delivery proof signature: {error}"))?;
            store
                .insert_keyed_proof(&proof)
                .map_err(|error| anyhow!("publish keyed delivery proof: {error}"))?;
        }
    }
    Ok(ids.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::retired::resource_collection;
    use triblespace::core::collection::{
        grant_collection_write, CollectionPolicy, CollectionStoreExt,
    };
    use triblespace::core::repo::memoryrepo::MemoryRepo;

    use super::*;

    #[test]
    fn grant_by_secret_cannot_be_redirected_by_a_valid_attacker_envelope() {
        let alice = SigningKey::from_bytes(&[1; 32]);
        let bob = SigningKey::from_bytes(&[2; 32]);
        let attacker = SigningKey::from_bytes(&[3; 32]);
        let mut store = MemoryRepo::for_host(alice.verifying_key());
        let collection = storage::SecretsCollection::register(
            &mut store,
            "binding",
            CollectionPolicy::new(
                AdmissionPolicy::Open,
                AdmissionPolicy::direct(alice.verifying_key()),
            ),
        )
        .unwrap();
        let now = Epoch::from_unix_seconds(1.0);
        let created_at = (now, now).try_to_inline().unwrap();
        let first = storage::add_secret(
            &mut store,
            &alice,
            collection,
            "first",
            b"first value",
            created_at,
        )
        .unwrap();
        let second = storage::add_secret(
            &mut store,
            &alice,
            collection,
            "second",
            b"second value",
            created_at,
        )
        .unwrap();
        let original =
            pollster::block_on(storage::ensure_and_snapshot(&mut store, collection, &alice))
                .unwrap();
        let resource_of = |secret| {
            envelope::recover(
                original.store_snapshot(),
                original.facts().unwrap(),
                secret,
                &alice,
            )
            .unwrap()
            .remove(0)
            .resource
        };
        let first_resource = resource_of(first);
        let second_resource = resource_of(second);
        assert_ne!(first_resource, second_resource);

        // The attacker may write the source; its commit then reaches the
        // attached encodings like any other.
        grant_collection_write(
            &mut store,
            collection.handle(),
            &alice,
            attacker.verifying_key(),
        )
        .unwrap();
        // The attacker knows neither genuine DEK. Their own valid body and
        // envelope bind S1 to R2, exploiting public-key sealing rather than
        // forging an authenticator or substituting an immutable descriptor.
        let dek = Key::gen();
        let nonce = Nonce::gen();
        let mut ciphertext = nonce.to_vec();
        ciphertext.extend_from_slice(
            &DryocSecretBox::encrypt_to_vecbox(b"attacker value", &nonce, &dek).to_vec(),
        );
        let mut attack = Fragment::empty();
        let body = attack.put::<blobencodings::RawBytes, _>(ciphertext);
        attack += envelope::fragment(
            &envelope::BoundKey {
                secret: first,
                body,
                resource: second_resource,
                dek,
            },
            alice.verifying_key().to_bytes(),
        )
        .unwrap();
        store
            .commit(collection.source(), &attacker, attack)
            .unwrap();
        drop(
            pollster::block_on(storage::ensure_and_snapshot(
                &mut store, collection, &attacker,
            ))
            .unwrap(),
        );
        let selected =
            pollster::block_on(storage::ensure_and_snapshot(&mut store, collection, &alice))
                .unwrap();
        assert!(envelope::recover(
            selected.store_snapshot(),
            selected.facts().unwrap(),
            first,
            &alice,
        )
        .unwrap()
        .iter()
        .any(|binding| binding.resource == second_resource));

        let issued = grant(
            &mut store,
            &alice,
            &selected,
            SecretTarget::Secret(first),
            bob.verifying_key(),
            DeliveryLimits::default(),
            false,
        )
        .unwrap();
        assert_eq!(issued.len(), 1);
        let after_grant = store.snapshot().unwrap();
        let proofs = after_grant
            .proofs()
            .unwrap()
            .map(|proof| proof.unwrap())
            .collect::<Vec<_>>();
        assert!(proofs.iter().any(|proof| {
            issued.contains(&proof.id())
                && proof.resource() == CapabilityResource::from(first_resource)
                && proof.leaf_key() == bob.verifying_key()
        }));
        assert!(!proofs.iter().any(|proof| {
            proof.resource() == CapabilityResource::from(second_resource)
                && proof.leaf_key() == bob.verifying_key()
        }));
        let current = storage::snapshot(after_grant, collection).unwrap();
        assert_eq!(
            storage::maintain_recipient_envelopes(
                &mut store,
                &alice,
                &current,
                collection,
                &alice,
                Epoch::from_unix_seconds(100.0),
            )
            .unwrap(),
            1
        );
        let delivered =
            pollster::block_on(storage::ensure_and_snapshot(&mut store, collection, &alice))
                .unwrap();
        assert_eq!(delivered.open(first, &bob).unwrap(), b"first value");
        assert!(delivered.open(second, &bob).is_err());

        // Naming R2 explicitly is still a valid independent grant, without
        // requiring a bound envelope to be used as a selector for that call.
        assert_eq!(
            grant(
                &mut store,
                &alice,
                &delivered,
                SecretTarget::Resource(second_resource),
                bob.verifying_key(),
                DeliveryLimits::default(),
                false,
            )
            .unwrap()
            .len(),
            1
        );
        let current = storage::snapshot(store.snapshot().unwrap(), collection).unwrap();
        assert_eq!(
            storage::maintain_selected_recipient_envelopes(
                &mut store,
                &alice,
                &current,
                collection,
                &alice,
                &[SecretTarget::Resource(second_resource)],
                Epoch::from_unix_seconds(100.0),
            )
            .unwrap(),
            1
        );
        let delivered =
            pollster::block_on(storage::ensure_and_snapshot(&mut store, collection, &alice))
                .unwrap();
        assert_eq!(delivered.open(second, &bob).unwrap(), b"second value");
    }

    #[test]
    fn deadlines_filter_each_root_share_before_quorum_and_do_not_revoke_earlier_prefixes() {
        let alice = SigningKey::from_bytes(&[1; 32]);
        let anna = SigningKey::from_bytes(&[2; 32]);
        let bob = SigningKey::from_bytes(&[3; 32]);
        let carol = SigningKey::from_bytes(&[4; 32]);
        // An old R's retired home annotation changes nothing: not R's
        // audience, not its proofs' reach.
        for home in [
            Some(CollectionHandle::new([5; 32])),
            Some(CollectionHandle::new([7; 32])),
            None,
        ] {
            let secret = genid().id;
            let body = BytesHandle::new([6; 32]);
            let mut store = MemoryRepo::default();
            let definition = store
                .put::<blobencodings::SimpleArchive, _>(key_delivery_definition().facts().clone())
                .unwrap();
            let descriptor = entity! {
                metadata::tag: KIND_SECRET_RESOURCE,
                wrap_secret: secret,
                secret_body: body,
                resource_collection?: home,
                resource_policy*: AdmissionPolicy::quorum([alice.verifying_key(), anna.verifying_key()], 2, None).unwrap().binding(definition),
            };
            let resource = store
                .put::<blobencodings::SimpleArchive, _>(descriptor.facts().clone())
                .unwrap();
            let binding = envelope::BoundKey {
                secret,
                body,
                resource,
                dek: Key::gen(),
            };
            let parent = store
                .put::<blobencodings::SimpleArchive, _>(
                    DeliveryLimits {
                        not_before: None,
                        expires_at: Some(Epoch::from_unix_seconds(150.0)),
                    }
                    .definition(true)
                    .unwrap()
                    .facts()
                    .clone(),
                )
                .unwrap();
            let early_child = store
                .put::<blobencodings::SimpleArchive, _>(
                    DeliveryLimits {
                        not_before: None,
                        expires_at: Some(Epoch::from_unix_seconds(50.0)),
                    }
                    .definition(false)
                    .unwrap()
                    .facts()
                    .clone(),
                )
                .unwrap();
            let unbounded_child = store
                .put::<blobencodings::SimpleArchive, _>(
                    DeliveryLimits::default()
                        .definition(false)
                        .unwrap()
                        .facts()
                        .clone(),
                )
                .unwrap();
            let resource_id = CapabilityResource::from(resource);
            // Only the extended proofs are stored. Their Bob prefixes stay valid
            // at t=100 even though one Carol suffix has expired.
            store
                .insert_proof(
                    CapabilityProof::new(resource_id, &alice, parent, bob.verifying_key())
                        .delegate(&bob, early_child, carol.verifying_key())
                        .unwrap(),
                )
                .unwrap();
            store
                .insert_proof(
                    CapabilityProof::new(resource_id, &anna, parent, bob.verifying_key())
                        .delegate(&bob, unbounded_child, carol.verifying_key())
                        .unwrap(),
                )
                .unwrap();
            let current = store.snapshot().unwrap();
            let empty = TribleSet::new();
            assert_eq!(
                recipients(&current, &empty, &binding, Epoch::from_unix_seconds(100.0)).unwrap(),
                vec![bob.verifying_key()]
            );
            // One immutable evidence view supports different delivery instants;
            // changing evaluation time does not need a new storage observation.
            assert!(
                recipients(&current, &empty, &binding, Epoch::from_unix_seconds(150.0))
                    .unwrap()
                    .is_empty()
            );
            let audience =
                recipients(&current, &empty, &binding, Epoch::from_unix_seconds(40.0)).unwrap();
            assert!(audience.contains(&bob.verifying_key()));
            assert!(audience.contains(&carol.verifying_key()));
        }
    }

    #[test]
    fn invalid_delivery_window_is_rejected_before_definition_construction() {
        let instant = Epoch::from_unix_seconds(1.0);
        assert!(DeliveryLimits {
            not_before: Some(instant),
            expires_at: Some(instant)
        }
        .definition(false)
        .is_err());
    }

    #[test]
    fn exact_raw_binding_opens_one_valid_body_without_competing_body_veto() {
        use crate::storage::{self, SecretsCollection};
        use triblespace::core::collection::{AdmissionPolicy, CollectionPolicy};
        let alice = SigningKey::from_bytes(&[81; 32]);
        let bob = SigningKey::from_bytes(&[82; 32]);
        let mut store = MemoryRepo::for_host(alice.verifying_key());
        let collection = SecretsCollection::register(
            &mut store,
            "exact raw synthetic fixture",
            CollectionPolicy::new(
                AdmissionPolicy::Open,
                AdmissionPolicy::direct(alice.verifying_key()),
            ),
        )
        .unwrap();
        let at = {
            let epoch = Epoch::from_unix_seconds(1.0);
            (epoch, epoch).try_to_inline().unwrap()
        };
        let first = storage::add_secret(
            &mut store,
            &alice,
            collection,
            "first public",
            b"synthetic first",
            at,
        )
        .unwrap();
        let second = storage::add_secret(
            &mut store,
            &alice,
            collection,
            "second public",
            b"synthetic second",
            at,
        )
        .unwrap();
        let observed =
            pollster::block_on(storage::ensure_and_snapshot(&mut store, collection, &alice))
                .unwrap();
        let original = envelope::recover(
            observed.store_snapshot(),
            observed.facts().unwrap(),
            first,
            &alice,
        )
        .unwrap()
        .remove(0);
        let second = envelope::recover(
            observed.store_snapshot(),
            observed.facts().unwrap(),
            second,
            &alice,
        )
        .unwrap()
        .remove(0);
        let mut fragment = entity! { ExclusiveId::force_ref(&first) @ metadata::tag: KIND_SECRET,
        metadata::name: "competing public", metadata::created_at: at, secret_body: second.body };
        let capability = fragment.put::<SimpleArchive, _>(key_delivery_definition().into_facts());
        let descriptor = entity! { metadata::tag: KIND_SECRET_RESOURCE,
        wrap_secret: first, secret_body: second.body, resource_collection: collection.handle(),
        resource_policy*: AdmissionPolicy::direct(alice.verifying_key()).binding(capability) };
        let competing_resource = fragment.put::<SimpleArchive, _>(descriptor.into_facts());
        fragment +=
            entity! { ExclusiveId::force_ref(&first) @ resource_handle: competing_resource };
        fragment += envelope::fragment(
            &envelope::BoundKey {
                secret: first,
                body: second.body,
                resource: competing_resource,
                dek: second.dek,
            },
            alice.verifying_key().to_bytes(),
        )
        .unwrap();
        store.commit(collection.source(), &alice, fragment).unwrap();
        let observed =
            pollster::block_on(storage::ensure_and_snapshot(&mut store, collection, &alice))
                .unwrap();
        assert!(
            observed.open(first, &alice).is_err(),
            "old raw open still reports competing values"
        );
        assert_eq!(
            &*open_bound_raw(
                observed.store_snapshot(),
                observed.facts().unwrap(),
                first,
                original.body,
                original.resource,
                &alice
            )
            .unwrap(),
            b"synthetic first"
        );
        assert_eq!(
            &*open_bound_raw(
                observed.store_snapshot(),
                observed.facts().unwrap(),
                first,
                second.body,
                competing_resource,
                &alice
            )
            .unwrap(),
            b"synthetic second"
        );
        assert!(open_bound_raw(
            observed.store_snapshot(),
            observed.facts().unwrap(),
            first,
            original.body,
            competing_resource,
            &alice
        )
        .is_err());
        assert!(open_bound_raw(
            observed.store_snapshot(),
            observed.facts().unwrap(),
            first,
            original.body,
            original.resource,
            &bob
        )
        .is_err());
    }
}
