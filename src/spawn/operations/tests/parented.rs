//! Contract v0 (goal fd6af1f2): a scratch parent in each test stands in for
//! the node. It commits the run before any process exists, spawns the child
//! from the spec, drives the claimed feeder on the input it holds, reaps it,
//! and finishes it by its run.

use super::super::super::handoff::{Answer, Handoff, Offer, OfferState};
use super::super::parent::{ChildExit, Commit, LaunchRequest};
use super::*;

/// An agy that records the input it was given until its input ends.
fn fake_agy(f: &Fixture, tag: &str) -> (PathBuf, PathBuf) {
    use std::os::unix::fs::PermissionsExt as _;
    let got = f.directory.path().join(format!("{tag}.got"));
    let agy = f.directory.path().join("bin").join(format!("{tag}-agy"));
    std::fs::write(&agy, format!("#!/bin/sh\ncat > '{}'\n", got.display())).unwrap();
    std::fs::set_permissions(&agy, std::fs::Permissions::from_mode(0o755)).unwrap();
    (agy, got)
}

/// The fixture's configuration as a node's: it parents what it launches.
fn node(f: &Fixture, agy: &Path) -> Spawn {
    let agy = agy.to_path_buf();
    f.relaunch(|launch| {
        launch.parent_owned = true;
        launch.agy = agy;
    })
}

fn agy_request(f: &Fixture, name: &str) -> RunRequest {
    let mut request = named(f, &format!("Resident {name}, parented."), name, true);
    request.provider = Provider::Agy;
    request
}

fn committed(node: &Spawn, request: &LaunchRequest) -> Launched {
    match node.commit(request).unwrap() {
        Commit::Committed(launched) => *launched,
        other => panic!("not committed: {other:?}"),
    }
}

fn run_of(spawn: &Spawn, name: &str, run: Id) -> RunView {
    spawn
        .show(name)
        .unwrap()
        .runs
        .into_iter()
        .find(|context| context.id == run)
        .unwrap()
}

fn unfinished(node: &Spawn) -> Vec<Id> {
    node.unfinished()
        .unwrap()
        .into_iter()
        .map(|unfinished| unfinished.run)
        .collect()
}

fn offer_of(run: Id) -> Offer {
    Offer {
        delivery: byte_id(31),
        binding: byte_id(32),
        run,
        conversation: "c-parent".to_owned(),
        from: 0,
        report: "News: JP on Discord.\n".to_owned(),
        state: OfferState::Prepared,
    }
}

#[test]
fn a_node_commits_before_its_child_drives_its_input_and_finishes_it_by_run() {
    let f = fixture();
    let (agy, got) = fake_agy(&f, "parent");
    let node = node(&f, &agy);
    let request = LaunchRequest::Run(agy_request(&f, "parent-test"));
    let launched = committed(&node, &request);
    let run = launched.run;
    // Committed: recorded as this node's, and no process exists.
    assert!(f.launcher.started.lock().unwrap().is_empty());
    let context = run_of(&node, "parent-test", run);
    assert!(context.parent_owned);
    assert_eq!(context.parent_host, [node.local_host().unwrap()]);
    assert!(context.finished.is_empty());
    assert_eq!(unfinished(&node), [run]);
    let child = launched
        .child
        .clone()
        .expect("a node-owned launch returns its child");
    assert_eq!((child.name.as_str(), child.run), ("parent-test", run));
    // Its unit is the node's scope, wherever the run names one: a wait
    // reads the scope, never a service that does not exist.
    let scope = format!("{}.scope", crate::spawn::unit_for("parent-test"));
    assert_eq!(child.unit, scope);
    assert_eq!(launched.unit, scope);
    assert_eq!(context.unit, [scope.clone()]);
    assert!(child.fed);
    // The script runs the agent on the input the node holds: no feeder of
    // its own.
    let script = std::fs::read_to_string(&child.args[0]).unwrap();
    assert!(!script.contains(" feed "), "{script}");
    // Unfinished, it blocks every other launch of its zooid.
    assert!(node.commit(&request).is_err());
    // The scratch parent: spawn, drive the claimed feeder, close, reap.
    let mut process = child.command().unwrap().spawn().unwrap();
    let mut input = process.stdin.take().expect("the node holds the input");
    let mut feed = child.feed_request(Duration::from_millis(1));
    feed.rounds = Some(1);
    assert_eq!(node.feed(&feed, &mut input).unwrap(), FeedEnd::Rounds);
    let handoff = Handoff::new(&f.spawn.launch.state_dir, "parent-test");
    assert_eq!(handoff.custody().unwrap(), Some(run));
    drop(input);
    let status = process.wait().unwrap();
    assert!(status.success(), "{status}");
    let prompt = std::fs::read_to_string(f.spawn.launch.file("parent-test", "prompt")).unwrap();
    assert_eq!(fed_texts(&std::fs::read(&got).unwrap()), [prompt]);
    let finished = node
        .finish("parent-test", run, ChildExit::from_status(status))
        .unwrap();
    assert!(!finished.settled.already_ended);
    assert!(finished.next.is_none(), "not at its limit");
    let context = run_of(&node, "parent-test", run);
    assert!(!context.finished.is_empty());
    assert_eq!(context.exit_code, [0]);
    assert!(unfinished(&node).is_empty());
    // Fenced: the run's producers never take custody again.
    assert_eq!(handoff.custody().unwrap(), None);
    assert!(handoff.open(run, 0).is_err());
    assert_eq!(handoff.custody().unwrap(), None);
    // Finished by its run, again: nothing recorded twice.
    let again = node
        .finish("parent-test", run, ChildExit::from_status(status))
        .unwrap();
    assert!(again.settled.already_ended);
    assert!(f.launcher.started.lock().unwrap().is_empty());
    assert!(f.launcher.waiters.lock().unwrap().is_empty());
}

