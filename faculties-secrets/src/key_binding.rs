//! Subject-signed encryption-key bindings for ML-DSA-44 Secrets recipients.
//!
//! ML-DSA-44 keys sign commits and capability proofs, while DEK envelopes wrap
//! to an X25519 key derived from an Ed25519 public key. Each authorized
//! ML-DSA-44 subject `H` binds its own recipient encryption key `E` by signing
//! a content-addressed `SimpleArchive` payload `P` (optionally superseding
//! prior payload handles of `H`). Any Secrets collection writer may commit the
//! signed attestation fragment, so READ-only delegated guests need no Secrets
//! WRITE authority to bind or rotate their encryption key.
//!
//! Readers verify `H`'s ML-DSA-44 signature on every candidate payload before
//! resolving causal heads. Unordered maximal heads that disagree on `E` fail
//! closed (`Conflict`) and withhold new envelopes for `H` until `H` signs a
//! superseding resolution. Superseding a key never retracts already-delivered
//! envelopes.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{bail, Result};
use ed25519_dalek::VerifyingKey;
use triblespace::core::blob::encodings::simplearchive::SimpleArchive;
use triblespace::core::blob::{Blob, TryFromBlob};
use triblespace::core::capability::keyed::Principal;
use triblespace::core::collection::CollectionHandle;
use triblespace::core::inline::{encodings::hash::Handle, Inline};
use triblespace::core::metadata;
use triblespace::core::query::TriblePattern;
use triblespace::core::repo::BlobStoreGet;
use triblespace::core::signing::{
    self, PublicKey, Signer, SigningPublicKey, SigningSignature, SCHEME_ML_DSA_44,
};
use triblespace::prelude::*;

use crate::schema::{
    key_binding_payload, key_binding_recipient, key_binding_signature, key_binding_subject,
    key_binding_supersedes, KEY_BINDING_DOMAIN_MAGIC, KIND_ENCRYPTION_KEY_BINDING,
    KIND_KEY_BINDING_ATTESTATION,
};
use crate::RecipientPublicKey;

/// Content-addressed handle of one signed encryption-key binding payload.
pub type BindingPayloadHandle = Inline<Handle<SimpleArchive>>;

/// Result of resolving an authorized ML-DSA-44 subject's recipient encryption key.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum EncryptionKeyResolution {
    /// All verified maximal heads agree on one canonical recipient encryption key.
    Resolved {
        key: VerifyingKey,
        heads: BTreeSet<BindingPayloadHandle>,
    },
    /// Verified maximal heads disagree on the recipient encryption key; fail closed
    /// and withhold new envelopes for this subject until resolved.
    Conflict {
        keys: BTreeSet<RecipientPublicKey>,
        heads: BTreeSet<BindingPayloadHandle>,
    },
    /// One or more observed attestations for this subject (or the subject's
    /// public-key blob itself) could not be read from the store yet, so causal
    /// head resolution is incomplete. Fail closed rather than selecting an
    /// earlier readable binding.
    Unavailable { missing_blobs: BTreeSet<[u8; 32]> },
    /// No verified binding signed by this subject is present in the observed
    /// facts, and no observed attestation for this subject was blocked on
    /// unavailable blobs.
    Missing,
}

fn validate_recipient_key(recipient: VerifyingKey) -> Result<()> {
    if recipient.is_weak() || recipient.to_edwards().compress().to_bytes() != recipient.to_bytes() {
        bail!("recipient encryption key must be a canonical, non-weak Ed25519 key");
    }
    Ok(())
}

fn signed_message(payload: BindingPayloadHandle) -> [u8; 48] {
    let mut message = [0u8; 48];
    message[..16].copy_from_slice(&KEY_BINDING_DOMAIN_MAGIC);
    message[16..].copy_from_slice(&payload.raw);
    message
}

