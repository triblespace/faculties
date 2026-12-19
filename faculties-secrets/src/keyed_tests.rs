use ed25519_dalek::SigningKey;
use hifitime::Epoch;
use triblespace::core::blob::encodings::simplearchive::SimpleArchive;
use triblespace::core::blob::IntoBlob;
use triblespace::core::capability::policy::{resource_handle, resource_policy, AdmissionPolicy};
use triblespace::core::collection::successor::quorum_binding;
use triblespace::core::collection::{descriptor, ACTION_READ, ACTION_WRITE};
use triblespace::core::metadata;
use triblespace::core::repo::pile::{Pile, PileSnapshot};
use triblespace::core::repo::{BlobStorePut, CapabilityProofRead, KeyedProofRead, SnapshotSource};
use triblespace::core::signing::{Signer, SigningPublicKey};
use triblespace::prelude::*;

use super::*;
use crate::item::{self, FieldInput, FieldValue, ItemInput};
use crate::key_binding::{ensure_binding, sign_binding};
use crate::key_delivery_definition;
use crate::record::{self, Delivery};
use crate::resource::{self, DeliveryLimits, SecretTarget};
use crate::schema::{
    resource_vault, COLONY_VAULT, KIND_SECRET_RESOURCE, KIND_SECRET_VAULT, ROLE_PASSWORD,
    ROLE_USERNAME,
};

struct KeyedHost {
    signer: Signer,
    enc: SigningKey,
}

impl KeyedHost {
    fn new(pq_seed: u8, enc_seed: u8) -> Self {
        Self {
            signer: Signer::ml_dsa_44_from_seed(&[pq_seed; 32]).unwrap(),
            enc: SigningKey::from_bytes(&[enc_seed; 32]),
        }
    }

    fn principal(&self) -> triblespace::core::capability::keyed::Principal {
        self.signer.public_key().get_handle()
    }
}

struct KeyedColony {
    _file: tempfile::NamedTempFile,
    store: Pile,
    collection: SecretsCollection,
    a: KeyedHost,
    b: KeyedHost,
    c: KeyedHost,
    guest: KeyedHost,
}

fn at(sec: i64) -> IntervalValue {
    let e = Epoch::from_unix_seconds(sec as f64);
    (e, e).try_to_inline().unwrap()
}

fn keyed_colony() -> KeyedColony {
    let a = KeyedHost::new(1, 101);
    let b = KeyedHost::new(2, 102);
    let c = KeyedHost::new(3, 103);
    let guest = KeyedHost::new(4, 104);
    let file = tempfile::NamedTempFile::new().unwrap();
    let mut store = Pile::open_as_keyed(file.path(), a.principal()).unwrap();
    for host in [&a, &b, &c, &guest] {
        store
            .put::<SigningPublicKey, _>(host.signer.public_key())
            .unwrap();
    }
    let roots = [
        a.signer.public_key(),
        b.signer.public_key(),
        c.signer.public_key(),
    ];
    let read = quorum_binding(
        entity! { triblespace::core::capability::capability_action: ACTION_READ },
        roots.clone(),
        1,
    )
    .unwrap();
    let write = quorum_binding(
        entity! { triblespace::core::capability::capability_action: ACTION_WRITE },
        roots,
        1,
    )
    .unwrap();
    let desc = descriptor::named_with_policies::<SimpleArchive>("secrets-pq", read + write);
    let source = store.register_collection::<SimpleArchive>(desc).unwrap();
    let collection = SecretsCollection::from_source(&mut store, source).unwrap();
    KeyedColony {
        _file: file,
        store,
        collection,
        a,
        b,
        c,
        guest,
    }
}

fn observe_keyed(
    store: &mut Pile,
    collection: SecretsCollection,
    host: &KeyedHost,
) -> Result<SecretsSnapshot<PileSnapshot>> {
    pollster::block_on(async {
        store
            .ensure_attached_keyed(collection.succinct(), &host.signer)
            .await?;
        store
            .ensure_attached_keyed(collection.rank9(), &host.signer)
            .await
    })?;
    snapshot(store.snapshot().unwrap(), collection)
}