#[test]
fn a_run_whose_parent_was_lost_before_or_after_exec_ends_unknown_and_withdraws_nothing() {
    let f = fixture();
    let (agy, got) = fake_agy(&f, "lost");
    let first = node(&f, &agy);
    // Lost before the exec: committed, never started.
    let before = committed(&first, &LaunchRequest::Run(agy_request(&f, "before-test"))).run;
    // Lost after the exec: started, its input driven, its offer prepared.
    let after = committed(&first, &LaunchRequest::Run(agy_request(&f, "after-test")));
    let child = after.child.clone().unwrap();
    let mut process = child.command().unwrap().spawn().unwrap();
    let mut input = process.stdin.take().unwrap();
    let mut feed = child.feed_request(Duration::from_millis(1));
    feed.rounds = Some(1);
    first.feed(&feed, &mut input).unwrap();
    let handoff = Handoff::new(&f.spawn.launch.state_dir, "after-test");
    let offer = offer_of(after.run);
    assert_eq!(handoff.deliver(offer.clone()).unwrap(), Answer::Pending);
    // The first parent is gone: its end of the input closes with it, and no
    // one reaps its child.
    drop(input);
    drop(first);
    // The next node finds both by their runs.
    let second = node(&f, &agy);
    let mut found = unfinished(&second);
    found.sort();
    let mut expected = vec![before, after.run];
    expected.sort();
    assert_eq!(found, expected);
    for (name, run) in [("before-test", before), ("after-test", after.run)] {
        let finished = second.finish(name, run, ChildExit::Lost).unwrap();
        assert!(finished.next.is_none(), "{name}: no successor");
        let context = run_of(&second, name, run);
        assert!(!context.finished.is_empty(), "{name}");
        assert!(context.exit_code.is_empty(), "{name}: the exit is unknown");
        assert!(context.signal.is_empty(), "{name}: the exit is unknown");
    }
    assert!(unfinished(&second).is_empty());
    // Fenced: the old run's hook hands nothing off, and nothing was
    // withdrawn until the node asks about its predecessor's offer.
    assert_eq!(handoff.custody().unwrap(), None);
    assert_eq!(handoff.injection(after.run).unwrap(), None);
    assert!(handoff.open(after.run, 0).is_err());
    assert_eq!(
        handoff.offer().unwrap().unwrap().state,
        OfferState::Prepared
    );
    assert_eq!(
        handoff
            .lookup(offer.binding, offer.delivery, true, |_| Ok(String::new()))
            .unwrap(),
        Answer::NotSubmitted
    );
    assert!(f.launcher.started.lock().unwrap().is_empty());
    assert!(f.launcher.waiters.lock().unwrap().is_empty());
    // The scratch test reaps what its lost parent left.
    process.wait().unwrap();
    assert_eq!(fed_texts(&std::fs::read(&got).unwrap()).len(), 1);
}

#[test]
fn a_child_its_parent_could_not_start_ends_with_no_successor() {
    let f = fixture();
    let (agy, _) = fake_agy(&f, "unstarted");
    let node = node(&f, &agy);
    let run = committed(
        &node,
        &LaunchRequest::Run(agy_request(&f, "unstarted-test")),
    )
    .run;
    let finished = node
        .finish(
            "unstarted-test",
            run,
            ChildExit::NotStarted {
                error: "fork refused".to_owned(),
            },
        )
        .unwrap();
    assert!(finished.next.is_none());
    let context = run_of(&node, "unstarted-test", run);
    assert!(!context.finished.is_empty());
    assert!(context.exit_code.is_empty());
    assert!(unfinished(&node).is_empty());
    assert!(f.launcher.waiters.lock().unwrap().is_empty());
}

#[test]
fn a_context_at_its_limit_comes_back_as_the_same_parents_next_launch() {
    let f = fixture();
    let (agy, _) = fake_agy(&f, "limit");
    let node = node(&f, &agy);
    let first = committed(&node, &LaunchRequest::Run(agy_request(&f, "limit-test")));
    let _ = std::fs::remove_file(&first.report);
    let path = agy_transcript(
        &agy_home_of(&f, "limit-test"),
        "c-1",
        &[
            agy_line(0, 0),
            agy_line(1, 50_000),
            agy_line(2, 400_000),
            agy_line(3, SUMMARY),
        ],
        "",
    );
    let file = std::fs::File::options().write(true).open(&path).unwrap();
    file.set_modified(std::time::SystemTime::now() + Duration::from_secs(1))
        .unwrap();
    let finished = node
        .finish(
            "limit-test",
            first.run,
            ChildExit::Exited {
                code: Some(0),
                signal: None,
            },
        )
        .unwrap();
    // No waiter: the same parent prepares and starts it.
    assert!(f.launcher.waiters.lock().unwrap().is_empty());
    let told = f.told("limit-test");
    assert!(!told.contains("starts by itself"), "{told}");
    let Some(next @ LaunchRequest::Next { .. }) = finished.next else {
        panic!("no successor: {:?}", finished.next);
    };
    let second = committed(&node, &next);
    assert!(f.launcher.started.lock().unwrap().is_empty());
    assert!(second.child.is_some());
    let context = run_of(&node, "limit-test", second.run);
    assert_eq!(context.previous_context, [first.run]);
    assert!(context.parent_owned);
    assert_eq!(unfinished(&node), [second.run]);
}

#[test]
fn a_node_commits_only_with_a_parent_owned_configuration() {
    let f = fixture();
    let request = LaunchRequest::Run(agy_request(&f, "unowned-test"));
    assert!(f.spawn.commit(&request).is_err());
    let view = f.spawn.show("unowned-test").unwrap();
    assert!(view.runs.is_empty(), "no run was written");
}

#[test]
fn a_run_a_unit_parents_is_not_a_nodes_to_finish() {
    let f = fixture();
    let (agy, _) = fake_agy(&f, "unit");
    let node = node(&f, &agy);
    let launched = f.spawn.run(&agy_request(&f, "unit-test")).unwrap();
    assert!(node
        .finish("unit-test", launched.run, ChildExit::Lost)
        .is_err());
    assert!(run_of(&node, "unit-test", launched.run).finished.is_empty());
    assert!(node.unfinished().unwrap().is_empty());
}

/// The parent ends the claimed feeder itself (its child ended, or it is
/// going): an idle agent with nothing offered never fails a write, so the
/// feeder would otherwise go on reading forever.
#[test]
fn a_parent_stops_its_claimed_feeder_and_the_run_is_fenced() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let f = fixture();
    let (agy, _) = fake_agy(&f, "stop");
    let node = node(&f, &agy);
    let launched = committed(&node, &LaunchRequest::Run(agy_request(&f, "stop-test")));
    let child = launched.child.clone().unwrap();
    let mut feed = child.feed_request(Duration::from_millis(50));
    feed.rounds = Some(100);
    let stop = Arc::new(AtomicBool::new(false));
    let handoff = Handoff::new(&f.spawn.launch.state_dir, "stop-test");
    let asker = {
        let stop = stop.clone();
        let handoff = Handoff::new(&f.spawn.launch.state_dir, "stop-test");
        let run = launched.run;
        std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(20);
            while handoff.custody().unwrap() != Some(run) {
                assert!(std::time::Instant::now() < deadline, "no custody");
                std::thread::sleep(Duration::from_millis(5));
            }
            stop.store(true, Ordering::SeqCst);
            std::time::Instant::now()
        })
    };
    let mut out = Vec::new();
    let end = node.feed_until(&feed, &mut out, &stop).unwrap();
    let ended = std::time::Instant::now();
    let asked = asker.join().unwrap();
    assert_eq!(end, FeedEnd::Stopped);
    assert!(
        ended.duration_since(asked) < Duration::from_secs(2),
        "{:?}",
        ended.duration_since(asked)
    );
    assert_eq!(fed_texts(&out).len(), 1, "the prompt only");
    assert_eq!(handoff.custody().unwrap(), None);
    assert!(handoff.open(launched.run, 0).is_err());
}

