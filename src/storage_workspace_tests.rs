//! Workspace routing laws, using scratch piles and no process-global mutation.
use super::*;
use anybytes::Bytes;
use triblespace::core::collection::succinctarchive_union::raw_to_rank9;
use triblespace::core::collection::succinctarchive_union::simple_to_succinct;
use triblespace::core::collection::{AdmissionPolicy, CollectionPolicy};
use triblespace::core::inline::Inline;
use triblespace::core::metadata;
use triblespace::core::repo::StoreSnapshot;
use triblespace::macros::entity;

struct Fixture {
    _directory: tempfile::TempDir,
    storage: Storage,
    signer: SigningKey,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let pile = directory.path().join("workspace.pile");
        let key = directory.path().join("workspace.key");
        std::fs::File::create(&pile).unwrap();
        let signer = initialize_signer(&pile, Some(&key)).unwrap();
        let storage =
            Storage::shared_local(pile, Some(key)).with_expected_signer(signer.verifying_key());
        Self {
            _directory: directory,
            storage,
            signer,
        }
    }

    fn root(&self, scope: Id, read: AdmissionPolicy, write: AdmissionPolicy) -> CollectionHandle {
        self.storage
            .with_store(|store, _, _| {
                Ok(store
                    .collection(
                        crate::collection_names::require_name(scope),
                        CollectionPolicy::new(read, write),
                    )?
                    .handle())
            })
            .unwrap()
    }

    fn private(&self, scope: Id) -> CollectionHandle {
        let authority = self.signer.verifying_key();
        self.root(
            scope,
            AdmissionPolicy::direct(authority),
            AdmissionPolicy::direct(authority),
        )
    }

    fn selected(&self, routes: CollectionRoutes) -> Storage {
        self.storage.clone().with_collections(routes)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.storage.close().unwrap();
    }
}

#[test]
fn every_catalog_role_selects_exactly_one_same_named_root() {
    let fixture = Fixture::new();
    for (scope, _) in crate::collection_names::table() {
        let selected = fixture.private(scope);
        let sibling = fixture.root(
            scope,
            AdmissionPolicy::Open,
            AdmissionPolicy::direct(fixture.signer.verifying_key()),
        );
        assert_ne!(selected, sibling);
        let storage = fixture.selected(BTreeMap::from([(scope, selected)]));
        storage
            .with_store(|store, signer, runtime| {
                let a =
                    storage.open_collection_write(store, scope, signer.verifying_key(), runtime)?;
                let b = crate::collection_names::open_exact_in(&store.snapshot()?, scope, sibling)?;
                let first = entity! { metadata::description: "selected-root".to_owned() };
                let expected = first.facts().clone();
                store.commit(a, signer, first)?;
                store.commit(
                    b,
                    signer,
                    entity! { metadata::description: "sibling-root".to_owned() },
                )?;
                let read =
                    storage.open_collection_read(store, scope, signer.verifying_key(), runtime)?;
                assert_eq!(read.handle(), selected);
                let facts: TribleSet = store.snapshot()?.collection(read)?.view()?;
                assert_eq!(facts, expected, "a same-name sibling must never be unioned");
                Ok(())
            })
            .unwrap();
    }
}

#[test]
fn explicit_missing_primary_or_auxiliary_never_registers_a_private_root() {
    let fixture = Fixture::new();
    let scope = crate::schemas::wiki::DEFAULT_SCOPE_ID;
    let selected = fixture.private(scope);
    let storage = fixture.selected(BTreeMap::from([(scope, selected)]));
    storage
        .with_store(|store, signer, runtime| {
            let before = store.snapshot()?;
            for missing in [
                crate::schemas::relations::DEFAULT_SCOPE_ID,
                crate::schemas::embeddings::DEFAULT_SCOPE_ID,
                crate::schemas::memory::DEFAULT_COMB_SCOPE_ID,
                crate::secrets::DEFAULT_SCOPE_ID,
            ] {
                assert!(storage
                    .open_collection_read(store, missing, signer.verifying_key(), runtime)
                    .unwrap_err()
                    .to_string()
                    .contains("unconfigured"));
                assert!(storage
                    .open_collection_write(store, missing, signer.verifying_key(), runtime)
                    .unwrap_err()
                    .to_string()
                    .contains("unconfigured"));
                assert!(storage
                    .open_collection_local(store, missing, signer.verifying_key())
                    .unwrap_err()
                    .to_string()
                    .contains("unconfigured"));
            }
            assert!(store.snapshot()?.changes_since(&before).is_empty());
            Ok(())
        })
        .unwrap();
}

