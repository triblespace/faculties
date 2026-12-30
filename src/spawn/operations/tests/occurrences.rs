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
    seed_named(spawn, &format!("Recurring brief of {name}."), name);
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
fn switched_idle_rule_uses_the_old_name_and_the_active_signer() -> Result<()> {
    switched_idle_rule(false)
}

#[test]
fn switched_idle_brief_publishes_one_signed_message_and_placement() -> Result<()> {
    switched_idle_rule(true)
}

fn switched_idle_rule(fixed_brief: bool) -> Result<()> {
    use crate::goals::{AddOptions, Goals};
    use crate::rules::idle::{install, list, Observer};
    use crate::schemas::rules::{DEFAULT_SCOPE_ID as RULES, ENVIRONMENT_ANCHOR};
    use triblespace::core::reactive::driver::{Bounds, CollectionDriver};
    use triblespace::core::repo::{KeyedCommitRead, SnapshotSource};
    use triblespace::core::{signing::SCHEME_ML_DSA_44, signing_key_file};

    let f = fixture();
    let host = f.spawn.local_host()?;
    let key = f.storage.key_path().unwrap();
    std::fs::rename(
        key,
        key.with_file_name(signing_key_file::switch::RETIRED_NAME),
    )?;
    signing_key_file::init_typed(key, SCHEME_ML_DSA_44)?;
    assert_eq!(f.spawn.local_host()?, host);
    Relations::with_storage(f.storage.clone()).add(
        ProfileInput {
            label: "agent-cc".to_owned(),
            affinities: vec!["zooid".to_owned()],
            ..Default::default()
        },
        None,
        &[],
    )?;
    let brief = "Check on work that has gone quiet.";
    let pinned = if fixed_brief {
        crate::rules::idle::install_brief(&f.storage, brief, "agent-cc", host, 60)?;
        None
    } else {
        let placed = spawn_slot(&f.spawn, "occ-switched", None, medium());
        install(&f.storage, placed.zooid, placed.declaration(), host, 60)?;
        Some(placed.zooid)
    };
    let goal = Goals::with_storage(f.storage.clone())
        .add(
            "Idle after switch",
            AddOptions {
                status: "committed",
                ..Default::default()
            },
        )?
        .goal;
    let now = crate::clock::now()? + hifitime::Duration::from_seconds(61.0);
    assert_eq!(list(&f.storage, now)?, [goal]);
    let mut observer = Observer::default();
    observer.observe(&f.spawn, host, now)?;
    f.storage.with_authored(|writer, runtime| {
        let node = writer.key().id();
        let root = f
            .storage
            .open_collection_read_as(writer.store(), RULES, &node, runtime)?;
        let mut driver = CollectionDriver::new(
            root,
            ENVIRONMENT_ANCHOR,
            writer.key().clone(),
            Bounds::default(),
        );
        driver.observe_time(now.to_tai_duration().total_nanoseconds());
        let result = crate::rules::settle(&mut driver, writer.store(), 16)?;
        assert!(result.settled && result.firings > 0, "{result:?}");
        writer.ensure_downstream(root)?;
        let commits = writer.store().snapshot()?.keyed_commits(root.handle())?;
        assert!(commits.len() >= 3, "activation, observation and conclusion");
        assert!(commits
            .iter()
            .all(|commit| crate::storage::Author::Keyed(commit.public_key()) == node.author()));
        Ok(())
    })?;
    observer.observe(&f.spawn, host, now)?;
    if let Some(zooid) = pinned {
        assert_eq!(f.spawn.occurrences(zooid)?.len(), 1);
    } else {
        use crate::message::{ListOptions, Message};
        let (_, zooid, handle) = crate::spawn::spawn_core(brief)?;
        let author = f.spawn.active_persona("agent-cc")?;
        let name = f.spawn.naming(zooid, handle, author, None)?.name;
        assert_eq!(f.spawn.show(&name)?.id, zooid);
        let mut again = Observer::default();
        again.observe(&f.spawn, host, now)?;
        let inbox = Message::with_storage(f.storage.clone()).list(&ListOptions::new(&name))?;
        assert_eq!(inbox.entries.len(), 1);
        f.storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            for scope in [
                crate::schemas::message::DEFAULT_SCOPE_ID,
                crate::schemas::spawn::DEFAULT_SCOPE_ID,
            ] {
                let root =
                    f.storage
                        .open_collection_read_as(writer.store(), scope, &node, runtime)?;
                let commits = writer.store().snapshot()?.keyed_commits(root.handle())?;
                assert!(!commits.is_empty());
                assert!(commits
                    .iter()
                    .all(|commit| crate::storage::Author::Keyed(commit.public_key())
                        == node.author()));
            }
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn idle_rule_rechecks_the_subtree_and_respects_retirement() -> Result<()> {
    use crate::goals::{goal_fragment, note_fragment, status_fragment};
    use crate::mcp::Faculty;
    use crate::rules::idle::{list, Observer};
    use crate::schemas::rules::{DEFAULT_SCOPE_ID as RULES, ENVIRONMENT_ANCHOR};
    use triblespace::core::collection::{CollectionSnapshotExt, CollectionStoreExt};
    use triblespace::core::reactive::driver::{Bounds, CollectionDriver};
    use triblespace::core::repo::SnapshotSource;

    let f = fixture();
    let storage = &f.storage;
    let name = "occ-idle";
    let placed = spawn_slot(&f.spawn, name, None, medium());
    let host = f.spawn.local_host()?;
    let mut node = realising(name, None, Some(f.directory.path().join("lane")));
    node.first_only = true;
    node.declaration = Some(placed.declaration());
    let initial = started(f.spawn.realise(&node)?);
    f.settle(name, &initial)?;
    set_state(&f.launcher, "inactive");
    let mut observer = Observer::default();
    observer.observe(&f.spawn, host, crate::clock::now()?)?;
    assert!(list(storage, crate::clock::now()?)?.is_empty());
    let mcp = crate::rules::mcp::Rules::with_storage(storage.clone());
    let call = |tool: &str, args: serde_json::Value| {
        let mut text = String::new();
        mcp.call(
            tool,
            args.to_string().into_bytes().into(),
            &mut crate::out::Out::new(&mut |part| {
                if let crate::out::Part::Text { text: chunk } = part {
                    text.push_str(&chunk);
                }
                Ok(())
            }),
        )?;
        Ok::<_, anyhow::Error>(text)
    };
    let activate = || {
        call(
            "rules_idle_install",
            serde_json::json!({
                "zooid": format!("{:x}", placed.zooid),
                "declaration": format!("{:x}", placed.declaration()),
                "host": crate::spawn::host_text(host),
                "seconds": 60,
            }),
        )
    };
    activate()?;
    assert_eq!(
        call("rules_idle_list", serde_json::json!({}))?,
        "No current quiet goals.\n"
    );
    let base = crate::clock::now()?;
    let epoch = |s: i64| base + hifitime::Duration::from_seconds(s as f64);
    let at = |s| crate::clock::point(epoch(s)).unwrap();
    let write = |fragment: Fragment| {
        storage.with_pile(|pile, signer| {
            crate::goals::commit_collection(pile, signer, fragment)?;
            let source = crate::collection_names::open_configured(
                pile,
                crate::schemas::compass::DEFAULT_SCOPE_ID,
                signer.verifying_key(),
            )?;
            let (succinct, rank9) = crate::storage::attach_fact_indexes(pile, source)?;
            pollster::block_on(async {
                drop(pile.maintain_attached(succinct, signer).await?);
                drop(pile.maintain_attached(rank9, signer).await?);
                Ok::<_, anyhow::Error>(())
            })?;
            Ok(())
        })
    };
    let settle = |s| {
        storage.with_store(|store, signer, runtime| {
            let root =
                storage.open_collection_read(store, RULES, signer.verifying_key(), runtime)?;
            let mut driver =
                CollectionDriver::new(root, ENVIRONMENT_ANCHOR, signer.clone(), Bounds::default());
            let step = driver.poll_at(store, epoch(s).to_tai_duration().total_nanoseconds())?;
            runtime.block_on(crate::storage::ensure_downstream(store, root, signer))?;
            assert!(matches!(
                step.outcome,
                triblespace::core::reactive::driver::Outcome::Quiescent
            ));
            Ok(step.firings)
        })
    };
    let rule_members = || {
        storage.with_store(|store, signer, runtime| {
            let root =
                storage.open_collection_read(store, RULES, signer.verifying_key(), runtime)?;
            Ok(store
                .snapshot()?
                .collection(root)?
                .support()?
                .members()
                .count())
        })
    };
    let (mut facts, parent) = goal_fragment("parent", vec![], None, at(0))?;
    let (child_facts, child) = goal_fragment("child", vec![], Some(parent), at(0))?;
    let (leaf_facts, leaf) = goal_fragment("leaf", vec![], Some(child), at(0))?;
    let (other_facts, other) = goal_fragment("sibling", vec![], Some(parent), at(-600))?;
    facts += child_facts;
    facts += leaf_facts;
    facts += other_facts;
    let mut committed = std::collections::BTreeMap::new();
    for goal in [parent, child, other] {
        let status = status_fragment(goal, "committed", &[], None, at(-600))?;
        committed.insert(goal, status.root().expect("one status event"));
        facts += status;
    }
    let note = |t| {
        note_fragment(leaf, "progress", vec![], vec![], vec![], None, at(t))
            .unwrap()
            .0
    };
    facts += note(30);
    write(facts)?;
    let tick = |o: &mut Observer, t| o.observe(&f.spawn, host, epoch(t));
    assert!(list(storage, epoch(59))?.is_empty());
    let installed = rule_members()?;
    activate()?;
    tick(&mut observer, 59)?;
    assert!(
        rule_members()? > installed,
        "pending candidates are published before they fall due"
    );
    assert_eq!(settle(59)?, 0);
    tick(&mut observer, 60)?;
    assert_eq!(list(storage, epoch(60))?, [other]);
    assert!(f.spawn.occurrences(placed.zooid)?.is_empty());
    assert!(settle(60)? > 0);
    // The foundation carrying completion arrives before its bytes. The old
    // request exists. A consumer must defer until it can read the entire board.
    let completion = status_fragment(other, "achieved", &[committed[&other]], None, at(61))?;
    storage.with_pile(|pile, signer| {
        let source = storage.open_collection_local(
            pile,
            crate::schemas::compass::DEFAULT_SCOPE_ID,
            signer.verifying_key(),
        )?;
        crate::storage::residual_fixture::strand(pile, source, signer, completion.clone())?;
        Ok(())
    })?;
    let failed = tick(&mut Observer::default(), 61);
    assert!(
        failed.is_err(),
        "an incomplete Goals snapshot allowed placement"
    );
    assert!(f.spawn.occurrences(placed.zooid)?.is_empty());
    bytes_arrive(storage, &completion);
    write(completion)?;
    tick(&mut observer, 62)?;
    assert!(f.spawn.occurrences(placed.zooid)?.is_empty());
    // Refresh the grandchild five seconds before the original deadline.
    // The durable old observation still allows a historical request at 90.
    // Restart the consumer after inference. Only the new event can cause an effect.
    write(note(85))?;
    tick(&mut observer, 85)?;
    assert!(settle(90)? > 0);
    observer = Observer::default();
    tick(&mut observer, 90)?;
    assert!(list(storage, epoch(90))?.is_empty());
    assert!(f.spawn.occurrences(placed.zooid)?.is_empty());
    assert!(list(storage, epoch(144))?.is_empty());
    assert!(settle(145)? > 0);
    assert_eq!(list(storage, epoch(145))?.len(), 2);

    // Activity after inference but before submission invalidates this pair too.
    write(note(91))?;
    tick(&mut observer, 146)?;
    assert!(list(storage, epoch(150))?.is_empty());
    assert!(f.spawn.occurrences(placed.zooid)?.is_empty());
    tick(&mut observer, 151)?;
    assert!(settle(151)? > 0);
    tick(&mut observer, 152)?;
    let mut quiet = list(storage, epoch(152))?;
    quiet.sort();
    let mut expected = [parent, child];
    expected.sort();
    assert_eq!(quiet, expected);
    let occurrences = || f.spawn.occurrences(placed.zooid);
    assert_eq!(occurrences()?.len(), 2);
    let wake = started(f.spawn.realise(&node)?);
    assert!(wake.occurrence.is_some());
    f.settle(name, &wake)?;
    set_state(&f.launcher, "inactive");
    let held = rule_members()?;
    for t in 153..163 {
        tick(&mut observer, t)?;
    }
    observer = Observer::default();
    tick(&mut observer, 163)?;
    assert_eq!(rule_members()?, held);
    assert_eq!(occurrences()?.len(), 2);
    assert!(matches!(
        refused(f.spawn.realise(&node)?),
        Refusal::AlreadyRealised { .. }
    ));
    write(note(164))?;
    tick(&mut observer, 224)?;
    assert!(settle(224)? > 0);
    // A cold consumer which sees an already accepted request after the wall
    // clock moved backwards must wait until the actual deadline again.
    observer = Observer::default();
    tick(&mut observer, 200)?;
    assert_eq!(occurrences()?.len(), 2);
    tick(&mut observer, 225)?;
    assert_eq!(occurrences()?.len(), 4);
    f.spawn.despawn(&crate::spawn::DespawnRequest {
        name: name.into(),
        persona: "agent-cc".into(),
        report: None,
        reason: None,
    })?;
    assert!(activate().is_err());
    write(note(226))?;
    tick(&mut observer, 286)?;
    assert!(settle(286)? > 0);
    tick(&mut observer, 287)?;
    assert_eq!(occurrences()?.len(), 4);
    Ok(())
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
fn an_occurrence_under_a_changed_declaration_starts_under_the_standing_one() {
    // A due turn belongs to the zooid, which lives by its standing
    // declaration: re-declaring it does not drop the turn.
    let f = fixture();
    let first = spawn_slot(&f.spawn, "occ-redeclared", Some("s/1"), medium());
    let occurrence = first.submitted.unwrap().occurrence;
    // Re-declared with another effort before any host realised the turn.
    let changed = spawn_slot(
        &f.spawn,
        "occ-redeclared",
        None,
        LaunchWish {
            effort: Some("high".to_owned()),
            ..Default::default()
        },
    );
    assert!(
        !changed.declaring.already,
        "another launch is another declaration"
    );
    let launched = started(
        f.spawn
            .realise(&realising(
                "occ-redeclared",
                Some(occurrence),
                Some(f.directory.path().join("lane")),
            ))
            .unwrap(),
    );
    assert_eq!(launched.occurrence, Some(occurrence));
    let view = f.spawn.show("occ-redeclared").unwrap();
    let run = view.runs.iter().find(|run| run.id == launched.run).unwrap();
    assert_eq!(
        run.effort,
        vec!["high".to_owned()],
        "the standing declaration's launch"
    );
    assert_eq!(run.realises, vec![changed.declaring.declaration]);
    assert_eq!(units(&f.launcher), 1);
}

#[test]
fn here_and_this_hosts_key_declare_the_same_launch() {
    let f = fixture();
    let key = f.spawn.local_host().unwrap();
    let launch = LaunchWish {
        provider: Some(Provider::Claude),
        effort: Some("medium".to_owned()),
        relative_workdir: Some("scratch/./hn".to_owned()),
        ..Default::default()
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
    f.existing_named("Nightly care brief.", "occ-nightly");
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
        ..Default::default()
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

/// A node's call on `host`: the placement it read, a first context unless a
/// turn is due.
fn node_realise(spawn: &Spawn, host: HostKey, name: &str, root: &Path) -> Result<Realised> {
    let placed = spawn.placed(host)?;
    let placement = placed
        .here()
        .find(|p| p.name == name)
        .unwrap_or_else(|| panic!("{name} is not placed on this host"))
        .clone();
    spawn.realise(&RealiseRequest {
        declaration: Some(placement.declaration),
        first_only: true,
        workdir_root: Some(root.to_path_buf()),
        ..realising(name, placement.pending, None)
    })
}

fn portable() -> LaunchWish {
    LaunchWish {
        relative_workdir: Some("scratch/moving".to_owned()),
        ..medium()
    }
}

#[test]
fn a_pending_portable_turn_survives_a_move_to_another_host() {
    let h = two_hosts();
    let host_b = h.b.local_host().unwrap();
    // Placed on A, its turn due, not realised yet.
    let first = spawn_at(
        &h.a.spawn,
        "occ-moving",
        PlaceWish::Here,
        Some("daily/2026-12-02"),
        None,
        portable(),
    );
    let occurrence = first.submitted.unwrap().occurrence;
    // Moved to B before A started it.
    let moved = spawn_at(
        &h.a.spawn,
        "occ-moving",
        PlaceWish::At(Place::Host(host_b)),
        None,
        None,
        portable(),
    );
    assert_ne!(moved.declaring.declaration, first.declaring.declaration);
    // A is not where it lives now.
    assert!(matches!(
        refused(
            h.a.spawn
                .realise(&realising("occ-moving", Some(occurrence), None))
                .unwrap()
        ),
        Refusal::NotPlacedHere(_)
    ));
    // B reads the turn as pending and realises it under the standing one.
    h.upkeep(&h.b);
    let placed = h.b.placed(host_b).unwrap();
    let placement = placed.here().find(|p| p.name == "occ-moving").unwrap();
    assert_eq!(placement.pending, Some(occurrence));
    let launched = started(node_realise(&h.b, host_b, "occ-moving", h.b_root.path()).unwrap());
    assert_eq!(launched.occurrence, Some(occurrence));
    let view = h.b.show("occ-moving").unwrap();
    let run = view.runs.iter().find(|run| run.id == launched.run).unwrap();
    assert_eq!(run.occurrence, vec![occurrence], "the run names the turn");
    assert_eq!(run.realises, vec![moved.declaring.declaration]);
    assert_eq!(units(&h.a.launcher), 0);
    assert_eq!(units(&h.b_launcher), 1);
}

/// A default adoption on `host`: what a node's first-only tick asks when it
/// names no occurrence.
fn adopt(spawn: &Spawn, host: HostKey, name: &str, root: &Path) -> Result<Realised> {
    let placed = spawn.placed(host)?;
    let declaration = placed.here().find(|p| p.name == name).unwrap().declaration;
    spawn.realise(&RealiseRequest {
        declaration: Some(declaration),
        first_only: true,
        workdir_root: Some(root.to_path_buf()),
        ..realising(name, None, None)
    })
}

/// Moved to B before its portable turn started, then the same slot retried
/// on B (Astra's two-node case on 2ac03a47).
fn moved_then_retried(h: &TwoHosts, name: &str) -> (Spawned, Spawned) {
    let host_b = h.b.local_host().unwrap();
    let first = spawn_at(
        &h.a.spawn,
        name,
        PlaceWish::Here,
        Some("daily/2026-12-02"),
        None,
        portable(),
    );
    let moved = spawn_at(
        &h.a.spawn,
        name,
        PlaceWish::At(Place::Host(host_b)),
        None,
        None,
        portable(),
    );
    h.upkeep(&h.b);
    let again = spawn_at(
        &h.b,
        name,
        PlaceWish::Here,
        Some("daily/2026-12-02"),
        None,
        portable(),
    );
    assert!(
        again.declaring.already,
        "B adopts the declaration that places it there"
    );
    let resubmitted = again.submitted.clone().unwrap();
    assert!(resubmitted.already, "the same slot writes nothing");
    assert_eq!(
        resubmitted.occurrence,
        first.submitted.clone().unwrap().occurrence
    );
    (first, moved)
}

/// Every run of `name` names an occurrence; returns how many runs there are.
fn all_runs_linked(spawn: &Spawn, name: &str) -> usize {
    let view = spawn.show(name).unwrap();
    for run in &view.runs {
        assert!(
            !run.occurrence.is_empty(),
            "run {:x} is linked to no occurrence",
            run.id
        );
    }
    view.runs.len()
}

#[test]
fn the_same_slot_submitted_again_after_a_move_starts_once() {
    let h = two_hosts();
    let host_b = h.b.local_host().unwrap();
    let (first, moved) = moved_then_retried(&h, "occ-resubmit");
    let occurrence = first.submitted.unwrap().occurrence;
    // B's tick takes the turn up by default, under the declaration placing
    // it on B, and links its run to it.
    let launched = started(adopt(&h.b, host_b, "occ-resubmit", h.b_root.path()).unwrap());
    assert_eq!(launched.occurrence, Some(occurrence));
    let view = h.b.show("occ-resubmit").unwrap();
    let run = view.runs.iter().find(|run| run.id == launched.run).unwrap();
    assert_eq!(run.occurrence, vec![occurrence]);
    assert_eq!(run.realises, vec![moved.declaring.declaration]);
    // The next tick, after the context ended, starts nothing.
    set_state(&h.b_launcher, "inactive");
    assert!(matches!(
        refused(adopt(&h.b, host_b, "occ-resubmit", h.b_root.path()).unwrap()),
        Refusal::AlreadyRealised { .. }
    ));
    assert!(matches!(
        refused(
            h.b.realise(&realising("occ-resubmit", Some(occurrence), None))
                .unwrap()
        ),
        Refusal::OccurrenceStarted { .. }
    ));
    assert_eq!(units(&h.b_launcher), 1);
    assert_eq!(units(&h.a.launcher), 0);
    assert_eq!(all_runs_linked(&h.b, "occ-resubmit"), 1, "no unlinked run");
}

#[test]
fn a_slot_submitted_under_two_declarations_by_two_replicas_starts_once() {
    let h = two_hosts();
    let host_b = h.b.local_host().unwrap();
    let (first, moved) = moved_then_retried(&h, "occ-merged");
    let occurrence = first.submitted.unwrap().occurrence;
    // A replica that had not seen the first submission submitted the slot
    // under the new declaration: a second `under`, which decides nothing.
    let (fragment, id) =
        crate::spawn::occurrence::occurrence_fragment(&crate::spawn::occurrence::OccurrenceFacts {
            zooid: first.zooid,
            slot: "daily/2026-12-02".to_owned(),
            under: Some(moved.declaring.declaration),
            local: None,
            author: None,
            submitted_at: None,
            reason: None,
        });
    assert_eq!(id, occurrence);
    h.b.publish(fragment).unwrap();
    let occurrences = h.b.occurrences(first.zooid).unwrap();
    assert_eq!(occurrences.len(), 1);
    assert_eq!(occurrences[0].under.len(), 2, "{:?}", occurrences[0]);
    let placed = h.b.placed(host_b).unwrap();
    let placement = placed.here().find(|p| p.name == "occ-merged").unwrap();
    assert_eq!(placement.pending, Some(occurrence));
    assert_eq!(placement.pending_refusal, None);
    let launched = started(node_realise(&h.b, host_b, "occ-merged", h.b_root.path()).unwrap());
    assert_eq!(launched.occurrence, Some(occurrence));
    set_state(&h.b_launcher, "inactive");
    assert!(matches!(
        refused(adopt(&h.b, host_b, "occ-merged", h.b_root.path()).unwrap()),
        Refusal::AlreadyRealised { .. }
    ));
    assert_eq!(units(&h.b_launcher), 1);
    assert_eq!(all_runs_linked(&h.b, "occ-merged"), 1);
}

#[test]
fn a_turn_with_another_hosts_directory_is_refused_by_name_and_by_default() {
    let h = two_hosts();
    let host_a = h.a.spawn.local_host().unwrap();
    let host_b = h.b.local_host().unwrap();
    let night = h.a.directory.path().join("nightly").join("2026-12-02");
    let first = spawn_at(
        &h.a.spawn,
        "occ-local",
        PlaceWish::Here,
        Some("nightly/2026-12-02"),
        Some(night.clone()),
        portable(),
    );
    let occurrence = first.submitted.unwrap().occurrence;
    // Moved to B: a declaration no run has realised yet.
    spawn_at(
        &h.a.spawn,
        "occ-local",
        PlaceWish::At(Place::Host(host_b)),
        None,
        None,
        portable(),
    );
    h.upkeep(&h.b);
    let names_a = |refusal: &Refusal| match refusal {
        Refusal::NotPlacedHere(why) => {
            assert!(why.contains(&crate::spawn::host_text(host_a)), "{why}");
            assert!(refusal.line("occ-local").contains("belongs to host"));
        }
        other => panic!("{other:?}"),
    };
    // B's placement shows the turn pending, and why it cannot start here.
    let placed = h.b.placed(host_b).unwrap();
    let placement = placed.here().find(|p| p.name == "occ-local").unwrap();
    assert_eq!(placement.pending, Some(occurrence));
    names_a(placement.pending_refusal.as_ref().expect("ineligible here"));
    // Asked for by name, B refuses it.
    names_a(&refused(
        h.b.realise(&realising("occ-local", Some(occurrence), None))
            .unwrap(),
    ));
    // The node's tick, as it reads the placement, refuses the same way.
    names_a(&refused(
        node_realise(&h.b, host_b, "occ-local", h.b_root.path()).unwrap(),
    ));
    // So does a first-only tick that takes up whatever is due: it never
    // starts a slotless first context in the turn's place.
    names_a(&refused(
        adopt(&h.b, host_b, "occ-local", h.b_root.path()).unwrap(),
    ));
    assert_eq!(units(&h.b_launcher), 0, "nothing started on B");
    assert_eq!(units(&h.a.launcher), 0);
    assert!(h.b.show("occ-local").unwrap().runs.is_empty(), "no run");
    assert!(!night.exists(), "A's directory is not made on B");
    // It stays pending, until a later slot supersedes it and starts.
    let occurrences = h.b.occurrences(first.zooid).unwrap();
    assert_eq!(occurrences[0].disposition, Disposition::Pending);
    let next = spawn_at(
        &h.b,
        "occ-local",
        PlaceWish::Here,
        Some("nightly/2026-12-03"),
        None,
        portable(),
    )
    .submitted
    .unwrap()
    .occurrence;
    let launched = started(node_realise(&h.b, host_b, "occ-local", h.b_root.path()).unwrap());
    assert_eq!(launched.occurrence, Some(next));
    assert_eq!(units(&h.b_launcher), 1);
}

#[test]
fn a_turn_started_before_a_move_is_not_started_again() {
    let h = two_hosts();
    let host_b = h.b.local_host().unwrap();
    let first = spawn_at(
        &h.a.spawn,
        "occ-done",
        PlaceWish::Here,
        Some("daily/2026-12-02"),
        None,
        portable(),
    );
    let occurrence = first.submitted.unwrap().occurrence;
    let ran = started(
        h.a.spawn
            .realise(&RealiseRequest {
                workdir_root: Some(h.a.directory.path().to_path_buf()),
                ..realising("occ-done", Some(occurrence), None)
            })
            .unwrap(),
    );
    h.a.settle("occ-done", &ran).unwrap();
    spawn_at(
        &h.a.spawn,
        "occ-done",
        PlaceWish::At(Place::Host(host_b)),
        None,
        None,
        portable(),
    );
    h.upkeep(&h.b);
    let placed = h.b.placed(host_b).unwrap();
    let placement = placed.here().find(|p| p.name == "occ-done").unwrap();
    assert_eq!(placement.pending, None);
    assert!(matches!(
        refused(
            h.b.realise(&realising("occ-done", Some(occurrence), None))
                .unwrap()
        ),
        Refusal::OccurrenceStarted { .. }
    ));
    // Nothing is due: B's tick does not mint a fresh first context of a
    // zooid that already lived, though no run realises the new declaration.
    for _ in 0..2 {
        assert!(matches!(
            refused(node_realise(&h.b, host_b, "occ-done", h.b_root.path()).unwrap()),
            Refusal::AlreadyRealised { run } if run == ran.run
        ));
        assert!(matches!(
            refused(adopt(&h.b, host_b, "occ-done", h.b_root.path()).unwrap()),
            Refusal::AlreadyRealised { .. }
        ));
    }
    assert_eq!(units(&h.a.launcher), 1);
    assert_eq!(units(&h.b_launcher), 0, "no child on B");
    // A later slot, due independently, starts on B, linked to its turn.
    let next = spawn_at(
        &h.b,
        "occ-done",
        PlaceWish::Here,
        Some("daily/2026-12-03"),
        None,
        portable(),
    )
    .submitted
    .unwrap()
    .occurrence;
    let launched = started(adopt(&h.b, host_b, "occ-done", h.b_root.path()).unwrap());
    assert_eq!(launched.occurrence, Some(next));
    assert_eq!(units(&h.b_launcher), 1);
    assert_eq!(all_runs_linked(&h.b, "occ-done"), 2);
}

#[test]
fn a_first_context_starts_once_for_a_new_zooid_and_again_after_a_rest() {
    let h = two_hosts();
    let host_b = h.b.local_host().unwrap();
    // Declared on A for B, no slot, never run: B's tick starts its first
    // context, once.
    spawn_at(
        &h.a.spawn,
        "occ-first",
        PlaceWish::At(Place::Host(host_b)),
        None,
        None,
        portable(),
    );
    h.upkeep(&h.b);
    let first = started(adopt(&h.b, host_b, "occ-first", h.b_root.path()).unwrap());
    assert_eq!(first.occurrence, None);
    h.b.settle(&SettleRequest {
        name: "occ-first".to_owned(),
        run: first.run,
        exit: Exit::from_systemd("exited", "0", "success"),
        report: Some(first.report.clone()),
        usage: None,
    })
    .unwrap();
    set_state(&h.b_launcher, "inactive");
    assert!(matches!(
        refused(adopt(&h.b, host_b, "occ-first", h.b_root.path()).unwrap()),
        Refusal::AlreadyRealised { .. }
    ));
    // Put at rest, then placed again (on A, from B): a placement after a rest
    // begins anew, so A's tick starts a first context.
    h.b.despawn(&crate::spawn::DespawnRequest {
        name: "occ-first".to_owned(),
        persona: "agent-cc".to_owned(),
        report: None,
        reason: None,
    })
    .unwrap();
    let host_a = h.a.spawn.local_host().unwrap();
    spawn_at(
        &h.b,
        "occ-first",
        PlaceWish::At(Place::Host(host_a)),
        None,
        None,
        portable(),
    );
    h.upkeep(&h.a.spawn);
    let again = started(adopt(&h.a.spawn, host_a, "occ-first", h.b_root.path()).unwrap());
    assert_eq!(again.occurrence, None);
    assert_eq!(units(&h.b_launcher), 1);
    assert_eq!(units(&h.a.launcher), 1);
}

/// Run `write` once, right after the next `submit` of this thread has written
/// (or found its slot already there) and before it reads the disposition back.
fn after_submit_write(write: impl FnOnce() + 'static) {
    crate::spawn::declaration::AFTER_SUBMIT_WRITE
        .with(|seam| *seam.borrow_mut() = Some(Box::new(write)));
}

/// Another host's commit into the Spawn collection whose signed record has
/// reached this pile ahead of its bytes, as sync delivers records before the
/// blobs they name. No upkeep here can attach it, so every strict read of
/// Spawn is incomplete until the bytes arrive ([`bytes_arrive`]).
fn record_without_bytes(storage: Storage, late: Fragment) -> impl FnOnce() + 'static {
    move || {
        storage
            .with_pile(|pile, signer| {
                let source = storage.open_collection_local(
                    pile,
                    DEFAULT_SCOPE_ID,
                    signer.verifying_key(),
                )?;
                crate::storage::residual_fixture::strand(pile, source, signer, late)?;
                Ok(())
            })
            .unwrap();
    }
}

/// The bytes of a [`record_without_bytes`] commit arrive.
fn bytes_arrive(storage: &Storage, late: &Fragment) {
    use triblespace::core::repo::BlobStorePut;
    storage
        .with_pile(|pile, _| {
            pile.put::<blobencodings::SimpleArchive, _>(late.facts().clone())?;
            pile.put::<blobencodings::SimpleArchive, _>(TribleSet::new())?;
            Ok(())
        })
        .unwrap();
}

fn slot_request(name: &str, slot: &str) -> SpawnRequest {
    SpawnRequest {
        brief: Some(format!("Recurring brief of {name}.")),
        name: Some(name.to_owned()),
        place: PlaceWish::Here,
        declare: DeclareWish::default(),
        spawner: "agent-cc".to_owned(),
        occurrence: Some(OccurrenceWish {
            slot: slot.to_owned(),
            workdir: None,
            reason: None,
        }),
    }
}

fn is_pending(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<crate::storage::IncompleteAttachedRead>()
        .is_some()
}

/// B stands a zooid with its first slot; both hosts see everything.
fn standing_on_b(h: &TwoHosts, name: &str) -> Spawned {
    h.upkeep(&h.b);
    seed_named(&h.b, &format!("Recurring brief of {name}."), name);
    let first = h.b.spawn(&slot_request(name, "first")).unwrap();
    h.upkeep(&h.b);
    first
}

/// The occurrences of `zooid` in `slot`, read once the late bytes have
/// arrived and B has caught up.
fn caught_up(
    h: &TwoHosts,
    late: &Fragment,
    zooid: Id,
    slot: &str,
) -> Vec<crate::spawn::occurrence::Occurrence> {
    bytes_arrive(&h.a.spawn.storage, late);
    h.upkeep(&h.b);
    h.b.occurrences(zooid)
        .unwrap()
        .into_iter()
        .filter(|occurrence| occurrence.slot == vec![slot.to_owned()])
        .collect()
}

/// A recurring slot submitted while another host's write lands right after
/// it: the occurrence is written, so the call answers its exact id with the
/// disposition not observed yet, instead of an error that hides the write.
#[test]
fn a_pending_read_after_the_write_answers_the_occurrence_without_its_disposition() {
    let h = two_hosts();
    let first = standing_on_b(&h, "occ-pend");
    let late = crate::storage::residual_fixture::unrelated_fragment();
    after_submit_write(record_without_bytes(
        h.a.spawn.storage.clone(),
        late.clone(),
    ));
    let spawned =
        h.b.spawn(&slot_request("occ-pend", "second"))
            .unwrap_or_else(|error| panic!("a written occurrence failed the call: {error:#}"));
    let submitted = spawned.submitted.unwrap();
    assert!(!submitted.already);
    assert_eq!(submitted.disposition, None, "not observed yet");
    // What the CLI and MCP say: no promise that a host starts it.
    let said = submitted.line("occ-pend");
    assert!(said.contains("disposition not observed yet"), "{said}");
    assert!(!said.contains("(pending)"), "{said}");
    // B's own strict read is still incomplete: the pend was real.
    assert!(is_pending(&h.b.occurrences(first.zooid).unwrap_err()));
    // Read back independently once caught up: exactly one occurrence, with
    // the id the call answered, submitted once.
    let written = caught_up(&h, &late, first.zooid, "second");
    assert_eq!(written.len(), 1);
    assert_eq!(written[0].id, submitted.occurrence);
    assert_eq!(written[0].submitted_at.len(), 1);
}

/// Once the index catches up, a later read gives the disposition the call
/// could not observe.
#[test]
fn the_disposition_a_pending_read_missed_is_read_once_caught_up() {
    let h = two_hosts();
    let first = standing_on_b(&h, "occ-later");
    let late = crate::storage::residual_fixture::unrelated_fragment();
    after_submit_write(record_without_bytes(
        h.a.spawn.storage.clone(),
        late.clone(),
    ));
    let submitted =
        h.b.spawn(&slot_request("occ-later", "second"))
            .unwrap()
            .submitted
            .unwrap();
    assert_eq!(submitted.disposition, None);
    let written = caught_up(&h, &late, first.zooid, "second");
    assert_eq!(written[0].disposition, Disposition::Pending);
    // Submitting the same slot again finds it, now with its disposition.
    let again =
        h.b.spawn(&slot_request("occ-later", "second"))
            .unwrap()
            .submitted
            .unwrap();
    assert!(again.already);
    assert_eq!(again.occurrence, submitted.occurrence);
    assert_eq!(again.disposition, Some(Disposition::Pending));
    let said = again.line("occ-later");
    assert!(said.contains("(pending)"), "{said}");
}

/// A pending read before anything is written still fails the call, and
/// nothing is written.
#[test]
fn a_pending_read_before_the_write_fails_and_writes_nothing() {
    let h = two_hosts();
    let first = standing_on_b(&h, "occ-before");
    let author = h.b.occurrences(first.zooid).unwrap()[0].author[0];
    let late = crate::storage::residual_fixture::unrelated_fragment();
    record_without_bytes(h.a.spawn.storage.clone(), late.clone())();
    let error =
        h.b.submit(
            first.zooid,
            &first.declaring,
            &OccurrenceWish {
                slot: "second".to_owned(),
                workdir: None,
                reason: None,
            },
            author,
        )
        .unwrap_err();
    assert!(is_pending(&error), "{error:#}");
    assert!(
        caught_up(&h, &late, first.zooid, "second").is_empty(),
        "nothing written"
    );
}

/// A slot that was already submitted writes nothing, and its read-back is
/// as strict as before: a pending read there still fails the call.
#[test]
fn an_already_submitted_slot_is_unchanged_by_a_pending_read() {
    let h = two_hosts();
    let first = standing_on_b(&h, "occ-again");
    let original = first.submitted.clone().unwrap();
    let late = crate::storage::residual_fixture::unrelated_fragment();
    after_submit_write(record_without_bytes(
        h.a.spawn.storage.clone(),
        late.clone(),
    ));
    let error = h.b.spawn(&slot_request("occ-again", "first")).unwrap_err();
    assert!(is_pending(&error), "{error:#}");
    let written = caught_up(&h, &late, first.zooid, "first");
    assert_eq!(written.len(), 1);
    assert_eq!(written[0].id, original.occurrence);
    assert_eq!(written[0].submitted_at.len(), 1, "nothing written again");
}

/// A read-back that fails for any other reason than an incomplete read
/// still fails the call after the write.
#[test]
fn a_faulty_read_after_the_write_still_fails_the_call() {
    let h = two_hosts();
    standing_on_b(&h, "occ-fault");
    let b_storage = h.b.storage.clone();
    after_submit_write(move || {
        crate::storage::residual_fixture::malformed_attachment_in(&b_storage, DEFAULT_SCOPE_ID)
    });
    let error = h.b.spawn(&slot_request("occ-fault", "second")).unwrap_err();
    assert!(!is_pending(&error), "a fault is not a pend: {error:#}");
}

#[test]
fn scheduled_hosted_turns_keep_the_declaration_and_attach_only_the_new_slot() -> Result<()> {
    for provider in [Provider::Codex, Provider::Claude] {
        let f = fixture();
        let name = "scheduled-reader";
        let wish = LaunchWish {
            scheduled: true,
            provider: Some(provider),
            ..Default::default()
        };
        let placed = spawn_slot(&f.spawn, name, None, wish.clone());
        let again = spawn_slot(&f.spawn, name, None, wish.clone());
        assert!(again.declaring.already);
        f.storage.close()?;

        let storage = Storage::new(
            f.storage.path().to_owned(),
            f.storage.key_path().map(Path::to_owned),
        );
        let mut launch = f.spawn.launch.clone();
        launch.parent_owned = true;
        // The fake CLI reads the actual one-shot stdin and writes the report by
        // the same route as the provider. No inbox event is supplied.
        use std::os::unix::fs::PermissionsExt;
        let fake = f.directory.path().join("bin/one-turn");
        std::fs::write(
            &fake,
            r#"#!/bin/sh
set -eu
grep -q 'Leave your declaration standing' || exit 3
case "$1" in
  exec) shift; while [ "$1" != -o ]; do shift; done; printf 'scheduled reply' > "$2" ;;
  -p) printf '%s\n' '{"type":"result","subtype":"success","result":"scheduled reply"}' ;;
  *) exit 4 ;;
esac
"#,
        )?;
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755))?;
        launch.codex = fake.clone();
        launch.claude = fake;
        launch.hosted_mcp = Some(HostedMcp {
            program: f.directory.path().join("bin/faculties"),
            credential_dir: f.directory.path().join("hosted-mcp"),
            url: "http://127.0.0.1:41234/".to_owned(),
            extra_servers: Vec::new(),
        });
        let owner = Spawn::new(storage, launch)
            .with_launcher(f.launcher.clone())
            .with_renderer(Arc::new(StubRenderer::default()));
        let view = owner.show(name)?;
        assert_eq!(view.declared.heads[0].launch()?, wish);
        let mut request = realising(name, None, Some(f.directory.path().join("lane")));
        request.first_only = true;
        request.declaration = Some(placed.declaration());
        let first = started(owner.realise(&request)?);
        assert!(first.occurrence.is_none());
        let child = first.child.as_ref().unwrap();
        assert!(!child.fed);
        let script = std::fs::read_to_string(&child.args[0])?;
        assert!(script.contains("mcp-stdio --credential"), "{script}");
        assert!(script.contains(&format!("{name}-{:x}.mcp-token", first.run)));
        assert!(
            !script.contains("app-server") && !script.contains("stream-json"),
            "{script}"
        );
        let prompt = std::fs::read_to_string(owner.launch.file(name, "prompt"))?;
        assert!(prompt.contains("Leave your declaration standing"));
        let finish_turn = |run: &Launched| -> Result<()> {
            let child = run.child.as_ref().unwrap();
            let status = child.command()?.status()?;
            assert!(status.success());
            assert!(std::fs::read_to_string(&run.report)?.contains("scheduled reply"));
            if provider == Provider::Claude {
                claude_transcript(
                    &f,
                    &claude_session_in_script(&f, run).unwrap(),
                    "scheduled reply",
                );
            }
            let finished = owner.finish(
                name,
                run.run,
                super::super::parent::ChildExit::from_status(status),
            )?;
            assert!(finished.next.is_none());
            Ok(())
        };
        finish_turn(&first)?;
        assert!(matches!(
            refused(owner.realise(&request)?),
            Refusal::AlreadyRealised { .. }
        ));
        let due = spawn_slot(&owner, name, Some("next"), wish);
        assert_eq!(due.declaration(), placed.declaration());
        let next = started(owner.realise(&request)?);
        assert_eq!(next.occurrence, Some(due.submitted.unwrap().occurrence));
        assert_ne!(next.run, first.run);
        assert!(!next.child.as_ref().unwrap().fed);
        finish_turn(&next)?;
        assert!(matches!(
            refused(owner.realise(&request)?),
            Refusal::AlreadyRealised { .. }
        ));
    }
    Ok(())
}