fn commit_keyed(
    store: &mut Pile,
    collection: SecretsCollection,
    host: &KeyedHost,
    fragment: Fragment,
) -> Result<()> {
    store
        .commit_keyed(collection.source(), &host.signer, fragment)
        .map_err(|error| anyhow::anyhow!("commit_keyed: {error}"))?;
    Ok(())
}

fn login_fields() -> [FieldInput<'static>; 2] {
    [
        FieldInput {
            role: ROLE_USERNAME,
            label: None,
            value: FieldValue::Text("alice@example"),
        },
        FieldInput {
            role: ROLE_PASSWORD,
            label: None,
            value: FieldValue::Text("synthetic-pw-pq"),
        },
    ]
}

#[test]
fn keyed_colony_sealing_delivers_to_bound_hosts_withholds_unbound_and_uses_zero_ed25519_proofs() {
    let mut col = keyed_colony();
    let collection = col.collection;

    // Host B publishes its ML-DSA-44 -> X25519 binding; Host C has not yet.
    let (_, b_bind) = sign_binding(&col.b.signer, col.b.enc.verifying_key(), &[]).unwrap();
    commit_keyed(&mut col.store, collection, &col.b, b_bind).unwrap();

    // Host A seals a raw secret and a structured login into the keyed colony vault.
    let raw = add_secret_to_colony_with(
        &mut col.store,
        &col.a.enc,
        Some(&col.a.signer),
        collection,
        |s| observe_keyed(s, collection, &col.a),
        |s, f| commit_keyed(s, collection, &col.a, f),
        "pq raw",
        b"synthetic-pq-raw",
        at(10),
        Epoch::from_unix_seconds(10.0),
    )
    .unwrap();
    assert_eq!(raw.delivered, 1, "only Host B has a binding so far");

    let fields = login_fields();
    let item = add_item_to_colony_with(
        &mut col.store,
        &col.a.enc,
        Some(&col.a.signer),
        collection,
        |s| observe_keyed(s, collection, &col.a),
        |s, f| commit_keyed(s, collection, &col.a, f),
        "pq login",
        ItemInput {
            fields: &fields,
            attachments: &[],
        },
        at(11),
        Epoch::from_unix_seconds(11.0),
    )
    .unwrap();
    assert_eq!(item.vault, raw.vault, "same intrinsic keyed colony vault");
    assert_eq!(item.delivered, 1);

    let view = observe_keyed(&mut col.store, collection, &col.a).unwrap();
    // Zero legacy Ed25519 capability proofs anywhere in the store.
    assert_eq!(view.store_snapshot().proofs().unwrap().count(), 0);
    // Hosts A and B open both; Host C is withheld until it publishes its binding.
    assert_eq!(
        view.open(raw.secret, &col.a.enc).unwrap(),
        b"synthetic-pq-raw"
    );
    assert_eq!(
        view.open(raw.secret, &col.b.enc).unwrap(),
        b"synthetic-pq-raw"
    );
    assert!(view.open(raw.secret, &col.c.enc).is_err());
    assert_eq!(
        item::open(
            view.store_snapshot().clone(),
            view.facts().unwrap(),
            item.secret,
            &col.a.enc,
        )
        .unwrap()
        .len(),
        1
    );
    assert_eq!(
        item::open(
            view.store_snapshot().clone(),
            view.facts().unwrap(),
            item.secret,
            &col.b.enc,
        )
        .unwrap()
        .len(),
        1
    );
    assert!(item::open(
        view.store_snapshot().clone(),
        view.facts().unwrap(),
        item.secret,
        &col.c.enc,
    )
    .is_err());
    drop(view);

    // Host C publishes its binding; Host A runs maintenance -> C gets both!
    let (_, c_bind) = sign_binding(&col.c.signer, col.c.enc.verifying_key(), &[]).unwrap();
    commit_keyed(&mut col.store, collection, &col.c, c_bind).unwrap();
    let view = observe_keyed(&mut col.store, collection, &col.a).unwrap();
    let (envelopes, count) = prepare_recipient_envelopes(
        &view,
        collection,
        &col.a.enc,
        &[],
        Epoch::from_unix_seconds(12.0),
    )
    .unwrap();
    assert_eq!(count, 2, "raw + item delivered to newly bound Host C");
    drop(view);
    commit_keyed(&mut col.store, collection, &col.a, envelopes).unwrap();

    let after = observe_keyed(&mut col.store, collection, &col.a).unwrap();
    assert_eq!(
        after.open(raw.secret, &col.c.enc).unwrap(),
        b"synthetic-pq-raw"
    );
    assert_eq!(
        item::open(
            after.store_snapshot().clone(),
            after.facts().unwrap(),
            item.secret,
            &col.c.enc,
        )
        .unwrap()
        .len(),
        1
    );
    assert!(after.open(raw.secret, &col.guest.enc).is_err());
    assert_eq!(after.store_snapshot().proofs().unwrap().count(), 0);
}