#[test]
fn read_and_write_admission_are_independent_action_boundaries() {
    let fixture = Fixture::new();
    let scope = crate::schemas::files::DEFAULT_SCOPE_ID;
    let foreign = SigningKey::from_bytes(&[17; 32]).verifying_key();
    let read_only = fixture.root(
        scope,
        AdmissionPolicy::direct(fixture.signer.verifying_key()),
        AdmissionPolicy::direct(foreign),
    );
    let write_only = fixture.root(
        scope,
        AdmissionPolicy::direct(foreign),
        AdmissionPolicy::direct(fixture.signer.verifying_key()),
    );
    for (handle, can_read) in [(read_only, true), (write_only, false)] {
        let storage = fixture.selected(BTreeMap::from([(scope, handle)]));
        storage
            .with_store(|store, signer, runtime| {
                let read =
                    storage.open_collection_read(store, scope, signer.verifying_key(), runtime);
                let write =
                    storage.open_collection_write(store, scope, signer.verifying_key(), runtime);
                assert_eq!(read.is_ok(), can_read);
                assert_eq!(write.is_ok(), !can_read);
                Ok(())
            })
            .unwrap();
    }
    let read_storage = fixture.selected(BTreeMap::from([(scope, read_only)]));
    let files = crate::files::Files::with_storage(read_storage);
    files.list(&[], None).unwrap();
    let error = files
        .add_bytes(
            Bytes::from(b"forbidden".to_vec()),
            "no.txt",
            "text/plain",
            &[],
        )
        .unwrap_err();
    assert!(format!("{error:#}").contains("WRITE"));
}

#[test]
fn clones_retained_scopes_and_different_bindings_keep_selection_and_owner_separate() {
    let fixture = Fixture::new();
    let scope = crate::schemas::wiki::DEFAULT_SCOPE_ID;
    let a = fixture.private(scope);
    let b = fixture.root(
        scope,
        AdmissionPolicy::Open,
        AdmissionPolicy::direct(fixture.signer.verifying_key()),
    );
    let original = fixture.selected(BTreeMap::from([(scope, a)]));
    let other = original
        .clone()
        .with_collections(BTreeMap::from([(scope, b)]));
    assert_eq!(original.collection_handle(scope).unwrap(), Some(a));
    assert_eq!(other.collection_handle(scope).unwrap(), Some(b));
    assert!(Arc::ptr_eq(
        original.shared.as_ref().unwrap(),
        other.shared.as_ref().unwrap()
    ));
    let mut once = original.clone();
    once.shared = None;
    let retained = once.retained();
    assert!(retained.local_only);
    assert_eq!(
        retained.expected_node,
        Some(super::NodeId::Legacy(fixture.signer.verifying_key()))
    );
    assert_eq!(retained.collection_routes(), once.collection_routes());
    once.scope(|scope_storage| {
        assert_eq!(scope_storage.collection_handle(scope)?, Some(a));
        assert!(scope_storage.local_only);
        Ok(())
    })
    .unwrap();
    retained.close().unwrap();
}