/// A context over whose agent does not exit once its input closed (a
/// background task keeps it): its parent records that before it ends the
/// child, as the feeder does before it has a unit stopped, and the context
/// still goes on. Without the record the signal is no clean end.
#[test]
fn a_child_that_outlived_its_input_at_its_limit_still_goes_on() {
    let f = fixture();
    let (agy, _) = fake_agy(&f, "outlived");
    let node = node(&f, &agy);
    let at_limit = |name: &str| {
        let launched = committed(&node, &LaunchRequest::Run(agy_request(&f, name)));
        let _ = std::fs::remove_file(&launched.report);
        let path = agy_transcript(
            &agy_home_of(&f, name),
            "c-1",
            &[
                agy_line(0, 0),
                agy_line(1, 50_000),
                agy_line(2, 400_000),
                agy_line(3, SUMMARY),
            ],
            "",
        );
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(std::time::SystemTime::now() + Duration::from_secs(1))
            .unwrap();
        launched.run
    };
    let terminated = ChildExit::Exited {
        code: None,
        signal: Some(15),
    };
    let bare = at_limit("unrecorded-test");
    let finished = node
        .finish("unrecorded-test", bare, terminated.clone())
        .unwrap();
    assert!(finished.next.is_none(), "a signal alone is no clean end");
    let run = at_limit("outlived-test");
    node.outlived_input("outlived-test", run).unwrap();
    assert!(run_of(&node, "outlived-test", run).stopped_unexited);
    assert!(
        f.launcher.stopped.lock().unwrap().is_empty(),
        "no unit stop"
    );
    let finished = node.finish("outlived-test", run, terminated).unwrap();
    assert!(
        matches!(finished.next, Some(LaunchRequest::Next { after, .. }) if after == run),
        "{:?}",
        finished.next
    );
    // Only a node-owned run of this host's.
    let unit = f.spawn.run(&agy_request(&f, "unit-outlived-test")).unwrap();
    assert!(node.outlived_input("unit-outlived-test", unit.run).is_err());
}

/// A node that recorded its child outliving its input and was then lost
/// before it reaped it: recovery finishes the run as lost, and no
/// successor is due, by the shared predicate too.
#[test]
fn an_outlived_run_whose_parent_was_lost_is_not_due_a_successor() {
    let f = fixture();
    let (agy, _) = fake_agy(&f, "outlost");
    let node = node(&f, &agy);
    let launched = committed(&node, &LaunchRequest::Run(agy_request(&f, "outlost-test")));
    let run = launched.run;
    let _ = std::fs::remove_file(&launched.report);
    let path = agy_transcript(
        &agy_home_of(&f, "outlost-test"),
        "c-1",
        &[
            agy_line(0, 0),
            agy_line(1, 50_000),
            agy_line(2, 400_000),
            agy_line(3, SUMMARY),
        ],
        "",
    );
    let file = std::fs::File::options().write(true).open(&path).unwrap();
    file.set_modified(std::time::SystemTime::now() + Duration::from_secs(1))
        .unwrap();
    node.outlived_input("outlost-test", run).unwrap();
    let finished = node.finish("outlost-test", run, ChildExit::Lost).unwrap();
    assert!(finished.next.is_none());
    let view = node.show("outlost-test").unwrap();
    assert!(next_context_due(&view, run, node.local_host().unwrap()).is_err());
    assert!(node
        .commit(&LaunchRequest::Next {
            name: "outlost-test".to_owned(),
            after: run,
        })
        .is_err());
    assert_eq!(view.runs.len(), 1, "nothing started");
}

/// A parented agy run whose transcript holds a live conversation that did
/// not end its context: what an owner stop leaves behind.
fn living(node: &Spawn, f: &Fixture, name: &str) -> Launched {
    let launched = committed(node, &LaunchRequest::Run(agy_request(f, name)));
    let _ = std::fs::remove_file(&launched.report);
    let path = agy_transcript(
        &agy_home_of(f, name),
        "c-1",
        &[agy_line(0, 0), agy_line(1, 50_000)],
        "",
    );
    let file = std::fs::File::options().write(true).open(&path).unwrap();
    file.set_modified(std::time::SystemTime::now() + Duration::from_secs(1))
        .unwrap();
    launched
}

/// Goal 15b161d5's follow-up (12 Dec 2026): a context its own node stopped
/// on the node's way down comes back with the node, whatever exit the stop
/// left: an idle agent whose input closed exits 0, one past the grace is
/// signalled TERM or KILL, and an owner killed mid-shutdown leaves the run
/// lost. Lost still starts nothing from the finish itself (recovery's
/// invariant); the node's next placement pass finds it due. An agy zooid
/// goes on in its own conversation, and its brief says its host stopped it.
#[test]
fn a_context_its_node_stopped_comes_back_with_the_node() {
    let f = fixture();
    let (agy, _) = fake_agy(&f, "host-stop");
    let node = node(&f, &agy);
    let host = node.local_host().unwrap();
    let exits = [
        (
            "idle-test",
            ChildExit::Exited {
                code: Some(0),
                signal: None,
            },
        ),
        (
            "term-test",
            ChildExit::Exited {
                code: None,
                signal: Some(15),
            },
        ),
        (
            "kill-test",
            ChildExit::Exited {
                code: None,
                signal: Some(9),
            },
        ),
        ("lost-test", ChildExit::Lost),
    ];
    for (name, exit) in exits {
        let first = living(&node, &f, name);
        node.parent_stopped(name, first.run).unwrap();
        let finished = node.finish(name, first.run, exit.clone()).unwrap();
        if exit == ChildExit::Lost {
            assert!(
                finished.next.is_none(),
                "{name}: a lost finish starts nothing"
            );
        }
        let view = node.show(name).unwrap();
        let context = view.runs.iter().find(|run| run.id == first.run).unwrap();
        assert!(context.parent_stopped, "{name}: the stop is recorded");
        let (_, cause) = next_context_due_with_cause(&view, first.run, host)
            .unwrap_or_else(|why| panic!("{name}: not due: {why}"));
        assert_eq!(cause, NextContextCause::HostStopped, "{name}");
        let second = committed(
            &node,
            &LaunchRequest::Next {
                name: name.to_owned(),
                after: first.run,
            },
        );
        assert_eq!(
            run_of(&node, name, second.run).previous_context,
            [first.run],
            "{name}"
        );
        assert_eq!(
            second.agy_resume.conversation.as_deref(),
            Some("c-1"),
            "{name}: agy goes on in its own conversation ({})",
            second.agy_resume.reason
        );
        // A continued conversation is told why, in its first input.
        let brief = std::fs::read_to_string(second.report.with_extension("prompt")).unwrap();
        assert!(brief.contains("your host stopped it"), "{name}: {brief}");
    }
}