/// Sign an encryption-key binding for `signer` (must be ML-DSA-44) naming
/// `recipient` and superseding `supersedes`. Returns the content-addressed
/// payload handle and an attestation fragment carrying the payload blob,
/// detached signature blob, and `signer`'s public-key blob.
///
/// Zero Ed25519 signing is performed: `recipient` is a public key only.
pub fn sign_binding(
    signer: &Signer,
    recipient: VerifyingKey,
    supersedes: &[BindingPayloadHandle],
) -> Result<(BindingPayloadHandle, Fragment)> {
    if signer.scheme() != SCHEME_ML_DSA_44 {
        bail!(
            "encryption-key binding requires an ML-DSA-44 signer; got {:X}",
            signer.scheme()
        );
    }
    validate_recipient_key(recipient)?;
    let public_key = signer.public_key();
    let subject = public_key.get_handle();
    let supersedes: BTreeSet<BindingPayloadHandle> = supersedes.iter().copied().collect();
    let payload_fragment = entity! {
        metadata::tag: KIND_ENCRYPTION_KEY_BINDING,
        key_binding_subject: subject,
        key_binding_recipient: recipient,
        key_binding_supersedes*: supersedes,
    };
    let mut fragment = Fragment::empty();
    let payload = fragment.put::<SimpleArchive, _>(payload_fragment.facts().clone());
    let signature_blob = signer
        .sign(&signed_message(payload))
        .map_err(|error| anyhow::anyhow!("sign encryption-key binding: {error}"))?;
    let signature = fragment.put::<SigningSignature, _>(signature_blob);
    fragment.put::<SigningPublicKey, _>(public_key);
    fragment += entity! {
        metadata::tag: KIND_KEY_BINDING_ATTESTATION,
        key_binding_subject: subject,
        key_binding_payload: payload,
        key_binding_signature: signature,
    };
    Ok((payload, fragment))
}

/// Prepare a binding fragment for `signer -> recipient` only when `facts` does
/// not already resolve `signer` to `recipient`.
///
/// If `facts` already resolves to `recipient`, returns `Ok(None)`.
/// If `facts` resolves to a different key or has a conflict, signs a
/// superseding binding over all current maximal heads so the register advances
/// cleanly without leaving a fork behind.
pub fn ensure_binding<R: BlobStoreGet, P: TriblePattern>(
    reader: &R,
    facts: Option<&P>,
    signer: &Signer,
    recipient: VerifyingKey,
) -> Result<Option<(BindingPayloadHandle, Fragment)>> {
    let subject = signer.public_key().get_handle();
    let supersedes: Vec<BindingPayloadHandle> = match facts
        .map(|facts| resolve_encryption_key(reader, facts, subject))
        .unwrap_or(EncryptionKeyResolution::Missing)
    {
        EncryptionKeyResolution::Resolved { key, .. } if key == recipient => return Ok(None),
        EncryptionKeyResolution::Resolved { heads, .. }
        | EncryptionKeyResolution::Conflict { heads, .. } => heads.into_iter().collect(),
        EncryptionKeyResolution::Unavailable { missing_blobs } => {
            bail!(
                "cannot update encryption-key binding: {} observed binding blob(s) are unavailable locally",
                missing_blobs.len()
            );
        }
        EncryptionKeyResolution::Missing => Vec::new(),
    };
    sign_binding(signer, recipient, &supersedes).map(Some)
}

