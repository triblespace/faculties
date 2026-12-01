//! Recurring callers on declaration-only spawn: a schedule submits one
//! occurrence per due slot of a zooid that already stands, and the host it
//! is placed on starts one context per occurrence. Launch facts (provider,
//! effort, portable working directory) travel on the signed declaration, so a host
//! that never saw a run of the zooid can start it in its own layout.
use std::collections::BTreeMap;

use super::*;
use crate::spawn::occurrence::Disposition;
use crate::spawn::{
    DeclareWish, LaunchWish, OccurrenceWish, Place, PlaceWish, RealiseRequest, Realised, Refusal,
    SpawnRequest, Spawned,
};
use triblespace::core::collection::{AdmissionPolicy, CollectionPolicy};

fn spawn_slot(f: &Spawn, name: &str, slot: Option<&str>, launch: LaunchWish) -> Spawned {
    spawn_at(f, name, PlaceWish::Here, slot, None, launch)
}

fn spawn_at(
    spawn: &Spawn,
    name: &str,
    place: PlaceWish,
    slot: Option<&str>,
    slot_workdir: Option<PathBuf>,
    launch: LaunchWish,
) -> Spawned {
    spawn
        .spawn(&SpawnRequest {
            brief: Some(format!("Recurring brief of {name}.")),
            name: Some(name.to_owned()),
            place,
            declare: DeclareWish {
                launch,
                ..Default::default()
            },
            spawner: "agent-cc".to_owned(),
            occurrence: slot.map(|slot| OccurrenceWish {
                slot: slot.to_owned(),
                workdir: slot_workdir,
                reason: None,
            }),
        })
        .unwrap()
}

fn realising(name: &str, occurrence: Option<Id>, workdir: Option<PathBuf>) -> RealiseRequest {
    RealiseRequest {
        name: name.to_owned(),
        workdir,
        effort: None,
        provider: None,
        cover: CoverWish::default(),
        resident: false,
        spawner: None,
        declaration: None,
        first_only: false,
        occurrence,
        workdir_root: None,
    }
}

fn started(realised: Realised) -> Launched {
    match realised {
        Realised::Started(launched) => *launched,
        Realised::Refused(refusal) => panic!("refused: {refusal:?}"),
    }
}

fn refused(realised: Realised) -> Refusal {
    match realised {
        Realised::Refused(refusal) => refusal,
        Realised::Started(launched) => panic!("{} started", launched.name),
    }
}

fn units(launcher: &FakeLauncher) -> usize {
    launcher.started.lock().unwrap().len()
}

fn set_state(launcher: &FakeLauncher, state: &str) {
    *launcher.state.lock().unwrap() = state.to_owned();
}

fn medium() -> LaunchWish {
    LaunchWish {
        effort: Some("medium".to_owned()),
        ..Default::default()
    }
}

#[test]
fn a_retried_slot_names_one_occurrence_and_starts_nothing() {
    let f = fixture();
    let first = spawn_slot(
        &f.spawn,
        "occ-retry",
        Some("hn-morning/2026-12-02"),
        medium(),
    );
    let submitted = first.submitted.clone().unwrap();
    assert!(!submitted.already);
    assert_eq!(submitted.disposition, Some(Disposition::Pending));
    // The timer fires again for the same slot (a retry, a restart).
    let again = spawn_slot(
        &f.spawn,
        "occ-retry",
        Some("hn-morning/2026-12-02"),
        medium(),
    );
    assert!(again.declaring.already, "an unchanged spawn declares once");
    let resubmitted = again.submitted.unwrap();
    assert!(
        resubmitted.already,
        "the same slot names the same occurrence"
    );
    assert_eq!(resubmitted.occurrence, submitted.occurrence);
    assert_eq!(f.spawn.occurrences(first.zooid).unwrap().len(), 1);
    assert_eq!(units(&f.launcher), 0, "submitting starts nothing");
    // A plain spawn with no slot writes no occurrence.
    let plain = spawn_slot(&f.spawn, "occ-retry", None, medium());
    assert!(plain.submitted.is_none() && plain.declaring.already);
    assert_eq!(f.spawn.occurrences(first.zooid).unwrap().len(), 1);
}