#[test]
fn resident_only_owner_answers_missing_bytes_as_missing_without_network_startup() {
    use triblespace::core::repo::is_missing_blob;
    use triblespace_net::peer::PeerGetError;

    let fixture = Fixture::new();
    let scope = crate::schemas::wiki::DEFAULT_SCOPE_ID;
    let away = crate::storage::residual_fixture::strand_in(
        &fixture.storage,
        scope,
        crate::storage::residual_fixture::unrelated_fragment(),
    );
    let prompt = std::time::Duration::from_secs(2);
    fixture
        .storage
        .with_store(|store, signer, runtime| {
            let missing = Inline::<Handle<UnknownBlob>>::new([234; 32]);
            let acquired = runtime
                .block_on(async { tokio::time::timeout(prompt, store.acquire(missing)).await })
                .expect("a local owner answers a miss at once");
            assert_eq!(acquired.unwrap(), None);
            let snapshot = store.snapshot()?;
            let read = runtime
                .block_on(async {
                    tokio::time::timeout(prompt, snapshot.get::<Bytes, UnknownBlob>(missing)).await
                })
                .expect("a local snapshot answers a miss at once");
            let error = read.unwrap_err();
            assert!(matches!(error, PeerGetError::Missing(_)), "{error}");
            assert!(is_missing_blob(&error));

            // A partial read names the stranded foundation; a strict one refuses.
            let source =
                fixture
                    .storage
                    .open_collection_local(store, scope, signer.verifying_key())?;
            store.commit(source, signer, entity! { metadata::name: "here" })?;
            let succinct = store.attach(source, simple_to_succinct())?;
            let rank9 = store.attach(source, raw_to_rank9(succinct))?;
            let reader = AcquiringReader::new(store.snapshot()?, runtime.clone());
            let (facts, unread) = acquire_facts_read(&reader, rank9)?.into_parts();
            assert!(
                facts.iter().next().is_none(),
                "raw arrival is pending, not an implicit build"
            );
            assert_eq!(unread.len(), 2);
            drop(reader);
            runtime.block_on(store.ensure_attached(succinct, signer))?;
            runtime.block_on(store.ensure_attached(rank9, signer))?;
            let reader = AcquiringReader::new(store.snapshot()?, runtime.clone());
            let (facts, unread) = acquire_facts_read(&reader, rank9)?.into_parts();
            assert!(
                facts.iter().next().is_some(),
                "the resident foundation is read"
            );
            assert_eq!(unread.len(), 1);
            assert!(unread
                .members()
                .any(|handle| hex::encode(handle.raw) == away));
            let strict = acquire_facts(&reader, rank9).err().unwrap();
            assert!(strict.downcast_ref::<IncompleteAttachedRead>().is_some());
            assert!(strict.to_string().contains(&away), "{strict:#}");

            // Local writes and resident snapshots still work.
            let handle = store
                .collection(
                    "offline-test",
                    CollectionPolicy::new(AdmissionPolicy::Open, AdmissionPolicy::Open),
                )?
                .handle();
            assert!(store.snapshot()?.contains_blob(handle)?);
            Ok(())
        })
        .unwrap();
}

#[test]
fn saved_signer_is_checked_before_first_open_and_after_replacement() {
    let fixture = Fixture::new();
    let wrong = SigningKey::from_bytes(&[18; 32]).verifying_key();
    let unopened = Storage::shared_local(
        fixture.storage.path().to_owned(),
        fixture.storage.key_path().map(Path::to_owned),
    )
    .with_expected_signer(wrong);
    assert!(unopened
        .with_store(|_, _, _| Ok(()))
        .unwrap_err()
        .to_string()
        .contains("signer changed"));
    fixture.storage.with_store(|_, _, _| Ok(())).unwrap();
    std::fs::remove_file(fixture.storage.key_path().unwrap()).unwrap();
    initialize_signer(fixture.storage.path(), fixture.storage.key_path()).unwrap();
    assert!(fixture
        .storage
        .with_pile(|_, _| Ok(()))
        .unwrap_err()
        .to_string()
        .contains("signer changed"));
}