/// Resolve `subject`'s current recipient encryption key from verified ML-DSA-44
/// attestations in `facts`.
///
/// Distinguishes unavailable blobs from read-and-invalid attestations:
/// - If any observed attestation for `subject` has an unreadable signature or
///   (after signature verification) unreadable payload blob, or if `subject`'s
///   own public-key blob cannot be read while attestations exist, returns
///   `Unavailable` rather than selecting an earlier readable binding.
/// - Attestations whose signature or payload is read and fails verification
///   are ignored without poisoning valid readable bindings.
/// - Maximal heads are computed solely over verified payloads; if two or more
///   verified maximal heads disagree on the recipient key, returns `Conflict`.
pub fn resolve_encryption_key<R: BlobStoreGet, P: TriblePattern>(
    reader: &R,
    facts: &P,
    subject: Principal,
) -> EncryptionKeyResolution {
    let attestations: Vec<(BindingPayloadHandle, Inline<Handle<SigningSignature>>)> = find!(
        (
            payload: BindingPayloadHandle,
            signature: Inline<Handle<SigningSignature>>,
        ),
        pattern!(facts, [{
            _?att @
                metadata::tag: KIND_KEY_BINDING_ATTESTATION,
                key_binding_subject: subject,
                key_binding_payload: ?payload,
                key_binding_signature: ?signature,
        }])
    )
    .collect();
    if attestations.is_empty() {
        return EncryptionKeyResolution::Missing;
    }

    let Ok(key_blob) = reader.get::<Blob<SigningPublicKey>, _>(subject) else {
        return EncryptionKeyResolution::Unavailable {
            missing_blobs: BTreeSet::from([subject.raw]),
        };
    };
    if key_blob.get_handle() != subject {
        return EncryptionKeyResolution::Missing;
    }
    let Ok(public_key) = PublicKey::try_from_blob(key_blob) else {
        return EncryptionKeyResolution::Missing;
    };
    if public_key.scheme() != SCHEME_ML_DSA_44.raw() || public_key.validate().is_err() {
        return EncryptionKeyResolution::Missing;
    }

    // Verified payload handle -> (canonical recipient key, superseded payload handles).
    let mut verified: BTreeMap<
        BindingPayloadHandle,
        (VerifyingKey, BTreeSet<BindingPayloadHandle>),
    > = BTreeMap::new();
    let mut invalid_payloads: BTreeSet<BindingPayloadHandle> = BTreeSet::new();
    let mut unread_by_payload: BTreeMap<BindingPayloadHandle, BTreeSet<[u8; 32]>> = BTreeMap::new();

    for (payload, signature) in attestations {
        if verified.contains_key(&payload) || invalid_payloads.contains(&payload) {
            continue;
        }
        let sig_blob = match reader.get::<Blob<SigningSignature>, _>(signature) {
            Ok(blob) => blob,
            Err(_) => {
                unread_by_payload
                    .entry(payload)
                    .or_default()
                    .insert(signature.raw);
                continue;
            }
        };
        if sig_blob.get_handle() != signature {
            continue;
        }
        if signing::verify(&public_key, &signed_message(payload), &sig_blob.bytes).is_err() {
            continue;
        }
        let payload_blob = match reader.get::<Blob<SimpleArchive>, _>(payload) {
            Ok(blob) => blob,
            Err(_) => {
                unread_by_payload
                    .entry(payload)
                    .or_default()
                    .insert(payload.raw);
                continue;
            }
        };
        if payload_blob.get_handle() != payload {
            invalid_payloads.insert(payload);
            continue;
        }
        let Ok(payload_facts) = TribleSet::try_from_blob(payload_blob) else {
            invalid_payloads.insert(payload);
            continue;
        };
        let Some((recipient, supersedes)) = parse_payload(&payload_facts, subject) else {
            invalid_payloads.insert(payload);
            continue;
        };
        verified.insert(payload, (recipient, supersedes));
    }

    let mut missing_blobs: BTreeSet<[u8; 32]> = BTreeSet::new();
    for (payload, blobs) in unread_by_payload {
        if !verified.contains_key(&payload) && !invalid_payloads.contains(&payload) {
            missing_blobs.extend(blobs);
        }
    }
    if !missing_blobs.is_empty() {
        return EncryptionKeyResolution::Unavailable { missing_blobs };
    }

    if verified.is_empty() {
        return EncryptionKeyResolution::Missing;
    }

    let mut superseded: BTreeSet<BindingPayloadHandle> = BTreeSet::new();
    for (payload, (_, prevs)) in &verified {
        for prev in prevs {
            if prev != payload {
                superseded.insert(*prev);
            }
        }
    }

    let mut heads = BTreeSet::new();
    let mut keys = BTreeSet::new();
    let mut sole_key = None;
    for (payload, (recipient, _)) in &verified {
        if !superseded.contains(payload) {
            heads.insert(*payload);
            keys.insert(recipient.to_bytes());
            sole_key = Some(*recipient);
        }
    }

    match keys.len() {
        0 => EncryptionKeyResolution::Missing,
        1 => EncryptionKeyResolution::Resolved {
            key: sole_key.expect("one key present"),
            heads,
        },
        _ => EncryptionKeyResolution::Conflict { keys, heads },
    }
}

fn parse_payload(
    facts: &TribleSet,
    expected_subject: Principal,
) -> Option<(VerifyingKey, BTreeSet<BindingPayloadHandle>)> {
    let mut entities = find!(
        entity: Id,
        pattern!(facts, [{ ?entity @ metadata::tag: KIND_ENCRYPTION_KEY_BINDING }])
    );
    let entity = entities.next()?;
    if entities.any(|other| other != entity) {
        return None;
    }

    let mut subjects = find!(
        subject: Principal,
        pattern!(facts, [{ entity @ key_binding_subject: ?subject }])
    );
    let subject = subjects.next()?;
    if subject != expected_subject || subjects.any(|other| other != expected_subject) {
        return None;
    }

    let mut recipients = find!(
        recipient: VerifyingKey,
        pattern!(facts, [{ entity @ key_binding_recipient: ?recipient }])
    );
    let recipient = recipients.next()?;
    if recipients.any(|other| other != recipient) || validate_recipient_key(recipient).is_err() {
        return None;
    }

    let supersedes: BTreeSet<BindingPayloadHandle> = find!(
        prev: BindingPayloadHandle,
        pattern!(facts, [{ entity @ key_binding_supersedes: ?prev }])
    )
    .collect();
    Some((recipient, supersedes))
}