#[test]
fn a_receiver_restart_starts_nothing_twice() {
    let f = fixture();
    let spawned = spawn_slot(&f.spawn, "occ-restart", Some("s/1"), medium());
    let occurrence = spawned.submitted.unwrap().occurrence;
    let workdir = Some(f.directory.path().join("lane"));
    let launched = started(
        f.spawn
            .realise(&realising("occ-restart", Some(occurrence), workdir.clone()))
            .unwrap(),
    );
    assert_eq!(units(&f.launcher), 1);
    let view = f.spawn.show("occ-restart").unwrap();
    let run = view.runs.iter().find(|run| run.id == launched.run).unwrap();
    assert_eq!(
        run.occurrence,
        vec![occurrence],
        "the run names its occurrence"
    );
    // A restarted receiver asks again while the context runs, and after.
    for state in ["active", "inactive"] {
        set_state(&f.launcher, state);
        let refusal = refused(
            f.spawn
                .realise(&realising("occ-restart", Some(occurrence), workdir.clone()))
                .unwrap(),
        );
        assert!(
            matches!(refusal, Refusal::OccurrenceStarted { occurrence: o, ref runs }
                if o == occurrence && runs == &vec![launched.run]),
            "{refusal:?}"
        );
    }
    assert_eq!(units(&f.launcher), 1);
    // Started, then completed once settlement records the run's end.
    f.settle("occ-restart", &launched).unwrap();
    let occurrences = f.spawn.occurrences(spawned.zooid).unwrap();
    assert_eq!(
        occurrences[0].disposition,
        Disposition::Started {
            runs: vec![launched.run],
            finished: true
        }
    );
}

#[test]
fn two_successive_slots_give_two_contexts() {
    let f = fixture();
    let workdir = Some(f.directory.path().join("lane"));
    let first = spawn_slot(&f.spawn, "occ-daily", Some("daily/2026-12-02"), medium());
    let one = first.submitted.unwrap().occurrence;
    // A node realises the occurrence it read, under the declaration it read.
    let mut request = realising("occ-daily", Some(one), workdir.clone());
    request.declaration = Some(first.declaring.declaration);
    request.first_only = true;
    let a = started(f.spawn.realise(&request).unwrap());
    assert_eq!(a.occurrence, Some(one));
    f.settle("occ-daily", &a).unwrap();
    set_state(&f.launcher, "inactive");
    // With no turn due, a node asking for a first context starts nothing:
    // the declaration is realised.
    let mut node = realising("occ-daily", None, workdir.clone());
    node.declaration = Some(first.declaring.declaration);
    node.first_only = true;
    assert!(matches!(
        refused(f.spawn.realise(&node).unwrap()),
        Refusal::AlreadyRealised { .. }
    ));
    // The next day: the same declaration, a new slot.
    let second = spawn_slot(&f.spawn, "occ-daily", Some("daily/2026-12-03"), medium());
    assert!(second.declaring.already);
    assert_eq!(second.declaring.declaration, first.declaring.declaration);
    let two = second.submitted.unwrap().occurrence;
    assert_ne!(one, two);
    // The same call now takes up the pending turn: the node needs no new
    // calling convention.
    let b = started(f.spawn.realise(&node).unwrap());
    assert_eq!(b.occurrence, Some(two));
    set_state(&f.launcher, "inactive");
    assert!(matches!(
        refused(f.spawn.realise(&node).unwrap()),
        Refusal::AlreadyRealised { .. }
    ));
    assert_eq!(units(&f.launcher), 2);
    let view = f.spawn.show("occ-daily").unwrap();
    let names = |run: Id| {
        view.runs
            .iter()
            .find(|r| r.id == run)
            .unwrap()
            .occurrence
            .clone()
    };
    assert_eq!(names(a.run), vec![one]);
    assert_eq!(names(b.run), vec![two]);
    // Both realise the one standing declaration.
    for run in [a.run, b.run] {
        let realises = view
            .runs
            .iter()
            .find(|r| r.id == run)
            .unwrap()
            .realises
            .clone();
        assert_eq!(realises, vec![first.declaring.declaration]);
    }
}