#[test]
fn explicit_routes_ignore_contradictory_ambient_overrides() {
    const CHILD: &str = "FACULTIES_WORKSPACE_AMBIENT_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command.args([
            "--exact",
            "storage::workspace_tests::explicit_routes_ignore_contradictory_ambient_overrides",
            "--nocapture",
        ]);
        command
            .env(CHILD, "1")
            .env("TRIBLESPACE_PEERS", "not an endpoint");
        for (scope, _) in crate::collection_names::table() {
            command.env(
                crate::collection_names::override_env_name(scope),
                "invalid ambient descriptor",
            );
        }
        assert!(command.status().unwrap().success());
        return;
    }
    let fixture = Fixture::new();
    let scope = crate::schemas::files::DEFAULT_SCOPE_ID;
    let selected = fixture.private(scope);
    let storage = fixture.selected(BTreeMap::from([(scope, selected)]));
    crate::files::Files::with_storage(storage)
        .list(&[], None)
        .unwrap();
    assert!(
        crate::collection_names::configured_handle(scope).is_err(),
        "CLI still reads ambient overrides"
    );
    let mut routes = BTreeMap::new();
    for scope in [
        crate::schemas::wiki::DEFAULT_SCOPE_ID,
        crate::schemas::compass::DEFAULT_SCOPE_ID,
    ] {
        routes.insert(
            scope,
            fixture.root(
                scope,
                AdmissionPolicy::Open,
                AdmissionPolicy::direct(fixture.signer.verifying_key()),
            ),
        );
    }
    // Bootstrap's derived indexes must follow the selected roots too; an
    // ambient reopen here would fail after the primary publications.
    crate::bootstrap::import_with_storage(&fixture.selected(routes)).unwrap();
}

#[test]
fn bootstrap_requires_read_before_any_write_or_view_maintenance() {
    let fixture = Fixture::new();
    let other = SigningKey::from_bytes(&[19; 32]).verifying_key();
    for denied_scope in [
        crate::schemas::wiki::DEFAULT_SCOPE_ID,
        crate::schemas::compass::DEFAULT_SCOPE_ID,
    ] {
        let routes = [
            crate::schemas::wiki::DEFAULT_SCOPE_ID,
            crate::schemas::compass::DEFAULT_SCOPE_ID,
        ]
        .into_iter()
        .map(|scope| {
            (
                scope,
                fixture.root(
                    scope,
                    AdmissionPolicy::direct(if scope == denied_scope {
                        other
                    } else {
                        fixture.signer.verifying_key()
                    }),
                    AdmissionPolicy::direct(fixture.signer.verifying_key()),
                ),
            )
        })
        .collect();
        let storage = fixture.selected(routes);
        let before = storage
            .with_store(|store, _, _| Ok(store.snapshot()?))
            .unwrap();
        let error = crate::bootstrap::import_with_storage(&storage).unwrap_err();
        assert!(format!("{error:#}").contains("READ"));
        storage
            .with_store(|store, _, _| {
                assert!(store.snapshot()?.changes_since(&before).is_empty());
                Ok(())
            })
            .unwrap();
    }
}