#[test]
fn keyed_delegation_limits_readonly_guest_conflict_and_repeated_delegate_regression() {
    let mut col = keyed_colony();
    let collection = col.collection;
    let now = Epoch::from_unix_seconds(75.0);

    // Host A creates two colony secrets.
    let shared = add_secret_to_colony_with(
        &mut col.store,
        &col.a.enc,
        Some(&col.a.signer),
        collection,
        |s| observe_keyed(s, collection, &col.a),
        |s, f| commit_keyed(s, collection, &col.a, f),
        "shared one",
        b"shared-payload",
        at(10),
        now,
    )
    .unwrap();
    let kept = add_secret_to_colony_with(
        &mut col.store,
        &col.a.enc,
        Some(&col.a.signer),
        collection,
        |s| observe_keyed(s, collection, &col.a),
        |s, f| commit_keyed(s, collection, &col.a, f),
        "kept one",
        b"kept-payload",
        at(11),
        now,
    )
    .unwrap();

    // READ-only guest signs its encryption-key binding offline; Host A commits it.
    let (_, guest_bind) =
        sign_binding(&col.guest.signer, col.guest.enc.verifying_key(), &[]).unwrap();
    commit_keyed(&mut col.store, collection, &col.a, guest_bind).unwrap();

    // Host A grants guest on `shared.secret` only (window [50, 100), non-delegating).
    let view = observe_keyed(&mut col.store, collection, &col.a).unwrap();
    let limits = DeliveryLimits {
        not_before: Some(Epoch::from_unix_seconds(50.0)),
        expires_at: Some(Epoch::from_unix_seconds(100.0)),
    };
    let issued = resource::grant_keyed(
        &mut col.store,
        &col.a.signer,
        Some(&col.a.enc),
        &view,
        SecretTarget::Secret(shared.secret),
        col.guest.principal(),
        limits,
        false,
    )
    .unwrap();
    assert_eq!(
        issued.len(),
        1,
        "one ML-DSA-44 proof over own descriptor only"
    );
    drop(view);

    // Outside window -> 0 envelopes.
    let view = observe_keyed(&mut col.store, collection, &col.a).unwrap();
    let (_, before_count) = prepare_recipient_envelopes(
        &view,
        collection,
        &col.a.enc,
        &[SecretTarget::Secret(shared.secret)],
        Epoch::from_unix_seconds(49.0),
    )
    .unwrap();
    assert_eq!(before_count, 0);
    let (_, after_count) = prepare_recipient_envelopes(
        &view,
        collection,
        &col.a.enc,
        &[SecretTarget::Secret(shared.secret)],
        Epoch::from_unix_seconds(100.0),
    )
    .unwrap();
    assert_eq!(after_count, 0);

    // Inside window -> 1 envelope for guest, on `shared` only (never `kept`).
    let (envelopes, in_window) = prepare_recipient_envelopes(
        &view,
        collection,
        &col.a.enc,
        &[SecretTarget::Secret(shared.secret)],
        Epoch::from_unix_seconds(75.0),
    )
    .unwrap();
    assert_eq!(in_window, 1);
    drop(view);
    commit_keyed(&mut col.store, collection, &col.a, envelopes).unwrap();

    let view = observe_keyed(&mut col.store, collection, &col.a).unwrap();
    assert_eq!(
        view.open(shared.secret, &col.guest.enc).unwrap(),
        b"shared-payload"
    );
    assert!(view.open(kept.secret, &col.guest.enc).is_err());

    // Conflict fail-closed: guest creates a second unordered binding with a new key.
    let guest_enc2 = SigningKey::from_bytes(&[199; 32]);
    let (_, conflict_bind) =
        sign_binding(&col.guest.signer, guest_enc2.verifying_key(), &[]).unwrap();
    drop(view);
    commit_keyed(&mut col.store, collection, &col.a, conflict_bind).unwrap();

    // Grant guest on `kept.secret` too; conflict must withhold guest's envelope!
    let view = observe_keyed(&mut col.store, collection, &col.a).unwrap();
    resource::grant_keyed(
        &mut col.store,
        &col.a.signer,
        Some(&col.a.enc),
        &view,
        SecretTarget::Secret(kept.secret),
        col.guest.principal(),
        DeliveryLimits::default(),
        false,
    )
    .unwrap();
    drop(view);
    let view = observe_keyed(&mut col.store, collection, &col.a).unwrap();
    let (_, withheld) = prepare_recipient_envelopes(
        &view,
        collection,
        &col.a.enc,
        &[SecretTarget::Secret(kept.secret)],
        now,
    )
    .unwrap();
    assert_eq!(withheld, 0, "conflicting maximal bindings must fail closed");

    // Guest resolves conflict by superseding both heads -> `guest_enc2` receives `kept`.
    let (_, resolve_frag) = ensure_binding(
        view.store_snapshot(),
        view.facts(),
        &col.guest.signer,
        guest_enc2.verifying_key(),
    )
    .unwrap()
    .expect("must supersede conflicting heads");
    drop(view);
    commit_keyed(&mut col.store, collection, &col.a, resolve_frag).unwrap();
    let view = observe_keyed(&mut col.store, collection, &col.a).unwrap();
    let (resolved_env, resolved_count) = prepare_recipient_envelopes(
        &view,
        collection,
        &col.a.enc,
        &[SecretTarget::Secret(kept.secret)],
        now,
    )
    .unwrap();
    assert_eq!(resolved_count, 1);
    drop(view);
    commit_keyed(&mut col.store, collection, &col.a, resolved_env).unwrap();
    let view = observe_keyed(&mut col.store, collection, &col.a).unwrap();
    assert_eq!(
        view.open(kept.secret, &guest_enc2).unwrap(),
        b"kept-payload"
    );

    // Invoke-only non-delegating intermediate regression:
    // Root A grants S (invoke + delegate) on vault; S grants M (invoke-only) on vault;
    // M tries to grant back to S -> refused (zero new proofs), while S's earlier grant stands.
    let s = KeyedHost::new(11, 111);
    let m = KeyedHost::new(12, 112);
    let m2 = KeyedHost::new(13, 113);
    let t = KeyedHost::new(14, 114);
    for h in [&s, &m, &m2, &t] {
        col.store
            .put::<SigningPublicKey, _>(h.signer.public_key())
            .unwrap();
    }
    let vault = shared.vault;
    resource::grant_keyed(
        &mut col.store,
        &col.a.signer,
        None,
        &view,
        SecretTarget::Resource(vault),
        s.principal(),
        DeliveryLimits::default(),
        true,
    )
    .unwrap();
    drop(view);
    let view = observe_keyed(&mut col.store, collection, &col.a).unwrap();
    resource::grant_keyed(
        &mut col.store,
        &s.signer,
        None,
        &view,
        SecretTarget::Resource(vault),
        m.principal(),
        DeliveryLimits::default(),
        false,
    )
    .unwrap();
    drop(view);
    let view = observe_keyed(&mut col.store, collection, &col.a).unwrap();
    let proofs_before = view
        .store_snapshot()
        .keyed_proofs(triblespace::core::capability::CapabilityResource::from(
            vault,
        ))
        .unwrap()
        .len();
    assert!(
        resource::grant_keyed(
            &mut col.store,
            &m.signer,
            None,
            &view,
            SecretTarget::Resource(vault),
            s.principal(),
            DeliveryLimits::default(),
            false,
        )
        .is_err(),
        "invoke-only M must not be allowed to grant back to S"
    );
    let proofs_after = col
        .store
        .snapshot()
        .unwrap()
        .keyed_proofs(triblespace::core::capability::CapabilityResource::from(
            vault,
        ))
        .unwrap()
        .len();
    assert_eq!(proofs_before, proofs_after);

    // Positive control: S grants M2 (with delegate), M2 grants T -> T receives envelopes!
    resource::grant_keyed(
        &mut col.store,
        &s.signer,
        None,
        &view,
        SecretTarget::Resource(vault),
        m2.principal(),
        DeliveryLimits::default(),
        true,
    )
    .unwrap();
    drop(view);
    let view = observe_keyed(&mut col.store, collection, &col.a).unwrap();
    let issued_t = resource::grant_keyed(
        &mut col.store,
        &m2.signer,
        None,
        &view,
        SecretTarget::Resource(vault),
        t.principal(),
        DeliveryLimits::default(),
        false,
    )
    .unwrap();
    assert_eq!(issued_t.len(), 1);
    let (_, t_bind) = sign_binding(&t.signer, t.enc.verifying_key(), &[]).unwrap();
    drop(view);
    commit_keyed(&mut col.store, collection, &col.a, t_bind).unwrap();
    let view = observe_keyed(&mut col.store, collection, &col.a).unwrap();
    let (t_env, t_count) = prepare_recipient_envelopes(
        &view,
        collection,
        &col.a.enc,
        &[SecretTarget::Resource(vault)],
        now,
    )
    .unwrap();
    assert_eq!(t_count, 2, "T receives both colony vault secrets via M2");
    drop(view);
    commit_keyed(&mut col.store, collection, &col.a, t_env).unwrap();
    let view = observe_keyed(&mut col.store, collection, &col.a).unwrap();
    assert_eq!(view.open(shared.secret, &t.enc).unwrap(), b"shared-payload");
    assert_eq!(view.open(kept.secret, &t.enc).unwrap(), b"kept-payload");
    assert_eq!(view.store_snapshot().proofs().unwrap().count(), 0);
}