/// CC, 14 Dec 2026 (goal e0473dcb): a next context of a zooid `auto` put on
/// one codex account goes on drawing on that account, through this host's
/// login for it, not the host's default login. When the host has no login
/// for it, the default runs and the reason says so.
#[test]
fn a_next_context_goes_on_with_its_predecessors_codex_account() {
    use crate::schemas::quota::{PROVIDER_CLAUDE, PROVIDER_CODEX};
    let f = fixture();
    let (spent_login, spent) = codex_login(f.directory.path(), "spent.json", "acct-spent");
    let (free_login, free) = codex_login(f.directory.path(), "free.json", "acct-free");
    let node = f.relaunch(|launch| {
        launch.parent_owned = true;
        launch.codex_auth = vec![spent_login.clone(), free_login.clone()];
    });
    read_quota(&f, PROVIDER_CLAUDE, "claude-account", 50.0);
    read_quota(&f, PROVIDER_CODEX, &spent, 100.0);
    read_quota(&f, PROVIDER_CODEX, &free, 0.0);
    let mut request = named(&f, "Codex resident on accounts.", "account-test", true);
    request.provider = Provider::Auto;
    let first = committed(&node, &LaunchRequest::Run(request));
    assert_eq!(
        run_of(&node, "account-test", first.run).account,
        [free.clone()]
    );
    node.parent_stopped("account-test", first.run).unwrap();
    node.finish(
        "account-test",
        first.run,
        ChildExit::Exited {
            code: Some(0),
            signal: None,
        },
    )
    .unwrap();
    let second = committed(
        &node,
        &LaunchRequest::Next {
            name: "account-test".to_owned(),
            after: first.run,
        },
    );
    let run = run_of(&node, "account-test", second.run);
    assert_eq!(run.provider, ["codex"]);
    assert_eq!(run.account, [free.clone()]);
    let home = hosted::codex_home(&node.launch.state_dir, "account-test", second.run);
    assert_eq!(
        std::fs::read_link(home.join("auth.json")).unwrap(),
        free_login
    );

    // A host without a login for that account doesn't fall back to its
    // default login, which is the spent one here: it scores its own codex
    // logins as auto does and runs on the one with headroom.
    let (other_login, other) = codex_login(f.directory.path(), "other.json", "acct-other");
    read_quota(&f, PROVIDER_CODEX, &other, 20.0);
    let elsewhere = f.relaunch(|launch| {
        launch.parent_owned = true;
        launch.codex_auth = vec![spent_login.clone(), other_login.clone()];
    });
    elsewhere
        .parent_stopped("account-test", second.run)
        .unwrap();
    elsewhere
        .finish(
            "account-test",
            second.run,
            ChildExit::Exited {
                code: Some(0),
                signal: None,
            },
        )
        .unwrap();
    let third = committed(
        &elsewhere,
        &LaunchRequest::Next {
            name: "account-test".to_owned(),
            after: second.run,
        },
    );
    let run = run_of(&elsewhere, "account-test", third.run);
    assert_eq!(run.account, [other.clone()]);
    assert!(
        run.provider_reason[0].contains(&format!(
            "account {} has no codex login on this host, so it chose codex account {}",
            &free[..8],
            &other[..8]
        )),
        "{:?}",
        run.provider_reason
    );
    let home = hosted::codex_home(&elsewhere.launch.state_dir, "account-test", third.run);
    assert_eq!(
        std::fs::read_link(home.join("auth.json")).unwrap(),
        other_login
    );
}