/// Convenience helper: check if a collection handle's descriptor is a keyed
/// (ML-DSA-44) Secrets collection rather than a legacy Ed25519 one.
pub fn descriptor_has_ml_dsa_44_bindings(descriptor: &TribleSet) -> bool {
    !triblespace::core::collection::successor::ml_dsa_44_bindings(descriptor).is_empty()
}

/// Keep the imported type referenced for callers inspecting keyed resources.
pub fn resource_has_ml_dsa_44_bindings(descriptor: &TribleSet, carrier: Id) -> bool {
    !triblespace::core::collection::successor::ml_dsa_44_resource_bindings(descriptor, carrier)
        .is_empty()
}

/// Check that a collection handle exists and has readable descriptor facts.
pub(crate) fn read_descriptor<R: BlobStoreGet>(
    reader: &R,
    handle: CollectionHandle,
) -> Option<TribleSet> {
    let blob: Blob<SimpleArchive> = reader.get(handle).ok()?;
    (blob.get_handle() == handle)
        .then(|| TribleSet::try_from_blob(blob).ok())
        .flatten()
}

#[cfg(test)]
mod tests {
    use ed25519_dalek::SigningKey;
    use triblespace::core::repo::memoryrepo::MemoryRepo;
    use triblespace::core::repo::SnapshotSource;

    use super::*;

    fn commit_fragment(store: &mut MemoryRepo, facts: &mut TribleSet, fragment: Fragment) {
        use triblespace::core::blob::encodings::UnknownBlob;
        use triblespace::core::repo::{BlobStoreList, BlobStorePut};
        let (_, frag_facts, _, mut blobs) = fragment.into_parts();
        let reader = blobs.snapshot().unwrap();
        for info in reader.blobs() {
            let info = info.unwrap();
            let blob: Blob<UnknownBlob> = reader.get(info.handle).unwrap();
            store.put::<UnknownBlob, _>(blob).unwrap();
        }
        facts.union(frag_facts);
    }

    #[test]
    fn valid_binding_rotation_replay_and_forgery_resistance() {
        let alice = Signer::ml_dsa_44_from_seed(&[11; 32]).unwrap();
        let mallory = Signer::ml_dsa_44_from_seed(&[12; 32]).unwrap();
        let e1 = SigningKey::from_bytes(&[21; 32]).verifying_key();
        let e2 = SigningKey::from_bytes(&[22; 32]).verifying_key();
        let e_bad = SigningKey::from_bytes(&[23; 32]).verifying_key();
        let mut store = MemoryRepo::default();
        let mut facts = TribleSet::new();

        // Missing before publication.
        let alice_h = alice.public_key().get_handle();
        assert_eq!(
            resolve_encryption_key(&store.snapshot().unwrap(), &facts, alice_h),
            EncryptionKeyResolution::Missing
        );

        // Initial binding resolves to e1.
        let (p1, frag1) = sign_binding(&alice, e1, &[]).unwrap();
        commit_fragment(&mut store, &mut facts, frag1);
        assert_eq!(
            resolve_encryption_key(&store.snapshot().unwrap(), &facts, alice_h),
            EncryptionKeyResolution::Resolved {
                key: e1,
                heads: BTreeSet::from([p1]),
            }
        );

        // Mallory forges an attestation claiming alice -> e_bad signed by mallory.
        let fake_payload = entity! {
            metadata::tag: KIND_ENCRYPTION_KEY_BINDING,
            key_binding_subject: alice_h,
            key_binding_recipient: e_bad,
            key_binding_supersedes: p1,
        };
        let mut fake = Fragment::empty();
        let fake_p = fake.put::<SimpleArchive, _>(fake_payload.facts().clone());
        let fake_sig =
            fake.put::<SigningSignature, _>(mallory.sign(&signed_message(fake_p)).unwrap());
        fake += entity! {
            metadata::tag: KIND_KEY_BINDING_ATTESTATION,
            key_binding_subject: alice_h,
            key_binding_payload: fake_p,
            key_binding_signature: fake_sig,
        };
        commit_fragment(&mut store, &mut facts, fake);
        // Forged attestation is completely ignored; e1 still resolves.
        assert_eq!(
            resolve_encryption_key(&store.snapshot().unwrap(), &facts, alice_h),
            EncryptionKeyResolution::Resolved {
                key: e1,
                heads: BTreeSet::from([p1]),
            }
        );

        // Alice rotates to e2 superseding p1.
        let (p2, frag2) = sign_binding(&alice, e2, &[p1]).unwrap();
        commit_fragment(&mut store, &mut facts, frag2);
        assert_eq!(
            resolve_encryption_key(&store.snapshot().unwrap(), &facts, alice_h),
            EncryptionKeyResolution::Resolved {
                key: e2,
                heads: BTreeSet::from([p2]),
            }
        );

        // Replaying p1 does not resurrect e1.
        let (_, replay1) = sign_binding(&alice, e1, &[]).unwrap();
        commit_fragment(&mut store, &mut facts, replay1);
        assert_eq!(
            resolve_encryption_key(&store.snapshot().unwrap(), &facts, alice_h),
            EncryptionKeyResolution::Resolved {
                key: e2,
                heads: BTreeSet::from([p2]),
            }
        );
    }