#[test]
fn scheduled_declaration_rejects_unsupported_provider_and_realisation_override() -> Result<()> {
    let f = fixture();
    let name = "scheduled-provider";
    let ordinary = spawn_slot(&f.spawn, name, None, medium());
    let request = |provider| SpawnRequest {
        name: Some(name.into()),
        brief: None,
        place: PlaceWish::Here,
        spawner: "agent-cc".into(),
        declare: DeclareWish {
            launch: LaunchWish {
                scheduled: true,
                provider: Some(provider),
                ..medium()
            },
            ..Default::default()
        },
        occurrence: None,
    };
    for provider in [Provider::Agy, Provider::Local, Provider::Mistral] {
        let error = f.spawn.spawn(&request(provider)).unwrap_err();
        assert!(
            error.to_string().contains("scheduled runs require"),
            "{error}"
        );
    }
    assert_eq!(
        f.spawn.show(name)?.declared.heads[0].id,
        ordinary.declaration()
    );
    let mut embedded = request(Provider::Claude);
    embedded.declare.model_spec = Some(*genid());
    assert!(f
        .spawn
        .spawn(&embedded)
        .unwrap_err()
        .to_string()
        .contains("embedded model"));
    let scheduled = f.spawn.spawn(&request(Provider::Auto))?;
    assert_ne!(scheduled.declaration(), ordinary.declaration());
    let mut launch = realising(name, None, Some(f.directory.path().join("lane")));
    launch.provider = Some(Provider::Agy);
    let error = f.spawn.realise(&launch).unwrap_err();
    assert!(
        error.to_string().contains("scheduled runs require"),
        "{error}"
    );
    assert!(f.spawn.show(name)?.runs.is_empty());
    let next = spawn_slot(&f.spawn, name, None, medium());
    assert_ne!(next.declaration(), scheduled.declaration());
    assert!(!f.spawn.show(name)?.declared.heads[0].scheduled);
    Ok(())
}