#[test]
fn a_slot_due_while_a_context_runs_waits_and_only_the_newest_starts() {
    let f = fixture();
    let workdir = Some(f.directory.path().join("lane"));
    let first = spawn_slot(&f.spawn, "occ-busy", Some("n/1"), medium());
    let zooid = first.zooid;
    let one = first.submitted.unwrap().occurrence;
    let running = started(
        f.spawn
            .realise(&realising("occ-busy", Some(one), workdir.clone()))
            .unwrap(),
    );
    // Still running when the next slot comes due.
    set_state(&f.launcher, "active");
    let two = spawn_slot(&f.spawn, "occ-busy", Some("n/2"), medium())
        .submitted
        .unwrap();
    assert_eq!(two.disposition, Some(Disposition::Pending));
    assert!(matches!(
        refused(
            f.spawn
                .realise(&realising(
                    "occ-busy",
                    Some(two.occurrence),
                    workdir.clone()
                ))
                .unwrap()
        ),
        Refusal::AlreadyRunning { .. }
    ));
    // The node reads it as the zooid's pending occurrence; show says so.
    let host = f.spawn.local_host().unwrap();
    let placed = f.spawn.placed(host).unwrap();
    let placement = placed.here().find(|p| p.zooid == zooid).unwrap();
    assert_eq!(placement.pending, Some(two.occurrence));
    let shown = crate::spawn::operations::render_show(&f.spawn.show("occ-busy").unwrap(), false);
    assert!(shown.contains("slot n/2: pending"), "{shown}");
    // Still running when a third comes due: the second is superseded.
    let three = spawn_slot(&f.spawn, "occ-busy", Some("n/3"), medium())
        .submitted
        .unwrap();
    let occurrences = f.spawn.occurrences(zooid).unwrap();
    let of = |id: Id| {
        occurrences
            .iter()
            .find(|o| o.id == id)
            .unwrap()
            .disposition
            .clone()
    };
    assert_eq!(
        of(two.occurrence),
        Disposition::Superseded {
            by: three.occurrence
        }
    );
    assert_eq!(of(three.occurrence), Disposition::Pending);
    let shown = crate::spawn::operations::render_show(&f.spawn.show("occ-busy").unwrap(), false);
    assert!(shown.contains("slot n/2: superseded by"), "{shown}");
    // The context ends: the superseded one is refused, the newest starts.
    f.settle("occ-busy", &running).unwrap();
    set_state(&f.launcher, "inactive");
    assert!(matches!(
        refused(
            f.spawn
                .realise(&realising(
                    "occ-busy",
                    Some(two.occurrence),
                    workdir.clone()
                ))
                .unwrap()
        ),
        Refusal::Superseded { .. }
    ));
    started(
        f.spawn
            .realise(&realising("occ-busy", Some(three.occurrence), workdir))
            .unwrap(),
    );
    assert_eq!(units(&f.launcher), 2, "one context per realised occurrence");
}

#[test]
fn an_occurrence_under_a_declaration_that_no_longer_stands_does_not_start() {
    let f = fixture();
    let first = spawn_slot(&f.spawn, "occ-stale", Some("s/1"), medium());
    let occurrence = first.submitted.unwrap().occurrence;
    // Re-declared with another effort before any host realised the turn.
    let moved = spawn_slot(
        &f.spawn,
        "occ-stale",
        None,
        LaunchWish {
            effort: Some("high".to_owned()),
            ..Default::default()
        },
    );
    assert!(
        !moved.declaring.already,
        "another launch is another declaration"
    );
    let refusal = refused(
        f.spawn
            .realise(&realising(
                "occ-stale",
                Some(occurrence),
                Some(f.directory.path().join("lane")),
            ))
            .unwrap(),
    );
    assert!(
        matches!(refusal, Refusal::StaleOccurrence { .. }),
        "{refusal:?}"
    );
    assert_eq!(units(&f.launcher), 0);
}

#[test]
fn here_and_this_hosts_key_declare_the_same_launch() {
    let f = fixture();
    let key = f.spawn.local_host().unwrap();
    let launch = LaunchWish {
        provider: Some(Provider::Claude),
        effort: Some("medium".to_owned()),
        relative_workdir: Some("scratch/./hn".to_owned()),
    };
    let here = spawn_at(
        &f.spawn,
        "occ-here",
        PlaceWish::Here,
        None,
        None,
        launch.clone(),
    );
    let normalised = LaunchWish {
        relative_workdir: Some("scratch/hn".to_owned()),
        ..launch.clone()
    };
    let by_key = spawn_at(
        &f.spawn,
        "occ-here",
        PlaceWish::At(Place::Host(key)),
        None,
        None,
        normalised,
    );
    assert!(by_key.declaring.already, "--here is --host with this key");
    assert_eq!(by_key.declaring.declaration, here.declaring.declaration);
    let view = f.spawn.show("occ-here").unwrap();
    let [head] = view.declared.heads.as_slice() else {
        panic!("{:?}", view.declared)
    };
    assert_eq!(
        head.launch().unwrap().relative_workdir.as_deref(),
        Some("scratch/hn")
    );
    // A host-local directory is the occurrence's, never the declaration's.
    let refused = f.spawn.spawn(&SpawnRequest {
        brief: None,
        name: Some("occ-here".to_owned()),
        place: PlaceWish::Here,
        declare: DeclareWish {
            launch: LaunchWish {
                relative_workdir: Some("/home/someone/scratch".to_owned()),
                ..Default::default()
            },
            ..Default::default()
        },
        spawner: "agent-cc".to_owned(),
        occurrence: None,
    });
    assert!(refused.is_err());
}