    #[test]
    fn concurrent_fork_fails_closed_until_subject_signs_resolution() {
        let alice = Signer::ml_dsa_44_from_seed(&[31; 32]).unwrap();
        let alice_h = alice.public_key().get_handle();
        let e1 = SigningKey::from_bytes(&[32; 32]).verifying_key();
        let e2 = SigningKey::from_bytes(&[33; 32]).verifying_key();
        let e3 = SigningKey::from_bytes(&[34; 32]).verifying_key();
        let mut store = MemoryRepo::default();
        let mut facts = TribleSet::new();

        // Two unordered bindings signed by alice with different keys -> Conflict!
        let (p1, frag1) = sign_binding(&alice, e1, &[]).unwrap();
        let (p2, frag2) = sign_binding(&alice, e2, &[]).unwrap();
        commit_fragment(&mut store, &mut facts, frag1);
        commit_fragment(&mut store, &mut facts, frag2);
        assert_eq!(
            resolve_encryption_key(&store.snapshot().unwrap(), &facts, alice_h),
            EncryptionKeyResolution::Conflict {
                keys: BTreeSet::from([e1.to_bytes(), e2.to_bytes()]),
                heads: BTreeSet::from([p1, p2]),
            }
        );

        // ensure_binding resolves the conflict by superseding both heads.
        let (p3, frag3) = ensure_binding(&store.snapshot().unwrap(), Some(&facts), &alice, e3)
            .unwrap()
            .expect("must sign superseding binding");
        commit_fragment(&mut store, &mut facts, frag3);
        assert_eq!(
            resolve_encryption_key(&store.snapshot().unwrap(), &facts, alice_h),
            EncryptionKeyResolution::Resolved {
                key: e3,
                heads: BTreeSet::from([p3]),
            }
        );

        // Calling ensure_binding again with e3 is a no-op.
        assert!(
            ensure_binding(&store.snapshot().unwrap(), Some(&facts), &alice, e3)
                .unwrap()
                .is_none()
        );
    }