#[test]
fn planted_widening_vault_rejected_and_historical_colony_adopts_while_care_stays_private() {
    let mut col = keyed_colony();
    let collection = col.collection;
    let now = Epoch::from_unix_seconds(50.0);

    // Plant a forged COLONY_VAULT descriptor carrying an extra legacy Ed25519 binding.
    let genuine = colony_vault(
        &observe_keyed(&mut col.store, collection, &col.a).unwrap(),
        collection,
    )
    .unwrap();
    let roots = [
        col.a.signer.public_key(),
        col.b.signer.public_key(),
        col.c.signer.public_key(),
    ];
    let pq_binding = quorum_binding(key_delivery_definition(), roots, 1).unwrap();
    let mut planted = Fragment::empty();
    let legacy_def = key_delivery_definition();
    let legacy_cap = planted.put::<SimpleArchive, _>(legacy_def.facts().clone());
    planted += legacy_def;
    let bad_desc = entity! {
        metadata::tag: KIND_SECRET_RESOURCE,
        resource_vault: COLONY_VAULT,
        resource_policy*: pq_binding,
        resource_policy*: AdmissionPolicy::direct(col.guest.enc.verifying_key()).binding(legacy_cap),
    };
    let bad_handle = planted.put::<SimpleArchive, _>(bad_desc.facts().clone());
    planted.blobs_mut().union(bad_desc.blobs().clone());
    planted += entity! {
        ExclusiveId::force_ref(&COLONY_VAULT) @
            metadata::tag: KIND_SECRET_VAULT,
            metadata::name: "colony".to_owned(),
            resource_handle: bad_handle,
    };
    commit_keyed(&mut col.store, collection, &col.a, planted).unwrap();

    // Genuine colony_vault must reject the planted descriptor and still mint/select genuine.
    let view = observe_keyed(&mut col.store, collection, &col.a).unwrap();
    let chosen = colony_vault(&view, collection).unwrap();
    assert_eq!(chosen.resource, genuine.resource);
    assert_ne!(chosen.resource, bad_handle);
    drop(view);

    // Seed (1) a historical secret sealed under a legacy Ed25519 colony vault and
    // (2) a Care record sealed under a non-colony signer vault.
    let legacy_colony_vault =
        resource::colony_vault(&AdmissionPolicy::direct(col.a.enc.verifying_key()));
    let hist_secret = resource::seal_version(
        &col.a.enc,
        "historical colony secret",
        b"legacy-colony-value",
        at(1),
        Delivery::Vault(legacy_colony_vault.resource),
    )
    .unwrap();
    let care_vault =
        resource::create_keyed_signer_vault(&col.a.signer.public_key(), "care vault", at(2))
            .unwrap();
    let care_record = record::seal_as(
        &resource::SealOwner::Keyed {
            public_key: col.a.signer.public_key(),
            encryption_key: col.a.enc.verifying_key(),
        },
        "care obs",
        at(3),
        Delivery::Vault(care_vault.resource),
        |sealer| {
            let note = sealer.seal_blob::<blobencodings::UTF8String>(
                "private-care-note".to_owned().to_blob(),
                &[],
            )?;
            Ok(entity! { crate::schema::field_text: note }.into_facts())
        },
    )
    .unwrap();
    let (_, b_bind) = sign_binding(&col.b.signer, col.b.enc.verifying_key(), &[]).unwrap();
    commit_keyed(
        &mut col.store,
        collection,
        &col.a,
        legacy_colony_vault.fragment
            + hist_secret.fragment
            + care_vault.fragment
            + care_record.fragment
            + b_bind,
    )
    .unwrap();

    // Adopt into the keyed colony vault: historical colony secret adopts and reaches B;
    // Care stays private; second adopt is a no-op!
    let plan = adopt_into_colony_with(
        &mut col.store,
        &col.a.enc,
        Some(&col.a.signer),
        collection,
        |s| observe_keyed(s, collection, &col.a),
        |s, f| commit_keyed(s, collection, &col.a, f),
        now,
        false,
    )
    .unwrap();
    assert!(!plan.committed);
    assert_eq!(plan.adopted.len(), 1);
    assert_eq!(plan.adopted[0].secret, hist_secret.secret);

    let done = adopt_into_colony_with(
        &mut col.store,
        &col.a.enc,
        Some(&col.a.signer),
        collection,
        |s| observe_keyed(s, collection, &col.a),
        |s, f| commit_keyed(s, collection, &col.a, f),
        now,
        true,
    )
    .unwrap();
    assert!(done.committed);
    assert_eq!(done.adopted.len(), 1);
    assert_eq!(
        done.delivered, 1,
        "delivered to Host B via keyed colony vault"
    );

    let after = observe_keyed(&mut col.store, collection, &col.a).unwrap();
    assert_eq!(
        after.open(hist_secret.secret, &col.b.enc).unwrap(),
        b"legacy-colony-value"
    );
    assert!(
        record::open(
            after.store_snapshot().clone(),
            after.facts().unwrap(),
            care_record.secret,
            &col.b.enc,
        )
        .is_err(),
        "Care vault record must stay private"
    );
    drop(after);

    // Second adopt is idempotent.
    let second = adopt_into_colony_with(
        &mut col.store,
        &col.a.enc,
        Some(&col.a.signer),
        collection,
        |s| observe_keyed(s, collection, &col.a),
        |s, f| commit_keyed(s, collection, &col.a, f),
        now,
        true,
    )
    .unwrap();
    assert!(!second.committed);
    assert!(second.adopted.is_empty());
    assert_eq!(second.delivered, 0);
}