#[test]
fn workspace_model_operations_refuse_ambient_assets_before_opening_them() {
    use crate::mcp::Faculty;
    let fixture = Fixture::new();
    let storage = fixture.selected(BTreeMap::new());
    assert!(storage
        .require_ambient_models("embedding")
        .unwrap_err()
        .to_string()
        .contains("model-asset routing is unconfigured"));
    fixture.storage.require_ambient_models("embedding").unwrap();
    let voice = crate::voice::mcp::Voice::with_storage(storage);
    let error = voice
        .call(
            "voice_synthesize",
            Bytes::from(br#"{"text":"fixture"}"#.to_vec()),
            &mut crate::out::Out::new(&mut |_| Ok(())),
        )
        .unwrap_err();
    assert!(format!("{error:#}").contains("model-asset routing is unconfigured"));
}

#[test]
fn aggregate_native_primary_and_auxiliary_openers_fail_closed_without_routes() {
    let fixture = Fixture::new();
    let storage = fixture.selected(BTreeMap::new());
    let catalog = crate::mcp::catalog::Catalog::with_storage(
        crate::mcp::catalog::Config::new(storage.path()),
        storage.clone(),
    );
    // Only resident finite reads, plus source-only writes which must fail
    // before publication. No hardware, networks, daemons or callbacks.
    let mut cases = vec![
        ("archive_list", "{}"),
        ("schemas_list", "{}"),
        ("body_list", "{}"),
        ("bootstrap_import", "{}"),
        ("code_find", r#"{"name":"fixture"}"#),
        ("cognition_check", "{}"),
        ("goals_list", "{}"),
        ("decisions_list", "{}"),
        ("discord_read", "{}"),
        ("files_list", "{}"),
        ("knowledge_health", "{}"),
        ("habit_list", "{}"),
        ("profiles_list", "{}"),
        ("home_rooms", "{}"),
        ("linkedin_review", "{}"),
        ("mail_account_list", "{}"),
        ("memory_list", "{}"),
        ("message_list", r#"{"reader":"fixture"}"#),
        ("events_list", r#"{"from":"2026-10-08","to":"2026-10-09"}"#),
        ("posture_list", "{}"),
        ("posture_vocab_list", "{}"),
        ("relations_list", "{}"),
        ("secrets_list", "{}"),
        ("teams_auth_status", "{}"),
        ("diagnostics_scan", "{}"),
        ("voice_route", "{}"),
        (
            "web_search",
            r#"{"query":"must fail before any provider request"}"#,
        ),
        ("reason_record", r#"{"text":"must not publish"}"#),
        (
            "patience_extend",
            r#"{"turn_id":"01010101010101010101010101010101","worker_id":"02020202020202020202020202020202","duration_ms":1}"#,
        ),
    ];
    cases.sort_unstable();
    let registrations = catalog.registrations();
    let before = storage
        .with_store(|store, _, _| Ok(store.snapshot()?))
        .unwrap();
    for (name, arguments) in cases {
        let faculty = registrations
            .iter()
            .find(|faculty| faculty.tools().iter().any(|tool| tool.name == name))
            .unwrap_or_else(|| panic!("missing catalog tool {name}"));
        let error = faculty
            .call(
                name,
                Bytes::from(arguments.as_bytes().to_vec()),
                &mut crate::out::Out::new(&mut |_| Ok(())),
            )
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("unconfigured"),
            "{name}: {error:#}"
        );
    }
    storage
        .with_store(|store, _, _| {
            assert!(store.snapshot()?.changes_since(&before).is_empty());
            Ok(())
        })
        .unwrap();
    drop(registrations);
    catalog.close().unwrap();
}

#[test]
fn worker_close_retires_session_while_ui_clones_keep_frozen_bytes() {
    let fixture = Fixture::new();
    let handle = fixture.private(crate::schemas::wiki::DEFAULT_SCOPE_ID);
    let frozen = fixture
        .storage
        .with_store(|store, _, _| Ok(store.snapshot()?))
        .unwrap();
    let ui_clone = fixture.storage.clone();
    let worker_owner = fixture.storage.clone();
    std::thread::spawn(move || worker_owner.close())
        .join()
        .unwrap()
        .unwrap();
    assert!(ui_clone
        .shared
        .as_ref()
        .unwrap()
        .lock()
        .unwrap()
        .session
        .is_none());
    assert!(frozen.contains_blob(handle).unwrap());
    drop(ui_clone); // No Session remains for this thread to close.
    assert!(frozen.contains_blob(handle).unwrap());
}

#[test]
fn typed_calendar_and_decisions_stay_on_the_selected_roots() -> Result<()> {
    use crate::decisions::{Decisions, FactorSide};
    use crate::events::{AddOptions, Events};
    use crate::schemas::{decide, planner};
    use triblespace::core::{repo::KeyedCommitRead, signing::SCHEME_ML_DSA_44, signing_key_file};

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("routes.pile");
    let key = dir.path().join("self.key");
    std::fs::File::create(&path)?;
    signing_key_file::init_typed(&key, SCHEME_ML_DSA_44)?;
    let storage = Storage::shared_local(path, Some(key));
    let routes = |label: &str| -> Result<CollectionRoutes> {
        storage.with_authored(|writer, _| {
            let NodeKey::Keyed(node) = writer.key() else {
                unreachable!()
            };
            [planner::DEFAULT_SCOPE_ID, decide::DEFAULT_SCOPE_ID]
                .into_iter()
                .map(|role| {
                    let name = format!("{label} {}", crate::collection_names::require_name(role));
                    let root = Storage::register_keyed_private_named(
                        writer.store(),
                        &name,
                        node.public_key(),
                    )?;
                    Ok((role, root.handle()))
                })
                .collect()
        })
    };
    let personal = routes("personal")?;
    let other = routes("other")?;
    let selected = storage.clone().with_collections(personal.clone());
    let events = Events::with_storage(selected.clone());
    let decisions = Decisions::with_storage(selected);
    let window = crate::events::event_window("2026-12-17", Some("2026-12-18"))?;
    let options = AddOptions::new("bluebell", window);
    let event = format!("{:x}", events.add(&options)?.event);
    events.note(&event, "agenda")?;
    let question = format!("{:x}", decisions.propose("bluebell?", None, None)?.decision);
    decisions.factor(&question, "in bloom", FactorSide::Pro)?;
    storage.close()?;

    assert_eq!(events.show(&event)?.value.notes.len(), 1);
    assert_eq!(decisions.show(&question)?.value.factors.len(), 1);
    let missing = storage
        .clone()
        .with_collections(CollectionRoutes::default());
    assert!(Events::with_storage(missing.clone())
        .add(&options)
        .unwrap_err()
        .to_string()
        .contains("unconfigured"));
    assert!(Decisions::with_storage(missing)
        .propose("missing", None, None)
        .unwrap_err()
        .to_string()
        .contains("unconfigured"));
    storage.with_authored(|writer, _| {
        let snapshot = writer.store().snapshot()?;
        for (role, root) in personal {
            let commits = snapshot.keyed_commits(root)?;
            assert_eq!(commits.len(), 2);
            assert!(commits
                .iter()
                .all(|commit| Author::Keyed(commit.public_key()) == writer.author()));
            assert!(snapshot.keyed_commits(other[&role])?.is_empty());
        }
        Ok(())
    })?;
    storage.close()
}


#[test]
fn host_models_collection_survives_workspace_pin_without_breaking_validation() -> Result<()> {
    use crate::schemas::config::config;
    use crate::schemas::workspace as attrs;
    use crate::schemas::{compass, models};
    use crate::workspace::Workspace;
    use triblespace::core::id::genid;
    use triblespace::core::metadata;

    let fixture = Fixture::new();
    let signer_vk = fixture.signer.verifying_key();
    let (goals_root, direct_root, models_root) = fixture.storage.with_pile(|store, signer| {
        let policy = crate::collection_names::private_policy(signer.verifying_key());
        let goals = store.collection("goals", policy.clone())?.handle();
        let direct = store.collection("direct private", policy.clone())?.handle();
        let models_col = store.collection("host models", policy)?.handle();
        Ok((goals, direct, models_col))
    })?;

    // 1. Explicit-role workspace WITHOUT a `models` role in Config.
    let explicit_rev = genid();
    let explicit_anchor = genid().id;
    let explicit_routes = CollectionRoutes::from([(compass::DEFAULT_SCOPE_ID, goals_root)]);
    let mut route_facts = Fragment::empty();
    for (role, root) in &explicit_routes {
        route_facts += entity! { config::anchor: *role, config::selects: *root };
    }
    fixture.storage.with_pile(|store, signer| {
        let cfg = store.collection(
            crate::config::COLLECTION_NAME,
            crate::collection_names::private_policy(signer.verifying_key()),
        )?;
        store.commit(
            cfg,
            signer,
            entity! { &explicit_rev @
                metadata::tag: attrs::WORKSPACE,
                config::anchor: explicit_anchor,
                attrs::enrolled: true,
                metadata::name: "NoModels",
                attrs::workspace_route*: route_facts,
            },
        )?;
        Ok(())
    })?;

    let host_base = fixture
        .storage
        .clone()
        .with_host_models_collection(models_root);
    let pinned_explicit = host_base.clone().with_workspace(
        Workspace {
            id: explicit_rev.id,
            anchor: explicit_anchor,
            label: "NoModels".to_owned(),
            routes: explicit_routes.clone(),
        },
        signer_vk,
    );
    assert_eq!(pinned_explicit.host_models_collection(), Some(models_root));
    assert_eq!(pinned_explicit.models_collection(), Some(models_root));
    assert_eq!(
        pinned_explicit.collection_handle(models::COLLECTION_SCOPE_ID)?,
        Some(models_root)
    );
    assert_eq!(
        pinned_explicit.collection_handle(compass::DEFAULT_SCOPE_ID)?,
        Some(goals_root)
    );
    assert!(!pinned_explicit
        .selected_workspace()
        .unwrap()
        .routes
        .contains_key(&models::COLLECTION_SCOPE_ID));
    pinned_explicit.with_pile(|store, _| pinned_explicit.validate_workspace_at(store))?;

    // 2. Direct-destination workspace (`D_private`): Workspace.routes maps every
    // role (including `models`) to `direct_root`, while host_models_collection
    // overrides `models` resolution without breaking `matches_revision`.
    let direct_rev = genid();
    let direct_anchor = genid().id;
    fixture.storage.with_pile(|store, signer| {
        let cfg = store.collection(
            crate::config::COLLECTION_NAME,
            crate::collection_names::private_policy(signer.verifying_key()),
        )?;
        let dest_route = entity! {
            metadata::tag: attrs::PROJECT_DESTINATION,
            config::selects: direct_root,
        };
        store.commit(
            cfg,
            signer,
            entity! { &direct_rev @
                metadata::tag: attrs::WORKSPACE,
                config::anchor: direct_anchor,
                attrs::enrolled: true,
                metadata::name: "DirectPrivate",
                attrs::workspace_route*: dest_route,
            },
        )?;
        Ok(())
    })?;
    let direct_routes = CollectionRoutes::from([
        (compass::DEFAULT_SCOPE_ID, direct_root),
        (models::COLLECTION_SCOPE_ID, direct_root),
    ]);
    let pinned_direct = host_base.retained().with_workspace(
        Workspace {
            id: direct_rev.id,
            anchor: direct_anchor,
            label: "DirectPrivate".to_owned(),
            routes: direct_routes,
        },
        signer_vk,
    );
    assert_eq!(pinned_direct.models_collection(), Some(models_root));
    assert_eq!(
        pinned_direct.collection_handle(models::COLLECTION_SCOPE_ID)?,
        Some(models_root)
    );
    assert_eq!(
        pinned_direct.collection_handle(compass::DEFAULT_SCOPE_ID)?,
        Some(direct_root)
    );
    pinned_direct.with_pile(|store, _| pinned_direct.validate_workspace_at(store))?;

    // Without host_models_collection, the explicit workspace still sees no models role.
    let plain_explicit = fixture.storage.clone().with_workspace(
        Workspace {
            id: explicit_rev.id,
            anchor: explicit_anchor,
            label: "NoModels".to_owned(),
            routes: explicit_routes,
        },
        signer_vk,
    );
    assert_eq!(plain_explicit.models_collection(), None);
    assert!(plain_explicit
        .collection_handle(models::COLLECTION_SCOPE_ID)
        .is_err());

    Ok(())
}