/// Astra review 04459df3: when an ordinary context continuation carries a named
/// Codex account absent on this host and this host configures `[missing file,
/// existing unnamed file]` with a fresh positive Codex reading, local
/// reselection picks the unnamed offer (`account: None`) and must launch on the
/// existing unnamed file rather than falling back to the missing first path.
#[test]
fn a_next_context_reselects_existing_unnamed_codex_login_when_first_is_absent() {
    use crate::schemas::quota::PROVIDER_CODEX;

    let f = fixture();
    let (prior_login, prior) = codex_login(f.directory.path(), "prior.json", "acct-prior");
    let absent_first = f.directory.path().join("absent-first-auth.json");
    let unnamed_second = f.directory.path().join("unnamed-second-auth.json");
    std::fs::write(&unnamed_second, r#"{"tokens":{}}"#).unwrap();
    assert_eq!(login_account(&unnamed_second), None);

    let first_node = f.relaunch(|launch| {
        launch.parent_owned = true;
        launch.codex_auth = vec![prior_login.clone()];
    });
    read_quota(&f, PROVIDER_CODEX, &prior, 20.0);
    let mut request = named(
        &f,
        "Codex continuation to unnamed login.",
        "unnamed-cont",
        true,
    );
    request.provider = Provider::Codex;
    let first = committed(&first_node, &LaunchRequest::Run(request));
    assert_eq!(
        run_of(&first_node, "unnamed-cont", first.run).account,
        [prior.clone()]
    );

    let next_node = f.relaunch(|launch| {
        launch.parent_owned = true;
        launch.codex_auth = vec![absent_first.clone(), unnamed_second.clone()];
    });
    next_node.parent_stopped("unnamed-cont", first.run).unwrap();
    next_node
        .finish(
            "unnamed-cont",
            first.run,
            ChildExit::Exited {
                code: Some(0),
                signal: None,
            },
        )
        .unwrap();
    let second = committed(
        &next_node,
        &LaunchRequest::Next {
            name: "unnamed-cont".to_owned(),
            after: first.run,
        },
    );
    let run = run_of(&next_node, "unnamed-cont", second.run);
    assert_eq!(run.provider, ["codex"]);
    assert!(
        run.provider_reason[0].contains(&format!(
            "account {} has no codex login on this host, so it chose codex",
            &prior[..8]
        )),
        "{:?}",
        run.provider_reason
    );
    let home = hosted::codex_home(&next_node.launch.state_dir, "unnamed-cont", second.run);
    assert_eq!(
        std::fs::read_link(home.join("auth.json")).unwrap(),
        unnamed_second
    );
}

/// Without the node's record, an end the node did not say it caused keeps
/// its meaning: a signal, an exit 0 short of the limit, and a lost run of a
/// zooid no declaration stands for each leave the zooid down, as before (a
/// standing zooid's lost run comes back: see the tests below).
#[test]
fn an_end_its_node_did_not_record_stopping_still_starts_nothing() {
    let f = fixture();
    let (agy, _) = fake_agy(&f, "unstopped");
    let node = node(&f, &agy);
    let host = node.local_host().unwrap();
    for (name, exit) in [
        (
            "plain-idle-test",
            ChildExit::Exited {
                code: Some(0),
                signal: None,
            },
        ),
        (
            "plain-term-test",
            ChildExit::Exited {
                code: None,
                signal: Some(15),
            },
        ),
        ("plain-lost-test", ChildExit::Lost),
    ] {
        let first = living(&node, &f, name);
        let finished = node.finish(name, first.run, exit).unwrap();
        assert!(finished.next.is_none(), "{name}");
        let view = node.show(name).unwrap();
        assert!(!view.runs[0].parent_stopped, "{name}");
        assert!(
            next_context_due(&view, first.run, host).is_err(),
            "{name}: not due"
        );
    }
}

/// The zooid's own choices still win over its host's stop: a zooid put at
/// rest (here by a despawn) stays at rest.
#[test]
fn a_host_stopped_zooid_that_was_put_at_rest_stays_at_rest() {
    let f = fixture();
    let (agy, _) = fake_agy(&f, "rested");
    let node = node(&f, &agy);
    let host = node.local_host().unwrap();
    let first = living(&node, &f, "rested-test");
    node.parent_stopped("rested-test", first.run).unwrap();
    node.finish(
        "rested-test",
        first.run,
        ChildExit::Exited {
            code: None,
            signal: Some(15),
        },
    )
    .unwrap();
    f.spawn
        .despawn(&crate::spawn::DespawnRequest {
            name: "rested-test".to_owned(),
            persona: "agent-cc".to_owned(),
            report: None,
            reason: Some("done".to_owned()),
        })
        .unwrap();
    let view = node.show("rested-test").unwrap();
    let why = next_context_due(&view, first.run, host).unwrap_err();
    assert!(why.contains("rest") || why.contains("despawn"), "{why}");
    assert!(node
        .commit(&LaunchRequest::Next {
            name: "rested-test".to_owned(),
            after: first.run,
        })
        .is_err());
}

/// The crash-loop guard stays: contexts its host keeps stopping within
/// minutes come back twice, and the third does not start by itself.
#[test]
fn host_stopped_contexts_that_keep_ending_quickly_stop_at_the_guard() {
    let f = fixture();
    let (agy, _) = fake_agy(&f, "quick");
    let node = node(&f, &agy);
    let host = node.local_host().unwrap();
    let name = "quick-test";
    let mut run = living(&node, &f, name).run;
    for round in 1..=QUICK_CONTEXTS {
        node.parent_stopped(name, run).unwrap();
        node.finish(
            name,
            run,
            ChildExit::Exited {
                code: None,
                signal: Some(15),
            },
        )
        .unwrap();
        let view = node.show(name).unwrap();
        let due = next_context_due(&view, run, host);
        if round < QUICK_CONTEXTS {
            assert!(due.is_ok(), "round {round}: {:?}", due.err());
            run = committed(
                &node,
                &LaunchRequest::Next {
                    name: name.to_owned(),
                    after: run,
                },
            )
            .run;
        } else {
            let why = due.unwrap_err();
            assert!(why.contains("within"), "round {round}: {why}");
        }
    }
}

/// Only the node that parents a run, and only before its end is recorded,
/// says it stopped it: a finished run, or one a unit launched, is refused.
#[test]
fn only_a_live_run_of_this_node_can_be_recorded_as_stopped_by_it() {
    let f = fixture();
    let (agy, _) = fake_agy(&f, "guarded");
    let node = node(&f, &agy);
    let first = living(&node, &f, "ended-test");
    node.finish(
        "ended-test",
        first.run,
        ChildExit::Exited {
            code: Some(1),
            signal: None,
        },
    )
    .unwrap();
    assert!(node.parent_stopped("ended-test", first.run).is_err());
    assert!(!run_of(&node, "ended-test", first.run).parent_stopped);
    let unit = f.spawn.run(&agy_request(&f, "unit-stopped-test")).unwrap();
    assert!(node.parent_stopped("unit-stopped-test", unit.run).is_err());
}

/// Goal d2078513, note 3447a8bb: on Stars v11 and v12 a node going down
/// could not record stopping its own live run while a Spawn foundation
/// synced from elsewhere was still unread, so the run ended lost and its
/// zooid did not come back by itself. The record is read over what is
/// here: the run's own commit is, and the foundation it cannot read holds
/// nothing of this run.
#[test]
fn a_node_records_stopping_its_run_while_an_unrelated_spawn_foundation_is_unread() {
    use super::prewrite::bytes_arrive;
    use crate::storage::residual_fixture::{strand_in, unrelated_fragment};
    use crate::storage::IncompleteAttachedRead;
    let f = fixture();
    let (agy, _) = fake_agy(&f, "unread-stop");
    let node = node(&f, &agy);
    let host = node.local_host().unwrap();
    let name = "unread-stop-test";
    let first = living(&node, &f, name);
    let outliving = living(&node, &f, "unread-outlived-test");
    let late = unrelated_fragment();
    let away = strand_in(&f.storage, DEFAULT_SCOPE_ID, late.clone());
    // A decision's complete view refuses while the foundation is unread.
    let refused = node.show(name).unwrap_err();
    assert!(
        refused.downcast_ref::<IncompleteAttachedRead>().is_some(),
        "{refused:#}"
    );

    node.parent_stopped(name, first.run).unwrap();
    let shown = node.show_read(name).unwrap();
    assert!(
        shown.notes.iter().any(|note| note.contains(&away)),
        "{:?}",
        shown.notes
    );
    let context = shown.value.runs.iter().find(|run| run.id == first.run);
    assert!(context.unwrap().parent_stopped, "the stop is recorded");
    // Its record of a child that outlived its closed input reads the same way.
    node.outlived_input("unread-outlived-test", outliving.run)
        .unwrap();
    let outlived = node.show_read("unread-outlived-test").unwrap().value;
    assert!(outlived.runs[0].stopped_unexited);

    // The owner went down before it could reap the child. Once the
    // foundation is read, the next owner finishes the run as lost, and the
    // zooid comes back with the node.
    bytes_arrive(&f.storage, DEFAULT_SCOPE_ID, &late);
    node.publish(unrelated_fragment()).unwrap();
    node.finish(name, first.run, ChildExit::Lost).unwrap();
    let view = node.show(name).unwrap();
    let (_, cause) = next_context_due_with_cause(&view, first.run, host)
        .unwrap_or_else(|why| panic!("not due: {why}"));
    assert_eq!(cause, NextContextCause::HostStopped);
}

/// With a Spawn foundation unread, the stop record still refuses what the
/// facts it can read prove: a run whose end is recorded, one a unit
/// launched, and one another host's node parents. A run it cannot find
/// while foundations are unread is that incomplete read, attested as
/// pending before anything was written, never a stop recorded blind.
#[test]
fn an_unread_spawn_foundation_leaves_the_stop_record_refusing_what_it_can_read() {
    use crate::spawn::PendingBeforeWrite;
    use crate::storage::residual_fixture::{strand_in, unrelated_fragment};
    use crate::storage::IncompleteAttachedRead;
    let f = fixture();
    let (agy, _) = fake_agy(&f, "unread-guard");
    let node = node(&f, &agy);
    let ended = living(&node, &f, "unread-ended-test");
    node.finish(
        "unread-ended-test",
        ended.run,
        ChildExit::Exited {
            code: Some(1),
            signal: None,
        },
    )
    .unwrap();
    let unit = f.spawn.run(&agy_request(&f, "unread-unit-test")).unwrap();
    // A live run of the same zooid that another host's node parents.
    let elsewhere = genid().id;
    let other = ed25519_dalek::SigningKey::from_bytes(&[7; 32])
        .verifying_key()
        .to_inline();
    let zooid = node.show("unread-ended-test").unwrap().id;
    let started: IntervalValue = crate::clock::point_now().unwrap();
    node.publish(entity! { ExclusiveId::force_ref(&elsewhere) @
        metadata::tag: KIND_RUN,
        attrs::of: zooid,
        attrs::host: other,
        metadata::tag: TAG_PARENT_OWNED_RUN,
        metadata::started_at: started,
    })
    .unwrap();
    strand_in(&f.storage, DEFAULT_SCOPE_ID, unrelated_fragment());

    let proven = |name: &str, run: Id| {
        let error = node.parent_stopped(name, run).unwrap_err();
        assert!(
            error.downcast_ref::<IncompleteAttachedRead>().is_none(),
            "{name}: refused on what it read, not on what it could not: {error:#}"
        );
    };
    proven("unread-ended-test", ended.run);
    proven("unread-unit-test", unit.run);
    proven("unread-ended-test", elsewhere);
    let error = node
        .parent_stopped("unread-ended-test", genid().id)
        .unwrap_err();
    assert!(
        error.downcast_ref::<IncompleteAttachedRead>().is_some(),
        "{error:#}"
    );
    assert!(
        error.downcast_ref::<PendingBeforeWrite>().is_some(),
        "{error:#}"
    );
    let shown = node.show_read("unread-ended-test").unwrap().value;
    assert!(
        shown.runs.iter().all(|run| !run.parent_stopped),
        "nothing was recorded"
    );
    let unit_shown = node.show_read("unread-unit-test").unwrap().value;
    assert!(!unit_shown.runs[0].parent_stopped);
}

/// A first-only realisation of `name`'s standing declaration on agy, as a
/// node's placement pass asks for it.
fn first_only(f: &Fixture, name: &str) -> crate::spawn::RealiseRequest {
    crate::spawn::RealiseRequest {
        name: name.to_owned(),
        workdir: Some(f.directory.path().join("lane")),
        effort: None,
        provider: Some(Provider::Agy),
        cover: CoverWish::default(),
        resident: false,
        spawner: None,
        declaration: None,
        first_only: true,
        occurrence: None,
        workdir_root: None,
    }
}

/// A zooid declared on this host and realised by its node, whose transcript
/// holds a live conversation: what an owner crash leaves behind.
fn standing(node: &Spawn, f: &Fixture, name: &str) -> Launched {
    let brief = format!("Standing {name}.");
    f.existing_named(&brief, name);
    f.spawn
        .spawn(&crate::spawn::SpawnRequest {
            brief: Some(brief),
            name: Some(name.to_owned()),
            place: crate::spawn::PlaceWish::Here,
            declare: crate::spawn::DeclareWish::default(),
            spawner: "agent-cc".to_owned(),
            occurrence: None,
        })
        .unwrap();
    let launched = committed(node, &LaunchRequest::Realise(first_only(f, name)));
    let _ = std::fs::remove_file(&launched.report);
    converse(f, name, 2);
    launched
}

/// `name`'s agy conversation `c-1`, now `steps` calls long.
fn converse(f: &Fixture, name: &str, steps: u64) {
    let lines: Vec<String> = (0..steps)
        .map(|step| agy_line(step, step * 50_000))
        .collect();
    let path = agy_transcript(&agy_home_of(f, name), "c-1", &lines, "");
    let file = std::fs::File::options().write(true).open(&path).unwrap();
    file.set_modified(std::time::SystemTime::now() + Duration::from_secs(steps))
        .unwrap();
}

/// Goal ad12ea7f (JP, 14 Dec 2026): a standing zooid whose run its own node
/// lost (the owner crashed, or could not record stopping it) comes back by
/// itself, as one its node stopped does. Recovery's finish still starts
/// nothing; the node's next placement pass, refused a first context, finds
/// the next one due.
#[test]
fn a_standing_zooids_lost_run_comes_back_with_its_node() {
    let f = fixture();
    let (agy, _) = fake_agy(&f, "standing-lost");
    let node = node(&f, &agy);
    let host = node.local_host().unwrap();
    let name = "standing-lost-test";
    let first = standing(&node, &f, name);
    let finished = node.finish(name, first.run, ChildExit::Lost).unwrap();
    assert!(finished.next.is_none(), "a lost finish starts nothing");
    assert!(matches!(
        node.commit(&LaunchRequest::Realise(first_only(&f, name)))
            .unwrap(),
        Commit::Refused(crate::spawn::Refusal::AlreadyRealised { run }) if run == first.run
    ));
    let view = node.show(name).unwrap();
    let (_, cause) = next_context_due_with_cause(&view, first.run, host)
        .unwrap_or_else(|why| panic!("not due: {why}"));
    assert_eq!(cause, NextContextCause::Lost);
    let second = committed(
        &node,
        &LaunchRequest::Next {
            name: name.to_owned(),
            after: first.run,
        },
    );
    assert_eq!(
        run_of(&node, name, second.run).previous_context,
        [first.run]
    );
    assert_eq!(
        second.agy_resume.conversation.as_deref(),
        Some("c-1"),
        "agy goes on in its own conversation ({})",
        second.agy_resume.reason
    );
}

/// A lost run is its own node's to bring back, and only while its zooid
/// stands there: at rest it stays at rest, and once declared on another
/// host neither node starts it (JP, 13 Dec: a copy of a zooid on two hosts
/// is reconciled at rollover, but none is started for a run another host
/// owns).
#[test]
fn a_lost_run_stays_down_at_rest_or_once_its_zooid_lives_elsewhere() {
    let f = fixture();
    let (agy, _) = fake_agy(&f, "lost-down");
    let node = node(&f, &agy);
    let host = node.local_host().unwrap();

    let rested = standing(&node, &f, "lost-rested-test");
    node.finish("lost-rested-test", rested.run, ChildExit::Lost)
        .unwrap();
    f.spawn
        .despawn(&crate::spawn::DespawnRequest {
            name: "lost-rested-test".to_owned(),
            persona: "agent-cc".to_owned(),
            report: None,
            reason: Some("done".to_owned()),
        })
        .unwrap();
    let view = node.show("lost-rested-test").unwrap();
    let why = next_context_due(&view, rested.run, host).unwrap_err();
    assert!(why.contains("rest") || why.contains("despawn"), "{why}");

    let moved = standing(&node, &f, "lost-moved-test");
    node.finish("lost-moved-test", moved.run, ChildExit::Lost)
        .unwrap();
    let far: HostKey = Inline::new([42; 32]);
    f.spawn
        .spawn(&crate::spawn::SpawnRequest {
            brief: None,
            name: Some("lost-moved-test".to_owned()),
            place: crate::spawn::PlaceWish::At(crate::spawn::Place::Host(far)),
            declare: crate::spawn::DeclareWish::default(),
            spawner: "agent-cc".to_owned(),
            occurrence: None,
        })
        .unwrap();
    let view = node.show("lost-moved-test").unwrap();
    let here = next_context_due(&view, moved.run, host).unwrap_err();
    assert!(here.contains("lives on"), "{here}");
    let there = next_context_due(&view, moved.run, far).unwrap_err();
    assert!(there.contains("another host"), "{there}");
}

/// No crash loop, by structure, not by a timer: a context started for a
/// lost run that is itself lost before its first turn (nothing of its own
/// part of the conversation, no reply, no capacity end) does not start
/// another; it is left for a person. One that lived first comes back again.
#[test]
fn a_context_started_for_a_lost_run_and_lost_before_its_first_turn_stays_down() {
    let f = fixture();
    let (agy, _) = fake_agy(&f, "lost-loop");
    let node = node(&f, &agy);
    let host = node.local_host().unwrap();
    for (name, lives) in [("lost-twice-test", false), ("lost-lived-test", true)] {
        let first = standing(&node, &f, name);
        node.finish(name, first.run, ChildExit::Lost).unwrap();
        let second = committed(
            &node,
            &LaunchRequest::Next {
                name: name.to_owned(),
                after: first.run,
            },
        );
        let _ = std::fs::remove_file(&second.report);
        if lives {
            converse(&f, name, 3);
        }
        node.finish(name, second.run, ChildExit::Lost).unwrap();
        let view = node.show(name).unwrap();
        let due = next_context_due_with_cause(&view, second.run, host);
        if lives {
            let (_, cause) = due.unwrap_or_else(|why| panic!("{name}: not due: {why}"));
            assert_eq!(cause, NextContextCause::Lost, "{name}");
        } else {
            let why = due.unwrap_err();
            assert!(why.contains("first turn"), "{name}: {why}");
            assert!(
                node.commit(&LaunchRequest::Next {
                    name: name.to_owned(),
                    after: second.run,
                })
                .is_err(),
                "{name}"
            );
        }
    }
}

/// A quota refusal can be the last line before the next provider replaces
/// the Claude reader. That provider must not need a Claude transcript.
#[test]
fn reaped_claude_leaves_the_offer_verdict_for_a_different_provider() {
    use crate::spawn::handoff::{delivery_line, Evidence};
    for (ending, expected) in [
        ("quota", "retry"),
        ("retry", "accepted"),
        ("other", "held"),
        ("unrelated", "held"),
        ("lost", "held"),
        ("torn", "held"),
    ] {
        let f = fixture();
        let node = node(&f, Path::new("/unused"));
        let name = "claude-quota";
        let mut req = named(&f, "Read my news.", name, true);
        req.provider = Provider::Claude;
        let run = committed(&node, &LaunchRequest::Run(req)).run;
        let session = claude_session_for(run);
        let offer = Offer {
            conversation: session.clone(),
            ..offer_of(run)
        };
        let handoff = Handoff::new(&node.launch.state_dir, name);
        handoff.open(run, 0).unwrap();
        handoff.deliver(offer.clone()).unwrap();
        assert!(handoff.steer_stdin_from(run, 0, |_| Ok(())).unwrap());
        let project = f.directory.path().join("claude-projects/-lane");
        std::fs::create_dir_all(&project).unwrap();
        let path = project.join(format!("{session}.jsonl"));
        let user = serde_json::json!({"type":"user","uuid":"u","sessionId":session,
            "message":{"role":"user","content":delivery_line(offer.delivery)}});
        let refusal = serde_json::json!({"type":"assistant","uuid":"a","parentUuid":if ending == "unrelated" {"v"} else {"u"},"sessionId":session,
            "isApiErrorMessage":true,"apiError":if ending=="other" {"unknown"} else {"usage_limit_reached"},
            "message":{"role":"assistant","content":[]}});
        let mut transcript = format!("{user}\n{refusal}\n");
        if ending == "retry" {
            transcript.push_str(
                "{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[]}}\n",
            );
        } else if ending == "torn" {
            transcript.push_str("{\"type\":\"assistant\"");
        }
        std::fs::write(&path, transcript).unwrap();
        let exit = if ending == "lost" {
            ChildExit::Lost
        } else {
            ChildExit::Exited {
                code: Some(1),
                signal: None,
            }
        };
        node.finish(name, run, exit).unwrap();
        handoff.open(byte_id(42), 0).unwrap();
        let status = handoff
            .lookup_by(offer.binding, offer.delivery, true, |_| {
                Ok(Evidence::Nothing)
            })
            .unwrap();
        match expected {
            "retry" => assert_eq!(status, Answer::NotSubmitted),
            "accepted" => assert!(matches!(status, Answer::Accepted { .. })),
            _ => assert_eq!(status, Answer::Held),
        }
    }
}

/// A Codex `usage_limit_exceeded` refusal on the final turn can happen right
/// before a different provider replaces Codex. Reaping the run must record the
/// verdict in the sidecar so the successor does not need a Codex reader.
#[test]
fn reaped_codex_leaves_the_offer_verdict_for_a_different_provider() {
    use crate::spawn::handoff::{delivery_line, Evidence};
    use serde_json::json;
    for (ending, expected) in [
        ("quota", "retry"),
        ("steer_quota", "retry"),
        ("retry", "accepted"),
        ("other", "held"),
        ("context", "held"),
        ("unrelated", "held"),
        ("missing_turn", "held"),
        ("reply", "held"),
        ("trailing", "held"),
        ("prior_ambiguous", "held"),
        ("lost", "held"),
        ("torn", "held"),
    ] {
        let f = fixture();
        let node = node(&f, Path::new("/unused"));
        let name = "codex-quota";
        let mut req = named(&f, "Read my news.", name, true);
        req.provider = Provider::Codex;
        let run = committed(&node, &LaunchRequest::Run(req)).run;
        let session = "01a2a937-eb20-7ea2-98e6-c9c13e5d2b83".to_owned();
        let offer = Offer {
            conversation: session.clone(),
            ..offer_of(run)
        };
        let handoff = Handoff::new(&node.launch.state_dir, name);
        handoff.open(run, 0).unwrap();
        handoff.deliver(offer.clone()).unwrap();
        assert!(handoff.steer_stdin_from(run, 0, |_| Ok(())).unwrap());

        let sessions_dir =
            hosted::codex_home(&node.launch.state_dir, name, run).join("sessions/2026/12/25");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        let path = sessions_dir.join(format!("rollout-2026-12-25T00-42-05-{session}.jsonl"));

        let turn_id = "01a2aaa5-d85f-7d90-8741-d8e256bb9bd0";
        let started = json!({
            "type": "event_msg",
            "payload": {"type": "task_started", "turn_id": turn_id}
        });
        let user = if ending == "steer_quota" {
            json!({
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": delivery_line(offer.delivery)}],
                    "internal_chat_message_metadata_passthrough": {"turn_id": turn_id}
                }
            })
        } else {
            json!({
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": delivery_line(offer.delivery)}]
                }
            })
        };
        let user_item = json!({
            "type": "event_msg",
            "payload": {
                "type": "item_completed",
                "turn_id": turn_id,
                "item": {"type": "UserMessage", "client_id": format!("{:x}", offer.delivery)}
            }
        });
        let token_count = json!({
            "type": "event_msg",
            "payload": {"type": "token_count", "info": {"total_token_usage": {"input_tokens": 100}}}
        });
        let complete_turn = match ending {
            "unrelated" => json!("other-turn-id"),
            "missing_turn" => json!(null),
            _ => json!(turn_id),
        };
        let error_code = match ending {
            "other" => "other",
            "context" => "context_window_exceeded",
            _ => "usage_limit_exceeded",
        };
        let last_msg = if ending == "reply" {
            json!("partial answer")
        } else {
            json!(null)
        };
        let refusal = json!({
            "type": "event_msg",
            "payload": {
                "type": "task_complete",
                "turn_id": complete_turn,
                "last_agent_message": last_msg,
                "error": {
                    "message": "You’ve hit your usage limit.",
                    "codex_error_info": error_code
                }
            }
        });

        let mut transcript = String::new();
        if ending == "prior_ambiguous" {
            let prior_start =
                json!({"type": "event_msg", "payload": {"type": "task_started", "turn_id": "t0"}});
            let prior_user = json!({
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": delivery_line(offer.delivery)}]
                }
            });
            let prior_abort = json!({"type": "event_msg", "payload": {"type": "turn_aborted"}});
            transcript.push_str(&format!(
                "{prior_start}
{prior_user}
{prior_abort}
"
            ));
        }
        if ending != "steer_quota" {
            transcript.push_str(&format!(
                "{started}
"
            ));
        }
        transcript.push_str(&format!(
            "{user}
{user_item}
{token_count}
{refusal}
"
        ));
        if ending == "retry" {
            let retry_start =
                json!({"type": "event_msg", "payload": {"type": "task_started", "turn_id": "t2"}});
            let retry_user = json!({
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": delivery_line(offer.delivery)}]
                }
            });
            let retry_ans = json!({
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "handled"}]
                }
            });
            transcript.push_str(&format!(
                "{retry_start}
{retry_user}
{retry_ans}
"
            ));
        } else if ending == "trailing" {
            transcript.push_str(
                r#"{"type":"event_msg","payload":{"type":"task_started","turn_id":"t2"}}"#,
            );
            transcript.push('\n');
        } else if ending == "torn" {
            transcript.push_str(r#"{"type":"event_msg""#);
        }
        std::fs::write(&path, transcript).unwrap();

        let exit = if ending == "lost" {
            ChildExit::Lost
        } else {
            ChildExit::Exited {
                code: Some(0),
                signal: None,
            }
        };
        node.finish(name, run, exit).unwrap();
        handoff.open(byte_id(42), 0).unwrap();
        let status = handoff
            .lookup_by(offer.binding, offer.delivery, true, |_| {
                Ok(Evidence::Nothing)
            })
            .unwrap();
        match expected {
            "retry" => assert_eq!(status, Answer::NotSubmitted, "{ending}"),
            "accepted" => assert!(
                matches!(status, Answer::Accepted { .. }),
                "{ending}: {status:?}"
            ),
            _ => assert_eq!(status, Answer::Held, "{ending}"),
        }
    }
}