#[test]
fn idle_demand_replay_crash_rest_and_competing_placement() -> Result<()> {
    use crate::message::{ListOptions, Message};
    let f = fixture();
    let host = f.spawn.local_host()?;
    let author = f.spawn.active_persona("agent-cc")?;
    let brief = "Check on work that has gone quiet.";
    let (_, zooid, handle) = crate::spawn::spawn_core(brief)?;
    let name = f.spawn.naming(zooid, handle, author, None)?.name;
    let goal = *genid();
    let event = *genid();
    let send = |event| {
        crate::rules::idle::send_quiet_demand(
            &f.spawn,
            brief,
            author,
            host,
            event,
            goal,
            crate::clock::point_now()?,
            &TribleSet::new(),
        )
    };
    let messages = || Message::with_storage(f.storage.clone()).list(&ListOptions::new(&name));
    crate::spawn::declaration::interrupt_next_demand();
    assert!(send(event)
        .unwrap_err()
        .to_string()
        .contains("interrupted after demand message"));
    assert_eq!(messages()?.entries.len(), 1);
    f.storage.close()?;
    send(event)?;
    let first = f.spawn.show(&name)?;
    assert!(first.declared.heads[0].addressed_only);
    assert_eq!(first.id, zooid);
    let first_id = first.declared.heads[0].id;
    let mut launch = realising(&name, None, Some(f.directory.path().join("lane")));
    launch.provider = Some(Provider::Codex);
    launch.first_only = true;
    let run = started(f.spawn.realise(&launch)?);
    let second = *genid();
    send(second)?;
    assert_eq!(f.spawn.show(&name)?.declared.heads[0].id, first_id);
    assert!(f.spawn.occurrences(zooid)?.is_empty());
    assert_eq!(messages()?.entries.len(), 2);
    f.settle(&name, &run)?;
    set_state(&f.launcher, "inactive");
    send(second)?;
    let pending = f.spawn.occurrences(zooid)?;
    assert_eq!(pending.len(), 1);
    let next = started(f.spawn.realise(&launch)?);
    assert_eq!(next.occurrence, Some(pending[0].id));
    f.settle(&name, &next)?;
    set_state(&f.launcher, "inactive");
    f.spawn.despawn(&crate::spawn::DespawnRequest {
        name: name.clone(),
        persona: "agent-cc".into(),
        report: None,
        reason: None,
    })?;
    send(event)?;
    send(second)?;
    assert_eq!(
        f.spawn.show(&name)?.declared.heads[0].single_place()?,
        Place::Rest
    );
    send(*genid())?;
    let placed = f.spawn.show(&name)?;
    assert_eq!(placed.id, zooid);
    assert_eq!(placed.declared.heads[0].single_place()?, Place::Host(host));
    assert_ne!(placed.declared.heads[0].id, first_id);
    let other = crate::spawn::declaration::parse_host(&"37".repeat(32))?;
    f.spawn.spawn(&SpawnRequest {
        brief: None,
        name: Some(name.clone()),
        place: PlaceWish::At(Place::Host(other)),
        declare: Default::default(),
        spawner: "agent-cc".into(),
        occurrence: None,
    })?;
    let count = messages()?.entries.len();
    send(*genid())?;
    assert_eq!(messages()?.entries.len(), count);
    assert_eq!(
        f.spawn.show(&name)?.declared.heads[0].single_place()?,
        Place::Host(other)
    );
    Ok(())
}