#[test]
fn keyed_delivery_withholds_on_unavailable_rotation_and_delivers_once_blobs_arrive() {
    use std::collections::BTreeSet;
    use triblespace::core::blob::TryFromBlob;
    use triblespace::core::capability::CapabilityResource;
    use triblespace::core::inline::{encodings::hash::Handle, Inline};
    use triblespace::core::repo::{BlobStoreGet, CapabilityProofRead, KeyedProofRead};
    use triblespace::core::signing::SigningSignature;

    #[derive(Debug)]
    struct PartialGetError(String);
    impl std::fmt::Display for PartialGetError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(&self.0)
        }
    }
    impl std::error::Error for PartialGetError {}

    struct PartialReader<R> {
        inner: R,
        hidden: BTreeSet<[u8; 32]>,
    }
    impl<R: BlobStoreGet> BlobStoreGet for PartialReader<R> {
        type GetError<E: std::error::Error + Send + Sync + 'static> = PartialGetError;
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
                return Err(PartialGetError(
                    "partial replication: blob not local".into(),
                ));
            }
            self.inner
                .get::<T, S>(handle)
                .map_err(|error| PartialGetError(error.to_string()))
        }
    }
    impl<R: CapabilityProofRead> CapabilityProofRead for PartialReader<R> {
        type ProofsError = R::ProofsError;
        type ProofIter<'a>
            = R::ProofIter<'a>
        where
            Self: 'a;
        fn proofs<'a>(&'a self) -> std::result::Result<Self::ProofIter<'a>, Self::ProofsError> {
            self.inner.proofs()
        }
    }
    impl<R: KeyedProofRead> KeyedProofRead for PartialReader<R> {
        type KeyedProofsError = R::KeyedProofsError;
        fn keyed_proofs(
            &self,
            resource: CapabilityResource,
        ) -> std::result::Result<
            Vec<triblespace::core::capability::keyed::KeyedCapabilityProof>,
            Self::KeyedProofsError,
        > {
            self.inner.keyed_proofs(resource)
        }
        fn keyed_proof_resources(
            &self,
        ) -> std::result::Result<Vec<CapabilityResource>, Self::KeyedProofsError> {
            self.inner.keyed_proof_resources()
        }
    }

    let mut col = keyed_colony();
    let collection = col.collection;
    let now = Epoch::from_unix_seconds(50.0);

    // Hosts B and C publish initial bindings; then B rotates to enc_b2.
    let (b_p1, b_bind1) = sign_binding(&col.b.signer, col.b.enc.verifying_key(), &[]).unwrap();
    let (_, c_bind) = sign_binding(&col.c.signer, col.c.enc.verifying_key(), &[]).unwrap();
    let enc_b2 = SigningKey::from_bytes(&[199; 32]);
    let (b_p2, b_bind2) = sign_binding(&col.b.signer, enc_b2.verifying_key(), &[b_p1]).unwrap();
    let b_sig2: Inline<Handle<SigningSignature>> = find!(
        s: Inline<Handle<SigningSignature>>,
        pattern!(b_bind2.facts(), [{
            _?att @
                metadata::tag: crate::schema::KIND_KEY_BINDING_ATTESTATION,
                crate::schema::key_binding_subject: col.b.signer.public_key().get_handle(),
                crate::schema::key_binding_payload: b_p2,
                crate::schema::key_binding_signature: ?s,
        }])
    )
    .next()
    .unwrap();
    commit_keyed(&mut col.store, collection, &col.b, b_bind1).unwrap();
    commit_keyed(&mut col.store, collection, &col.c, c_bind).unwrap();
    commit_keyed(&mut col.store, collection, &col.b, b_bind2).unwrap();

    // Host A seals a colony secret without delivering yet.
    let before = observe_keyed(&mut col.store, collection, &col.a).unwrap();
    let vault = colony_vault(&before, collection).unwrap();
    drop(before);
    let owner = SealOwner::Keyed {
        public_key: col.a.signer.public_key(),
        encryption_key: col.a.enc.verifying_key(),
    };
    let sealed = resource::seal_version_as(
        &owner,
        "partial-repl secret",
        b"synthetic-partial-secret",
        at(50),
        record::Delivery::OwnAndVault(vault.resource),
    )
    .unwrap();
    let mut frag = sealed.fragment;
    if let Some(created) = vault.created {
        frag += created;
    }
    commit_keyed(&mut col.store, collection, &col.a, frag).unwrap();

    // Partial replication 1: B's rotated signature blob is not local yet.
    // Delivery must still wrap to C, and must withhold B (never wrapping to retired col.b.enc).
    let full = observe_keyed(&mut col.store, collection, &col.a).unwrap();
    let partial_no_sig2 = SecretsSnapshot::new(
        PartialReader {
            inner: full.store_snapshot().clone(),
            hidden: BTreeSet::from([b_sig2.raw]),
        },
        full.collection(),
        full.support().clone(),
        full.lag(),
        full.facts().cloned(),
    );
    let (env_no_sig2, count_no_sig2) = prepare_recipient_envelopes(
        &partial_no_sig2,
        collection,
        &col.a.enc,
        &[SecretTarget::Secret(sealed.secret)],
        now,
    )
    .unwrap();
    assert_eq!(
        count_no_sig2, 1,
        "only Host C should receive an envelope while Host B's rotated signature is unavailable"
    );

    // Partial replication 2: B's rotated signature verifies, but B's rotated payload blob is missing.
    let partial_no_p2 = SecretsSnapshot::new(
        PartialReader {
            inner: full.store_snapshot().clone(),
            hidden: BTreeSet::from([b_p2.raw]),
        },
        full.collection(),
        full.support().clone(),
        full.lag(),
        full.facts().cloned(),
    );
    let (_, count_no_p2) = prepare_recipient_envelopes(
        &partial_no_p2,
        collection,
        &col.a.enc,
        &[SecretTarget::Secret(sealed.secret)],
        now,
    )
    .unwrap();
    assert_eq!(
        count_no_p2, 1,
        "only Host C should receive an envelope while Host B's rotated payload is unavailable"
    );
    drop(full);

    // Commit the partial delivery: C opens it; neither retired col.b.enc nor enc_b2 has an envelope yet.
    commit_keyed(&mut col.store, collection, &col.a, env_no_sig2).unwrap();
    let after_partial = observe_keyed(&mut col.store, collection, &col.a).unwrap();
    assert_eq!(
        after_partial.open(sealed.secret, &col.c.enc).unwrap(),
        b"synthetic-partial-secret"
    );
    assert!(
        after_partial.open(sealed.secret, &col.b.enc).is_err(),
        "retired enc_b1 must NOT have received an envelope during partial replication"
    );
    assert!(after_partial.open(sealed.secret, &enc_b2).is_err());

    // Once B's rotated blobs are local, maintenance delivers exactly one envelope to enc_b2.
    let (env_full, count_full) = prepare_recipient_envelopes(
        &after_partial,
        collection,
        &col.a.enc,
        &[SecretTarget::Secret(sealed.secret)],
        now,
    )
    .unwrap();
    assert_eq!(count_full, 1);
    drop(after_partial);
    commit_keyed(&mut col.store, collection, &col.a, env_full).unwrap();

    let final_view = observe_keyed(&mut col.store, collection, &col.a).unwrap();
    assert_eq!(
        final_view.open(sealed.secret, &enc_b2).unwrap(),
        b"synthetic-partial-secret"
    );
    assert!(
        final_view.open(sealed.secret, &col.b.enc).is_err(),
        "retired enc_b1 still cannot open the post-rotation secret"
    );
}