#[test]
fn agy_refusal_releases_only_the_unanswered_final_stdin_offer() {
    use crate::spawn::handoff::Path as Ingress;
    use serde_json::json;
    for ending in [
        "quota",
        "limit",
        "limit-gap",
        "limit-retry",
        "limit-answered",
        "limit-interrupted",
        "limit-foreign",
        "limit-unfinished",
        "limit-mismatch",
        "limit-no-input",
        "answered",
        "duplicate",
        "other",
        "foreign",
        "torn",
        "lost",
        "reply",
    ] {
        let f = fixture();
        let name = "quota-handoff";
        let node = node(&f, Path::new("/unused"));
        let first = committed(&node, &LaunchRequest::Run(agy_request(&f, name)));
        let handoff = Handoff::new(&node.launch.state_dir, name);
        handoff.open(first.run, 0).unwrap();
        let offer = offer_of(first.run);
        handoff.deliver(offer.clone()).unwrap();
        handoff.stopped(first.run, true).unwrap();
        let mut input = String::new();
        assert!(handoff
            .hand_off(first.run, Ingress::Stdin, |text| {
                input = text.to_owned();
                Ok(())
            })
            .unwrap());
        let mut steps = vec![json!({
            "step_index": 0, "source": "USER_EXPLICIT", "type": "USER_INPUT",
            "status": "DONE", "content": format!("<USER_REQUEST>\n{input}</USER_REQUEST>")
        })
        .to_string()];
        if ending == "duplicate" {
            steps.push(steps[0].clone());
        }
        if ending == "answered" {
            steps.push(
                json!({
                    "step_index": 1, "source": "MODEL", "type": "PLANNER_RESPONSE",
                    "status": "DONE", "input_tokens": 42, "content": "received"
                })
                .to_string(),
            );
        }

        let mut result = json!({"event": "result", "result": {
            "conversation_id": offer.conversation, "status": "ERROR",
            "error": "Individual quota reached. Please upgrade your subscription to increase your limits."
        }});
        if ending.starts_with("limit") {
            // A second stdin input can land just after a context hook
            // ended the previous turn. No planner saw the second input.
            let error = "zooid context limit: agy summarised this conversation";
            result["result"]["error"] = json!(error);
            result["result"]["finished_reason"] = json!("error");
            let refusal = |index: u64| {
                json!({
                    "step_index": index, "source": "SYSTEM_SDK", "type": "ERROR_MESSAGE",
                    "status": "DONE", "error": error
                })
            };
            steps[0] = json!({
                "step_index": 1, "source": "USER_EXPLICIT", "type": "USER_INPUT",
                "status": "DONE", "content": format!(
                    "<USER_REQUEST>\n{input}\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\ntime\n</ADDITIONAL_METADATA>"
                )
            }).to_string();
            steps.insert(0, refusal(0).to_string());
            let mut last = refusal(2);
            match ending {
                "limit-mismatch" => last["error"] = json!("zooid context limit: another error"),
                "limit-no-input" => steps[1] = agy_line(1, 1042),
                "limit-gap" => last["step_index"] = json!(3),
                "limit-foreign" => last["source"] = json!("MODEL"),
                "limit-unfinished" => last["status"] = json!("RUNNING"),
                "limit-interrupted" => result["result"]["finished_reason"] = json!("interrupted"),
                "limit-answered" => {
                    steps.push(agy_line(2, 1042));
                    last["step_index"] = json!(3);
                }
                _ => {}
            }
            steps.push(last.to_string());
            if ending == "limit-retry" {
                steps.push(agy_line(3, 1042));
            }
        }
        agy_transcript(&agy_home_of(&f, name), &offer.conversation, &steps, "");
        match ending {
            "foreign" => result["result"]["conversation_id"] = json!("another-session"),
            "other" => result["result"]["error"] = json!("service unavailable"),
            "reply" => result["result"]["response"] = json!("received"),
            _ => {}
        }
        let tail = if ending == "torn" { "{" } else { "" };
        std::fs::write(&first.report, format!("{result}\n{tail}")).unwrap();
        let exit = if ending == "lost" {
            ChildExit::Lost
        } else {
            ChildExit::Exited {
                code: Some(3),
                signal: None,
            }
        };
        node.finish(name, first.run, exit).unwrap();
        handoff.open(byte_id(42), 0).unwrap();
        // The successor can use a different provider with no agy transcript.
        let verdict = handoff
            .lookup(offer.binding, offer.delivery, true, |_| Ok(String::new()))
            .unwrap();
        let expected = if matches!(ending, "quota" | "limit") {
            Answer::NotSubmitted
        } else {
            Answer::Held
        };
        assert_eq!(verdict, expected, "{ending}");
    }
}