#[test]
fn idle_demand_old_realised_slot_survives_rule_migration() -> Result<()> {
    let f = fixture();
    let host = f.spawn.local_host()?;
    let author = f.spawn.active_persona("agent-cc")?;
    let event = *genid();
    let slot = format!("idle/{event:x}");
    let sibling = *genid();
    let old = spawn_slot(
        &f.spawn,
        "old-reader",
        Some(&format!("idle/{sibling:x}")),
        medium(),
    );
    spawn_slot(&f.spawn, "old-reader", Some(&slot), medium());
    let _run = started(f.spawn.realise(&realising(
        "old-reader",
        None,
        Some(f.directory.path().join("lane")),
    ))?);
    let config = entity! { _ @
        crate::schemas::spawn::spawn::zooid:old.zooid, crate::schemas::spawn::spawn::under:old.declaration(),
        crate::schemas::spawn::spawn::host:host,
        triblespace::core::reactive::collection::schema::selects:crate::schemas::rules::IDLE_REVISION,
    };
    let brief = "Check quiet goals.";
    let (_, zooid, handle) = crate::spawn::spawn_core(brief)?;
    let name = f.spawn.naming(zooid, handle, author, None)?.name;
    let slots = f.spawn.occurrences(old.zooid)?;
    assert!(matches!(
        slots[0].disposition,
        Disposition::Superseded { .. }
    ));
    assert!(matches!(slots[1].disposition, Disposition::Started { .. }));
    for submitted in [sibling, event] {
        crate::rules::idle::send_quiet_demand(
            &f.spawn,
            brief,
            author,
            host,
            submitted,
            *genid(),
            crate::clock::point_now()?,
            config.facts(),
        )?;
    }
    assert_eq!(f.spawn.occurrences(old.zooid)?, slots);
    assert!(f.spawn.show(&name).is_err());
    Ok(())
}