    #[derive(Debug)]
    struct FilteredError(String);
    impl std::fmt::Display for FilteredError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(&self.0)
        }
    }
    impl std::error::Error for FilteredError {}

    struct WithoutBlobs<R> {
        inner: R,
        hidden: BTreeSet<[u8; 32]>,
    }
    impl<R: BlobStoreGet> BlobStoreGet for WithoutBlobs<R> {
        type GetError<E: std::error::Error + Send + Sync + 'static> = FilteredError;
        fn get<T, S>(
            &self,
            handle: Inline<Handle<S>>,
        ) -> std::result::Result<T, Self::GetError<<T as TryFromBlob<S>>::Error>>
        where
            S: triblespace::core::blob::BlobEncoding + 'static,
            T: TryFromBlob<S>,
            Handle<S>: triblespace::core::inline::InlineEncoding,
        {
            if self.hidden.contains(&handle.raw) {
                return Err(FilteredError("blob not yet local".into()));
            }
            self.inner
                .get::<T, S>(handle)
                .map_err(|error| FilteredError(error.to_string()))
        }
    }

    #[test]
    fn unavailable_rotation_blobs_fail_closed_and_proven_invalid_attestations_do_not() {
        let alice = Signer::ml_dsa_44_from_seed(&[41; 32]).unwrap();
        let mallory = Signer::ml_dsa_44_from_seed(&[42; 32]).unwrap();
        let alice_h = alice.public_key().get_handle();
        let e1 = SigningKey::from_bytes(&[43; 32]).verifying_key();
        let e2 = SigningKey::from_bytes(&[44; 32]).verifying_key();
        let e_bad = SigningKey::from_bytes(&[45; 32]).verifying_key();
        let mut store = MemoryRepo::default();
        let mut facts = TribleSet::new();

        // Initial binding p1 -> e1, then rotation p2 -> e2 superseding p1.
        let (p1, frag1) = sign_binding(&alice, e1, &[]).unwrap();
        commit_fragment(&mut store, &mut facts, frag1);
        let (p2, frag2) = sign_binding(&alice, e2, &[p1]).unwrap();
        let sig2: Inline<Handle<SigningSignature>> = find!(
            s: Inline<Handle<SigningSignature>>,
            pattern!(frag2.facts(), [{
                _?att @
                    metadata::tag: KIND_KEY_BINDING_ATTESTATION,
                    key_binding_subject: alice_h,
                    key_binding_payload: p2,
                    key_binding_signature: ?s,
            }])
        )
        .next()
        .unwrap();
        commit_fragment(&mut store, &mut facts, frag2);

        let full = store.snapshot().unwrap();
        assert_eq!(
            resolve_encryption_key(&full, &facts, alice_h),
            EncryptionKeyResolution::Resolved {
                key: e2,
                heads: BTreeSet::from([p2]),
            }
        );

        // Partial replication case 1: p2's signature blob has not arrived yet.
        // Must NOT fall back to the older readable binding p1 -> e1.
        let no_sig2 = WithoutBlobs {
            inner: full.clone(),
            hidden: BTreeSet::from([sig2.raw]),
        };
        assert_eq!(
            resolve_encryption_key(&no_sig2, &facts, alice_h),
            EncryptionKeyResolution::Unavailable {
                missing_blobs: BTreeSet::from([sig2.raw]),
            }
        );
        assert!(
            ensure_binding(&no_sig2, Some(&facts), &alice, e2).is_err(),
            "ensure_binding must refuse rather than minting a conflicting binding while blobs are unavailable"
        );

        // Partial replication case 2: p2's signature verifies, but p2's payload blob is missing.
        let no_p2 = WithoutBlobs {
            inner: full.clone(),
            hidden: BTreeSet::from([p2.raw]),
        };
        assert_eq!(
            resolve_encryption_key(&no_p2, &facts, alice_h),
            EncryptionKeyResolution::Unavailable {
                missing_blobs: BTreeSet::from([p2.raw]),
            }
        );

        // Partial replication case 3: alice's public-key blob itself is unavailable while attestations exist.
        let no_pk = WithoutBlobs {
            inner: full.clone(),
            hidden: BTreeSet::from([alice_h.raw]),
        };
        assert_eq!(
            resolve_encryption_key(&no_pk, &facts, alice_h),
            EncryptionKeyResolution::Unavailable {
                missing_blobs: BTreeSet::from([alice_h.raw]),
            }
        );

        // Proven-invalid forged attestation whose payload blob is missing must NOT
        // make alice Unavailable: the signature blob is read and fails verification.
        let forged_payload = entity! {
            metadata::tag: KIND_ENCRYPTION_KEY_BINDING,
            key_binding_subject: alice_h,
            key_binding_recipient: e_bad,
        };
        let mut forged_frag = Fragment::empty();
        let forged_p = forged_frag.put::<SimpleArchive, _>(forged_payload.facts().clone());
        let forged_sig = forged_frag
            .put::<SigningSignature, _>(mallory.sign(&signed_message(forged_p)).unwrap());
        forged_frag += entity! {
            metadata::tag: KIND_KEY_BINDING_ATTESTATION,
            key_binding_subject: alice_h,
            key_binding_payload: forged_p,
            key_binding_signature: forged_sig,
        };
        commit_fragment(&mut store, &mut facts, forged_frag);
        let full_with_forged = store.snapshot().unwrap();
        let hide_forged_payload = WithoutBlobs {
            inner: full_with_forged,
            hidden: BTreeSet::from([forged_p.raw]),
        };
        assert_eq!(
            resolve_encryption_key(&hide_forged_payload, &facts, alice_h),
            EncryptionKeyResolution::Resolved {
                key: e2,
                heads: BTreeSet::from([p2]),
            }
        );
    }
}