#[test]
fn an_unsuccessful_submission_can_be_retried_in_the_same_slot() {
    let f = fixture();
    // The first attempt fails before anything is written (a relative
    // directory is no directory on this host).
    let failed = f.spawn.spawn(&SpawnRequest {
        brief: Some("Nightly care brief.".to_owned()),
        name: Some("occ-nightly".to_owned()),
        place: PlaceWish::Here,
        declare: DeclareWish::default(),
        spawner: "agent-cc".to_owned(),
        occurrence: Some(OccurrenceWish {
            slot: "nightly-care/wiki/2026-12-02".to_owned(),
            workdir: Some(PathBuf::from("relative/2026-12-02")),
            reason: None,
        }),
    });
    assert!(failed.is_err());
    let zooid = f.spawn.show("occ-nightly").unwrap().id;
    assert!(
        f.spawn.occurrences(zooid).unwrap().is_empty(),
        "nothing submitted"
    );
    // The retry in the same slot submits it.
    let night = f.directory.path().join("nightly").join("2026-12-02");
    let retried = spawn_at(
        &f.spawn,
        "occ-nightly",
        PlaceWish::Here,
        Some("nightly-care/wiki/2026-12-02"),
        Some(night.clone()),
        LaunchWish::default(),
    );
    let submitted = retried.submitted.unwrap();
    assert!(!submitted.already);
    // The occurrence's own directory is where its context begins, made by
    // the host that starts it.
    let launched = started(
        f.spawn
            .realise(&realising("occ-nightly", Some(submitted.occurrence), None))
            .unwrap(),
    );
    let unit = f.launcher.started.lock().unwrap()[0].clone();
    assert_eq!(unit.workdir, night);
    assert!(night.is_dir());
    let _ = launched;
}

/// A second host on the same pile: its own key, both reading and writing one
/// set of open collections, as two nodes of one relative_workdir do.
struct TwoHosts {
    a: Fixture,
    b: Spawn,
    b_launcher: Arc<FakeLauncher>,
    b_root: tempfile::TempDir,
    collections: Vec<triblespace::core::collection::Collection<blobencodings::SimpleArchive>>,
}

impl TwoHosts {
    /// A host's upkeep of what the other one wrote, as its node runs it: the
    /// views a relative_workdir observation reads, attached under its own key.
    fn upkeep(&self, spawn: &Spawn) {
        spawn
            .storage
            .with_store(|store, signer, runtime| {
                for collection in &self.collections {
                    runtime.block_on(crate::storage::ensure_downstream(
                        store,
                        *collection,
                        signer,
                    ))?;
                }
                Ok(())
            })
            .unwrap();
    }
}

