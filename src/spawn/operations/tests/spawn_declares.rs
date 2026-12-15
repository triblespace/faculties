//! Spawning is declaring (JP, 29 and 30 Nov): `zooid spawn` records where
//! the zooid lives and starts nothing, here included; `zooid realise` starts
//! a context for a zooid placed on this host; `zooid despawn` puts it at
//! rest, whoever says it.
use super::*;
use crate::spawn::{
    DeclareWish, Place, PlaceWish, RealiseRequest, Realised, Refusal, SpawnRequest, Spawned,
};

fn wish(brief: Option<&str>, name: Option<&str>, place: PlaceWish) -> SpawnRequest {
    SpawnRequest {
        brief: brief.map(str::to_owned),
        name: name.map(str::to_owned),
        place,
        declare: DeclareWish::default(),
        spawner: "agent-cc".to_owned(),
        occurrence: None,
    }
}

/// A spawn of the zooid named `name`. With a brief and no zooid of that name
/// here, it is first seeded as a zooid given that name before names came
/// only from briefs, as the colony's named zooids are.
fn spawned(f: &Fixture, brief: Option<&str>, name: &str, place: PlaceWish) -> Spawned {
    if let Some(brief) = brief {
        f.existing_named(brief, name);
    }
    f.spawn.spawn(&wish(brief, Some(name), place)).unwrap()
}