#[test]
fn idle_demand_reawakening_selects_own_equal_span_memory() -> Result<()> {
    let renderer = StubRenderer::default();
    let authors = renderer.authors.clone();
    let budgets = renderer.calls.clone();
    let f = fixture_rendering(renderer);
    let host = f.spawn.local_host()?;
    let author = f.spawn.active_persona("agent-cc")?;
    let brief = "Check a quiet goal.";
    let (_, zooid, handle) = crate::spawn::spawn_core(brief)?;
    let name = f.spawn.naming(zooid, handle, author, None)?.name;
    let goal = *genid();
    let new_spell = || {
        crate::rules::idle::send_quiet_demand(
            &f.spawn,
            brief,
            author,
            host,
            *genid(),
            goal,
            crate::clock::point_now()?,
            &TribleSet::new(),
        )
    };
    new_spell()?;
    let mut request = realising(&name, None, Some(f.directory.path().join("lane")));
    request.provider = Some(Provider::Codex);
    let first = started(f.spawn.realise(&request)?);
    let first_budget = *budgets.lock().unwrap().last().unwrap();
    assert_eq!(authors.lock().unwrap().last(), Some(&None));
    let memories = crate::memory::Memory::with_storage(f.storage.clone());
    let t = crate::clock::now()?;
    memories.create_by(
        "Quiet goal amber",
        Some((t, t + hifitime::Duration::from_seconds(3.0))),
        &[],
        Some(&name),
    )?;
    memories.create_by(
        "Quiet goal green",
        Some((t, t + hifitime::Duration::from_seconds(3.0))),
        &[],
        Some("agent-cc"),
    )?;
    f.settle(&name, &first)?;
    set_state(&f.launcher, "inactive");
    f.spawn.despawn(&crate::spawn::DespawnRequest {
        name: name.clone(),
        persona: "agent-cc".into(),
        reason: None,
        report: None,
    })?;
    new_spell()?;
    let later = started(f.spawn.realise(&request)?);
    assert_eq!(later.persona, first.persona);
    assert!(f
        .spawn
        .show(&name)?
        .runs
        .iter()
        .all(|r| r.previous_context.is_empty()));
    let preferred = *authors.lock().unwrap().last().unwrap();
    let later_budget = *budgets.lock().unwrap().last().unwrap();
    assert_eq!(preferred, Some(first.persona));
    assert_eq!(later_budget, first_budget);
    let cover = |preferred_author| {
        memories.context(&crate::memory_cover::CoverOpts {
            preferred_author,
            ..crate::memory_cover::CoverOpts::plain(later_budget)
        })
    };
    assert!(cover(preferred)?.text.contains("Quiet goal amber"));
    assert!(!cover(preferred)?.text.contains("Quiet goal green"));
    assert!(cover(Some(author))?.text.contains("Quiet goal green"));
    Ok(())
}