fn two_hosts() -> TwoHosts {
    let a = fixture();
    let collections: Vec<_> = a
        .storage
        .with_store(|store, _, _| {
            crate::collection_names::table()
                .into_iter()
                .map(|(scope, _)| {
                    Ok((
                        scope,
                        store.collection(
                            crate::collection_names::require_name(scope),
                            CollectionPolicy::new(AdmissionPolicy::Open, AdmissionPolicy::Open),
                        )?,
                    ))
                })
                .collect::<Result<Vec<_>>>()
        })
        .unwrap();
    let routes: crate::storage::CollectionRoutes = collections
        .iter()
        .map(|(scope, collection)| (*scope, collection.handle()))
        .collect::<BTreeMap<_, _>>();
    let collections = collections.into_iter().map(|(_, c)| c).collect();
    let routed_a = a.storage.clone().with_collections(routes.clone());
    let spawn_a = Spawn::new(routed_a.clone(), a.spawn.launch.clone())
        .with_launcher(a.launcher.clone())
        .with_renderer(Arc::new(StubRenderer::default()));
    Relations::with_storage(routed_a)
        .add(
            ProfileInput {
                label: "agent-cc".to_owned(),
                affinities: vec!["zooid".to_owned()],
                ..Default::default()
            },
            None,
            &[],
        )
        .unwrap();
    let key_b = a.directory.path().join("b.key");
    initialize_signer(a.storage.path(), Some(&key_b)).unwrap();
    let storage_b =
        Storage::new(a.storage.path().to_path_buf(), Some(key_b)).with_collections(routes);
    let mut launch_b = a.spawn.launch.clone();
    launch_b.state_dir = a.directory.path().join("state-b");
    let b_launcher = Arc::new(FakeLauncher::default());
    let b = Spawn::new(storage_b, launch_b)
        .with_launcher(b_launcher.clone())
        .with_renderer(Arc::new(StubRenderer::default()));
    TwoHosts {
        a: Fixture {
            spawn: spawn_a,
            ..a
        },
        b,
        b_launcher,
        b_root: tempfile::tempdir().unwrap(),
        collections,
    }
}

#[test]
fn a_new_declaration_with_no_prior_run_starts_on_another_host_in_its_own_layout() {
    let h = two_hosts();
    let host_a = h.a.spawn.local_host().unwrap();
    let host_b = h.b.local_host().unwrap();
    assert_ne!(host_a, host_b);
    // Declared on A for B, never run anywhere, with its first turn.
    let launch = LaunchWish {
        provider: Some(Provider::Codex),
        effort: Some("medium".to_owned()),
        relative_workdir: Some("scratch/hn-morning".to_owned()),
    };
    let spawned = spawn_at(
        &h.a.spawn,
        "occ-remote",
        PlaceWish::At(Place::Host(host_b)),
        Some("hn-morning/2026-12-02"),
        None,
        launch.clone(),
    );
    let occurrence = spawned.submitted.unwrap().occurrence;
    // A host-local directory cannot be given for a zooid placed elsewhere.
    let local = h.a.spawn.spawn(&SpawnRequest {
        brief: None,
        name: Some("occ-remote".to_owned()),
        place: PlaceWish::At(Place::Host(host_b)),
        declare: DeclareWish {
            launch: launch.clone(),
            ..Default::default()
        },
        spawner: "agent-cc".to_owned(),
        occurrence: Some(OccurrenceWish {
            slot: "hn-morning/2026-12-03".to_owned(),
            workdir: Some(h.a.directory.path().join("lane")),
            reason: None,
        }),
    });
    assert!(local.is_err());
    // A is not where it lives.
    assert!(matches!(
        refused(
            h.a.spawn
                .realise(&realising("occ-remote", Some(occurrence), None))
                .unwrap()
        ),
        Refusal::NotPlacedHere(_)
    ));
    // B reads its placement, launch facts and pending turn from the pile ...
    h.upkeep(&h.b);
    let placed = h.b.placed(host_b).unwrap();
    let placement = placed
        .here()
        .find(|p| p.name == "occ-remote")
        .unwrap()
        .clone();
    assert_eq!(placement.launch, launch);
    assert_eq!(placement.pending, Some(occurrence));
    // ... and starts it in its own layout, with what was declared.
    let launched = started(
        h.b.realise(&RealiseRequest {
            declaration: Some(placement.declaration),
            first_only: true,
            workdir_root: Some(h.b_root.path().to_path_buf()),
            ..realising("occ-remote", placement.pending, None)
        })
        .unwrap(),
    );
    assert_eq!(launched.provider, Provider::Codex);
    let unit = h.b_launcher.started.lock().unwrap()[0].clone();
    let expected = h.b_root.path().join("scratch/hn-morning");
    assert_eq!(unit.workdir, expected);
    assert!(expected.is_dir());
    assert_eq!(units(&h.a.launcher), 0);
    // A sees B's run as the occurrence started.
    h.upkeep(&h.a.spawn);
    let view = h.a.spawn.show("occ-remote").unwrap();
    let run = view.runs.iter().find(|run| run.id == launched.run).unwrap();
    assert_eq!(run.occurrence, vec![occurrence]);
    assert_eq!(run.effort, vec!["medium".to_owned()]);
}