fn realising(f: &Fixture, name: &str) -> RealiseRequest {
    RealiseRequest {
        name: name.to_owned(),
        workdir: Some(f.directory.path().join("lane")),
        effort: None,
        provider: None,
        cover: CoverWish::default(),
        resident: false,
        spawner: None,
        declaration: None,
        first_only: false,
        occurrence: None,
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

fn units(f: &Fixture) -> usize {
    f.launcher.started.lock().unwrap().len()
}

/// Its one standing declaration.
fn head(f: &Fixture, name: &str) -> crate::spawn::Declaration {
    let view = f.spawn.show(name).unwrap();
    let [head] = view.declared.heads.as_slice() else {
        panic!("{:?}", view.declared);
    };
    head.clone()
}

/// The facts a declaration's identity is made of, and nothing signed or
/// timed: what two ways of saying the same placement must agree on.
fn placement(head: &crate::spawn::Declaration) -> (Vec<Id>, Vec<HostKey>, Vec<Id>, Vec<Id>) {
    (
        head.zooid.clone(),
        head.host.clone(),
        head.place.clone(),
        head.model_spec.clone(),
    )
}

#[test]
fn spawning_here_declares_and_starts_nothing() {
    let f = fixture();
    let here = f.spawn.local_host().unwrap();
    let said = spawned(&f, Some("Declared task."), "decl-here", PlaceWish::Here);
    assert!(!said.declaring.already);
    assert_eq!(units(&f), 0, "a spawn started a unit");
    assert!(f.launcher.waiters.lock().unwrap().is_empty());
    let view = f.spawn.show("decl-here").unwrap();
    assert!(view.runs.is_empty());
    let standing = head(&f, "decl-here");
    assert_eq!(standing.id, said.declaration());
    assert_eq!(standing.single_place().unwrap(), Place::Host(here));
    // Spawning it again the same way writes nothing.
    let again = spawned(&f, None, "decl-here", PlaceWish::Here);
    assert!(again.declaring.already);
    assert_eq!(units(&f), 0);
}

#[test]
fn here_is_the_same_placement_as_this_hosts_key() {
    let f = fixture();
    let key = f.spawn.local_host().unwrap();
    let by_default = spawned(
        &f,
        Some("Placed by default."),
        "decl-default",
        PlaceWish::Here,
    );
    let by_key = spawned(
        &f,
        Some("Placed by key."),
        "decl-key",
        PlaceWish::At(Place::Host(key)),
    );
    let (default_head, key_head) = (head(&f, "decl-default"), head(&f, "decl-key"));
    let (mut a, mut b) = (placement(&default_head), placement(&key_head));
    assert_ne!(a.0, b.0, "two zooids");
    (a.0, b.0) = (vec![], vec![]);
    assert_eq!(a, b);
    assert_eq!(key_head.host_label, default_head.host_label);
    // And for one zooid: naming the key after --here declares nothing new.
    let same = spawned(&f, None, "decl-default", PlaceWish::At(Place::Host(key)));
    assert!(same.declaring.already);
    assert_eq!(same.declaring.declaration, by_default.declaring.declaration);
    // Both are realised by the one entry point, and nothing else.
    started(f.spawn.realise(&realising(&f, "decl-default")).unwrap());
    // The fake systemd has one state for every unit.
    *f.launcher.state.lock().unwrap() = "inactive".to_owned();
    started(f.spawn.realise(&realising(&f, "decl-key")).unwrap());
    assert_eq!(units(&f), 2);
    let _ = by_key;
}

#[test]
fn realising_starts_one_context_for_a_zooid_placed_here_and_none_otherwise() {
    let f = fixture();
    spawned(&f, Some("Lives here."), "decl-real", PlaceWish::Here);
    let launched = started(f.spawn.realise(&realising(&f, "decl-real")).unwrap());
    assert_eq!(units(&f), 1);
    let standing = head(&f, "decl-real");
    assert_eq!(launched.realises, Some(standing.id));
    assert!(launched.declaring.is_none(), "realising declares nothing");
    let view = f.spawn.show("decl-real").unwrap();
    assert_eq!(view.runs[0].realises, vec![standing.id]);
    // While it runs, a second realisation starts nothing.
    assert!(matches!(
        refused(f.spawn.realise(&realising(&f, "decl-real")).unwrap()),
        Refusal::AlreadyRunning { .. }
    ));
    assert_eq!(units(&f), 1);
    // The fake systemd has one state for every unit.
    *f.launcher.state.lock().unwrap() = "inactive".to_owned();

    // Placed elsewhere, on any host, at rest, or bound to a model: nothing.
    let far = Inline::new([42; 32]);
    spawned(
        &f,
        Some("Lives far."),
        "decl-far",
        PlaceWish::At(Place::Host(far)),
    );
    spawned(
        &f,
        Some("Lives open."),
        "decl-open",
        PlaceWish::At(Place::AnyHost),
    );
    spawned(&f, Some("Rests."), "decl-rests", PlaceWish::Here);
    f.spawn
        .despawn(&crate::spawn::DespawnRequest {
            name: "decl-rests".to_owned(),
            persona: "agent-cc".to_owned(),
            report: None,
            reason: None,
        })
        .unwrap();
    f.existing_named("Bound.", "decl-bound");
    let mut bound = wish(Some("Bound."), Some("decl-bound"), PlaceWish::Here);
    bound.declare.model_spec = Some(Id::new([7; 16]).unwrap());
    f.spawn.spawn(&bound).unwrap();
    for name in ["decl-far", "decl-open"] {
        let refusal = refused(f.spawn.realise(&realising(&f, name)).unwrap());
        assert!(
            matches!(refusal, Refusal::NotPlacedHere(_)),
            "{name}: {refusal:?}"
        );
    }
    assert!(matches!(
        refused(f.spawn.realise(&realising(&f, "decl-rests")).unwrap()),
        Refusal::AtRest { despawn: true }
    ));
    assert_eq!(
        refused(f.spawn.realise(&realising(&f, "decl-bound")).unwrap()),
        Refusal::BindsModel(Id::new([7; 16]).unwrap())
    );
    assert_eq!(units(&f), 1, "only the zooid placed here started");
}

#[test]
fn a_node_can_ask_for_exactly_the_declaration_it_saw_and_a_first_context_only() {
    let f = fixture();
    let first = spawned(&f, Some("Node task."), "decl-node", PlaceWish::Here);
    // A successor the node has not seen: the old observation starts nothing.
    let moved = spawned(&f, None, "decl-node", PlaceWish::At(Place::AnyHost));
    let mut request = realising(&f, "decl-node");
    request.declaration = Some(first.declaration());
    assert_eq!(
        refused(f.spawn.realise(&request).unwrap()),
        Refusal::Changed {
            expected: first.declaration(),
            standing: vec![moved.declaration()],
        }
    );
    // Placed here again, realised once; after it ends, a first-only call
    // starts nothing more.
    let back = spawned(&f, None, "decl-node", PlaceWish::Here);
    request.declaration = Some(back.declaration());
    request.first_only = true;
    let launched = started(f.spawn.realise(&request).unwrap());
    *f.launcher.state.lock().unwrap() = "inactive".to_owned();
    assert_eq!(
        refused(f.spawn.realise(&request).unwrap()),
        Refusal::AlreadyRealised { run: launched.run }
    );
    assert_eq!(units(&f), 1);
}

#[test]
fn spawning_a_running_zooid_leaves_its_context_alone() {
    let f = fixture();
    spawned(&f, Some("Running task."), "decl-running", PlaceWish::Here);
    let launched = started(f.spawn.realise(&realising(&f, "decl-running")).unwrap());
    let state = f.launcher.state.lock().unwrap().clone();
    let elsewhere = spawned(&f, None, "decl-running", PlaceWish::At(Place::AnyHost));
    assert!(!elsewhere.declaring.already);
    assert_eq!(
        elsewhere.declaring.follows,
        vec![launched.realises.unwrap()]
    );
    let mut bound = wish(
        Some("Running task, revised."),
        Some("decl-running"),
        PlaceWish::Here,
    );
    bound.declare.model_spec = Some(Id::new([9; 16]).unwrap());
    let rebriefed = f.spawn.spawn(&bound).unwrap();
    assert!(rebriefed.briefing.is_some());
    assert_eq!(units(&f), 1, "nothing started or restarted");
    assert_eq!(
        *f.launcher.state.lock().unwrap(),
        state,
        "its unit untouched"
    );
    let view = f.spawn.show("decl-running").unwrap();
    assert_eq!(view.runs.len(), 1);
    assert!(!view.runs[0].ended());
    assert_eq!(
        view.runs[0].brief,
        vec![crate::spawn::text_handle("Running task.")]
    );
}

#[test]
fn spawning_with_another_brief_records_it_and_the_next_realisation_starts_from_it() {
    let f = fixture();
    spawned(&f, Some("First brief."), "decl-brief", PlaceWish::Here);
    let first = started(f.spawn.realise(&realising(&f, "decl-brief")).unwrap());
    *f.launcher.state.lock().unwrap() = "inactive".to_owned();
    f.settle("decl-brief", &first).unwrap();
    let said = spawned(&f, Some("Second brief."), "decl-brief", PlaceWish::Here);
    let briefing = said.briefing.expect("a brief revision was recorded");
    assert!(!briefing.already);
    assert!(said.declaring.already, "the place did not change");
    // Realised again with no flags: its latest run's workdir and provider.
    let mut bare = realising(&f, "decl-brief");
    bare.workdir = None;
    let second = started(f.spawn.realise(&bare).unwrap());
    assert_eq!(second.brief, crate::spawn::text_handle("Second brief."));
    assert_eq!(second.spawn, first.spawn, "still the same zooid");
    let view = f.spawn.show("decl-brief").unwrap();
    assert_eq!(view.runs[1].workdir, view.runs[0].workdir);
    assert_eq!(view.runs[1].provider, vec!["claude".to_owned()]);
    assert_eq!(view.runs[1].spawner, view.runs[0].spawner);
}

/// A name addresses a zooid that exists; a new zooid's name comes from its
/// brief (decided 14 Dec 2026: "A name is a powerful thing that can carry a lot
/// of implicit baggage and expectations").
#[test]
fn a_spawn_by_a_name_no_zooid_holds_is_refused_and_writes_nothing() {
    let f = fixture();
    let brief = "A task that wanted a name of its own.";
    for (with_brief, name) in [(Some(brief), "decl-chosen"), (None, "decl-unknown")] {
        let error = format!(
            "{:#}",
            f.spawn
                .spawn(&wish(with_brief, Some(name), PlaceWish::Here))
                .unwrap_err()
        );
        assert!(
            error.contains(&format!("no zooid is named {name}")),
            "{error}"
        );
        assert!(error.contains("from its brief"), "{error}");
    }
    assert!(f.spawn.list().unwrap().is_empty(), "nothing was written");
    assert!(f.spawn.show("decl-chosen").is_err());
    // Without a name, the brief names it: its hash as two proquints.
    let said = f
        .spawn
        .spawn(&wish(Some(brief), None, PlaceWish::Here))
        .unwrap();
    let hashed = crate::spawn::name_for(crate::spawn::text_handle(brief));
    assert!(said.name.ends_with(&hashed), "{} for {hashed}", said.name);
    assert_eq!(f.spawn.list().unwrap().len(), 1);
    assert_eq!(units(&f), 0);
}

/// Someone already here by their persona (a window with an active Relations
/// persona) becomes a zooid under that same name: addressing someone who is
/// here, not naming someone new. A retired persona, a label that is not a
/// zooid name, and a persona with no brief are refused, and write nothing.
#[test]
fn an_active_persona_becomes_a_zooid_under_its_own_name() {
    let f = fixture();
    let person = add_person(&f, "window-test");
    let said = f
        .spawn
        .spawn(&wish(
            Some("A window, now a zooid."),
            Some("window-test"),
            PlaceWish::Here,
        ))
        .unwrap();
    assert_eq!(said.name, "window-test");
    let view = f.spawn.show("window-test").unwrap();
    assert_eq!(view.id, said.zooid);
    assert_eq!(
        view.brief,
        crate::spawn::text_handle("A window, now a zooid.")
    );
    // Its context runs as the persona that was already here.
    let launched = started(f.spawn.realise(&realising(&f, "window-test")).unwrap());
    assert_eq!(launched.name, "window-test");
    let state = f.persona("window-test").unwrap();
    assert_eq!(state.person, person, "the same persona, not a new one");
    assert!(!state.retired);

    // Refused, writing nothing: no brief, a retired persona, a label unfit
    // for a zooid name.
    add_person(&f, "briefless-test");
    let error = format!(
        "{:#}",
        f.spawn
            .spawn(&wish(None, Some("briefless-test"), PlaceWish::Here))
            .unwrap_err()
    );
    assert!(error.contains("--brief"), "{error}");
    add_person(&f, "rested-test");
    Relations::with_storage(f.storage.clone())
        .retire("rested-test")
        .unwrap();
    let error = format!(
        "{:#}",
        f.spawn
            .spawn(&wish(
                Some("A rested one."),
                Some("rested-test"),
                PlaceWish::Here
            ))
            .unwrap_err()
    );
    assert!(error.contains("no zooid is named rested-test"), "{error}");
    add_person(&f, "Window Test");
    let error = format!(
        "{:#}",
        f.spawn
            .spawn(&wish(
                Some("Spaced out."),
                Some("Window Test"),
                PlaceWish::Here
            ))
            .unwrap_err()
    );
    assert!(error.contains("not a zooid name"), "{error}");
    assert_eq!(f.spawn.list().unwrap().len(), 1, "only the window's zooid");
}

/// What the morning launcher does every day: spawn an existing named zooid by
/// its name with its brief file. The same brief declares it again; a changed
/// one is recorded as a step in its lineage, and the next context starts from
/// it, as the same zooid.
#[test]
fn an_existing_named_zooid_is_declared_again_and_rebriefed_by_its_name() {
    let f = fixture();
    f.existing_named("Morning digest, first edition.", "decl-morning");
    let zooid = f.spawn.show("decl-morning").unwrap().id;
    let first = f
        .spawn
        .spawn(&wish(
            Some("Morning digest, first edition."),
            Some("decl-morning"),
            PlaceWish::Here,
        ))
        .unwrap();
    assert_eq!((first.zooid, first.name.as_str()), (zooid, "decl-morning"));
    assert!(first.briefing.is_none(), "the same brief records nothing");
    assert!(!first.declaring.already);
    let launched = started(f.spawn.realise(&realising(&f, "decl-morning")).unwrap());
    *f.launcher.state.lock().unwrap() = "inactive".to_owned();
    f.settle("decl-morning", &launched).unwrap();
    let second = f
        .spawn
        .spawn(&wish(
            Some("Morning digest, second edition."),
            Some("decl-morning"),
            PlaceWish::Here,
        ))
        .unwrap();
    assert_eq!(second.zooid, zooid);
    assert!(second.briefing.is_some(), "a brief revision was recorded");
    assert!(second.declaring.already, "the place did not change");
    let mut bare = realising(&f, "decl-morning");
    bare.workdir = None;
    let next = started(f.spawn.realise(&bare).unwrap());
    assert_eq!(next.spawn, launched.spawn, "still the same zooid");
    assert_eq!(
        next.brief,
        crate::spawn::text_handle("Morning digest, second edition.")
    );
    // Re-declared without a brief, after rest, it keeps its brief now.
    *f.launcher.state.lock().unwrap() = "inactive".to_owned();
    f.settle("decl-morning", &next).unwrap();
    f.spawn
        .despawn(&crate::spawn::DespawnRequest {
            name: "decl-morning".to_owned(),
            persona: "agent-cc".to_owned(),
            report: None,
            reason: None,
        })
        .unwrap();
    let back = spawned(&f, None, "decl-morning", PlaceWish::Here);
    assert!(!back.declaring.already);
    assert!(back.briefing.is_none());
    assert_eq!(f.spawn.list().unwrap().len(), 1, "one zooid throughout");
}

#[test]
fn a_spawn_needs_a_brief_unless_it_names_an_existing_zooid() {
    let f = fixture();
    let error = f
        .spawn
        .spawn(&wish(None, None, PlaceWish::Here))
        .unwrap_err()
        .to_string();
    assert!(error.contains("--brief"), "{error}");
    let error = f
        .spawn
        .spawn(&wish(None, Some("decl-new"), PlaceWish::Here))
        .unwrap_err()
        .to_string();
    assert!(error.contains("new zooid"), "{error}");
    let error = f
        .spawn
        .spawn(&wish(
            Some("Rest."),
            Some("decl-rest"),
            PlaceWish::At(Place::Rest),
        ))
        .unwrap_err()
        .to_string();
    assert!(error.contains("zooid despawn"), "{error}");
    // A zooid that never ran needs a workdir to be realised.
    spawned(&f, Some("No workdir."), "decl-nowhere", PlaceWish::Here);
    let mut bare = realising(&f, "decl-nowhere");
    bare.workdir = None;
    let error = f.spawn.realise(&bare).unwrap_err().to_string();
    assert!(error.contains("--workdir"), "{error}");
    assert_eq!(units(&f), 0);
}

#[test]
fn anyone_else_despawning_puts_it_at_rest_without_a_report() {
    let f = fixture();
    spawned(&f, Some("Other's task."), "decl-other", PlaceWish::Here);
    started(f.spawn.realise(&realising(&f, "decl-other")).unwrap());
    add_person(&f, "agent-sol");
    let despawn = |report: Option<&str>, reason: Option<&str>| {
        f.spawn.despawn(&crate::spawn::DespawnRequest {
            name: "decl-other".to_owned(),
            persona: "agent-sol".to_owned(),
            report: report.map(str::to_owned),
            reason: reason.map(str::to_owned),
        })
    };
    let error = despawn(Some("I did it."), None).unwrap_err().to_string();
    assert!(error.contains("--why"), "{error}");
    let rested = despawn(None, Some("the box is needed")).unwrap();
    assert!(!rested.despawn && !rested.already);
    let standing = head(&f, "decl-other");
    assert_eq!(standing.single_place().unwrap(), Place::Rest);
    assert!(!standing.despawn);
    assert_eq!(standing.reason, vec!["the box is needed".to_owned()]);
    assert!(despawn(None, None).unwrap().already);
}

#[test]
fn a_next_context_declares_nothing_and_realises_the_declaration_that_places_it_here() {
    let f = fixture();
    let said = spawned(&f, Some("Next context task."), "decl-next", PlaceWish::Here);
    let launched = f
        .spawn
        .run(&named(&f, "Next context task.", "decl-next", false))
        .unwrap();
    assert!(launched.declaring.is_none());
    assert_eq!(launched.realises, Some(said.declaration()));
    assert_eq!(
        head(&f, "decl-next").id,
        said.declaration(),
        "nothing new declared"
    );
}

#[test]
fn the_launch_checks_the_realised_declaration_again_under_the_zooid_lock() {
    let f = fixture();
    let first = spawned(&f, Some("Raced task."), "decl-raced", PlaceWish::Here);
    // A move lands between a realiser's first look and its launch.
    spawned(&f, None, "decl-raced", PlaceWish::At(Place::AnyHost));
    let mut request = named(&f, "Raced task.", "decl-raced", false);
    request.zooid.realising = Some(first.declaration());
    let error = f.spawn.run(&request).unwrap_err();
    let refused = error
        .downcast_ref::<crate::spawn::declaration::Refused>()
        .unwrap_or_else(|| panic!("{error:#}"));
    assert!(
        matches!(refused.0, Refusal::Changed { .. }),
        "{:?}",
        refused.0
    );
    // Placed here again and realised once: a first-only launch of the same
    // declaration starts nothing more.
    let back = spawned(&f, None, "decl-raced", PlaceWish::Here);
    request.zooid.realising = Some(back.declaration());
    request.zooid.first_only = true;
    let launched = f.spawn.run(&request).unwrap();
    assert_eq!(launched.realises, Some(back.declaration()));
    *f.launcher.state.lock().unwrap() = "inactive".to_owned();
    f.settle("decl-raced", &launched).unwrap();
    let error = f.spawn.run(&request).unwrap_err();
    let refused = error
        .downcast_ref::<crate::spawn::declaration::Refused>()
        .unwrap_or_else(|| panic!("{error:#}"));
    assert_eq!(refused.0, Refusal::AlreadyRealised { run: launched.run });
    assert_eq!(units(&f), 1);
}

#[test]
fn a_context_ended_by_a_despawn_is_not_resumed_and_one_only_interrupted_is() {
    let f = fixture();
    for (name, rest) in [("decl-agy-bye", true), ("decl-agy-cut", false)] {
        spawned(
            &f,
            Some(&format!("Agy task {name}.")),
            name,
            PlaceWish::Here,
        );
        let mut request = realising(&f, name);
        request.provider = Some(Provider::Agy);
        let first = started(f.spawn.realise(&request).unwrap());
        agy_ran(
            &agy_home_of(&f, name),
            &first.report,
            "c-1",
            &[50_000, 120_000],
        );
        if rest {
            f.spawn
                .despawn(&crate::spawn::DespawnRequest {
                    name: name.to_owned(),
                    persona: name.to_owned(),
                    report: None,
                    reason: None,
                })
                .unwrap();
        }
        set_unit(&f, "inactive");
        settle_as(&f, &first, clean()).unwrap();
        spawned(&f, None, name, PlaceWish::Here);
        let mut bare = realising(&f, name);
        bare.workdir = None;
        let second = started(f.spawn.realise(&bare).unwrap());
        assert_eq!(
            second.provider,
            Provider::Agy,
            "{name}: its latest run's provider"
        );
        if rest {
            assert_eq!(second.agy_resume.conversation, None, "{name}");
            assert!(
                second.agy_resume.reason.contains("put at rest"),
                "{name}: {}",
                second.agy_resume.reason
            );
        } else {
            assert_eq!(
                second.agy_resume.conversation.as_deref(),
                Some("c-1"),
                "{name}"
            );
        }
        set_unit(&f, "inactive");
    }
}

#[test]
fn changing_the_declared_provider_keeps_only_the_cover_share() {
    let f = fixture();
    f.existing_named("Change providers.", "decl-switch");
    let mut request = wish(
        Some("Change providers."),
        Some("decl-switch"),
        PlaceWish::Here,
    );
    request.declare.launch.provider = Some(Provider::Claude);
    request.declare.cover = CoverWish {
        percent: Some(75.0),
        window: Some(1_000_000),
    };
    f.spawn.spawn(&request).unwrap();
    let mut realise = realising(&f, "decl-switch");
    realise.provider = Some(Provider::Agy);
    let cover = started(f.spawn.realise(&realise).unwrap()).cover.unwrap();
    assert_eq!(cover.percent, 75.0);
    assert_eq!(cover.window, Some(f.spawn.launch.agy_window));
    assert_ne!(cover.window_source, "--window");
}

#[test]
fn declaration_cover_and_window_drive_first_realise_and_deduplicate_cleanly() {
    let f = fixture();
    let wish = CoverWish {
        percent: Some(75.0),
        window: Some(1_000_000),
    };
    f.existing_named(
        "Standing resident with declared 75% cover on 1M window.",
        "decl-cover-first",
    );
    let declared = f
        .spawn
        .spawn(&SpawnRequest {
            brief: Some("Standing resident with declared 75% cover on 1M window.".to_owned()),
            name: Some("decl-cover-first".to_owned()),
            place: PlaceWish::Here,
            declare: DeclareWish {
                cover: wish,
                ..Default::default()
            },
            spawner: "agent-cc".to_owned(),
            occurrence: None,
        })
        .unwrap();
    assert!(!declared.declaring.already);
    // Re-declaring the exact same cover & window writes nothing.
    let again = f
        .spawn
        .spawn(&SpawnRequest {
            brief: None,
            name: Some("decl-cover-first".to_owned()),
            place: PlaceWish::Here,
            declare: DeclareWish {
                cover: wish,
                ..Default::default()
            },
            spawner: "agent-cc".to_owned(),
            occurrence: None,
        })
        .unwrap();
    assert!(again.declaring.already);
    assert_eq!(again.declaration(), declared.declaration());

    // Show prints the declared cover and window.
    let view = f.spawn.show("decl-cover-first").unwrap();
    let mut rendered = String::new();
    view.declared.show(&mut rendered);
    assert!(rendered.contains("asks cover: 75%"), "{rendered}");
    assert!(rendered.contains("asks window: 1000000"), "{rendered}");

    // A node-style realise (CoverWish::default(), zero prior runs) sizes Run 1
    // from the declaration's cover and window.
    let request = realising(&f, "decl-cover-first");
    assert_eq!(request.cover, CoverWish::default());
    let launched = started(f.spawn.realise(&request).unwrap());
    let cover = launched
        .cover
        .as_ref()
        .expect("declared cover must size run 1");
    assert_eq!(cover.percent, 75.0);
    assert_eq!(cover.window, Some(1_000_000));
    assert_eq!(cover.window_source, "--window");
    let run_view = newest_run(&f.spawn, &launched);
    assert_eq!(run_view.cover_percent, [75.0]);
    assert_eq!(run_view.window, [1_000_000]);
    assert_eq!(run_view.window_source, ["--window"]);

    // An explicit realise --cover overrides the declaration's cover.
    set_unit(&f, "inactive");
    settle_as(&f, &launched, clean()).unwrap();
    let mut overridden = realising(&f, "decl-cover-first");
    overridden.cover = CoverWish {
        percent: Some(50.0),
        window: Some(200_000),
    };
    let second = started(f.spawn.realise(&overridden).unwrap());
    let cover2 = second.cover.as_ref().expect("explicit cover overrides");
    assert_eq!(cover2.percent, 50.0);
    assert_eq!(cover2.window, Some(200_000));

    // Invalid declaration covers and Rest+cover are refused before writing.
    for bad in [
        CoverWish {
            percent: None,
            window: Some(1_000_000),
        },
        CoverWish {
            percent: Some(75.0),
            window: Some(0),
        },
        CoverWish {
            percent: Some(0.0),
            window: None,
        },
    ] {
        assert!(
            f.spawn
                .spawn(&SpawnRequest {
                    brief: None,
                    name: Some("decl-cover-first".to_owned()),
                    place: PlaceWish::Here,
                    declare: DeclareWish {
                        cover: bad,
                        ..Default::default()
                    },
                    spawner: "agent-cc".to_owned(),
                    occurrence: None,
                })
                .is_err(),
            "{bad:?}"
        );
    }
    assert!(f
        .spawn
        .spawn(&SpawnRequest {
            brief: None,
            name: Some("decl-cover-first".to_owned()),
            place: PlaceWish::At(Place::Rest),
            declare: DeclareWish {
                cover: wish,
                ..Default::default()
            },
            spawner: "agent-cc".to_owned(),
            occurrence: None,
        })
        .is_err());
}
