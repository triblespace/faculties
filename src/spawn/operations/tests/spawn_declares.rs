//! Spawning is declaring (JP, 29 Nov): `zooid spawn` records where the
//! zooid lives and starts its context only when it lives here and none
//! runs; `zooid despawn` puts it at rest, whoever says it.
use super::*;
use crate::spawn::{DeclareWish, Place, PlaceWish, SpawnRequest, Spawned};

fn wish(f: &Fixture, brief: Option<&str>, name: Option<&str>, place: PlaceWish) -> SpawnRequest {
    let here = matches!(place, PlaceWish::Here);
    SpawnRequest {
        brief: brief.map(str::to_owned),
        name: name.map(str::to_owned),
        place,
        declare: DeclareWish::default(),
        workdir: here.then(|| f.directory.path().join("lane")),
        effort: None,
        provider: None,
        cover: CoverWish::default(),
        resident: false,
        spawner: "agent-cc".to_owned(),
    }
}

fn started(spawned: Spawned) -> (Option<crate::spawn::Briefing>, Launched) {
    match spawned {
        Spawned::Started { briefing, launched } => (briefing, *launched),
        declared => panic!("nothing started: {declared:?}"),
    }
}

fn declared(spawned: Spawned) -> (crate::spawn::Declaring, String) {
    match spawned {
        Spawned::Declared { declaring, why, .. } => (declaring, why),
        Spawned::Started { launched, .. } => panic!("{} started", launched.name),
    }
}

/// Its one standing declaration.
fn head(f: &Fixture, name: &str) -> crate::spawn::Declaration {
    let view = f.spawn.show(name).unwrap();
    let [head] = view.declared.heads.as_slice() else {
        panic!("{:?}", view.declared);
    };
    head.clone()
}

/// The zooid at rest by its spawner, and its run settled, so a later spawn
/// starts a context again.
fn rest(f: &Fixture, name: &str, launched: &Launched) {
    f.spawn
        .despawn(&crate::spawn::DespawnRequest {
            name: name.to_owned(),
            persona: "agent-cc".to_owned(),
            report: None,
            reason: None,
        })
        .unwrap();
    *f.launcher.state.lock().unwrap() = "inactive".to_owned();
    f.settle(name, launched).unwrap();
}

#[test]
fn spawning_here_declares_it_and_the_run_realises_that_declaration() {
    let f = fixture();
    let here = f.spawn.local_host().unwrap();
    let (_, launched) = started(
        f.spawn
            .spawn(&wish(
                &f,
                Some("Declared task."),
                Some("decl-here"),
                PlaceWish::Here,
            ))
            .unwrap(),
    );
    let declaring = launched.declaring.clone().expect("the launch declared");
    assert!(!declaring.already);
    assert_eq!(launched.realises, Some(declaring.declaration));
    let standing = head(&f, "decl-here");
    assert_eq!(standing.id, declaring.declaration);
    assert_eq!(standing.single_place().unwrap(), Place::Host(here));
    let view = f.spawn.show("decl-here").unwrap();
    assert_eq!(
        view.runs.last().unwrap().realises,
        vec![declaring.declaration]
    );

    // At rest, then spawned again by name alone: no brief and no workdir
    // needed, its latest run's are used, and it lives here again.
    rest(&f, "decl-here", &launched);
    assert_eq!(head(&f, "decl-here").single_place().unwrap(), Place::Rest);
    let mut again = wish(&f, None, Some("decl-here"), PlaceWish::Here);
    again.workdir = None;
    let (briefing, second) = started(f.spawn.spawn(&again).unwrap());
    assert!(briefing.is_none());
    assert_eq!(f.launcher.started.lock().unwrap().len(), 2);
    let standing = head(&f, "decl-here");
    assert_eq!(standing.single_place().unwrap(), Place::Host(here));
    assert_eq!(second.realises, Some(standing.id));
    let view = f.spawn.show("decl-here").unwrap();
    assert_eq!(view.runs.len(), 2);
    assert_eq!(view.runs[1].workdir, view.runs[0].workdir);
    assert_eq!(view.runs[1].provider, vec!["claude".to_owned()]);
}

#[test]
fn spawning_elsewhere_declares_it_and_starts_nothing() {
    let f = fixture();
    let (declaring, why) = declared(
        f.spawn
            .spawn(&wish(
                &f,
                Some("Open task."),
                Some("decl-open"),
                PlaceWish::At(Place::AnyHost),
            ))
            .unwrap(),
    );
    assert!(why.contains("no context starts"), "{why}");
    assert!(f.launcher.started.lock().unwrap().is_empty());
    let view = f.spawn.show("decl-open").unwrap();
    assert!(view.runs.is_empty());
    assert_eq!(
        head(&f, "decl-open").single_place().unwrap(),
        Place::AnyHost
    );

    // Moving it is spawning it again with another place: no brief needed.
    let far = Inline::new([42; 32]);
    let (moved, _) = declared(
        f.spawn
            .spawn(&wish(
                &f,
                None,
                Some("decl-open"),
                PlaceWish::At(Place::Host(far)),
            ))
            .unwrap(),
    );
    assert_eq!(moved.follows, vec![declaring.declaration]);
    assert_eq!(
        head(&f, "decl-open").single_place().unwrap(),
        Place::Host(far)
    );

    // Shaping a context here is refused for a zooid that lives elsewhere,
    // and nothing is written.
    let mut shaped = wish(&f, None, Some("decl-open"), PlaceWish::At(Place::AnyHost));
    shaped.workdir = Some(f.directory.path().join("lane"));
    shaped.provider = Some(Provider::Codex);
    let error = f.spawn.spawn(&shaped).unwrap_err().to_string();
    assert!(error.contains("--workdir, --provider"), "{error}");
    assert_eq!(head(&f, "decl-open").id, moved.declaration);
    assert!(f.launcher.started.lock().unwrap().is_empty());
}

#[test]
fn spawning_a_running_zooid_declares_and_starts_nothing() {
    let f = fixture();
    let (_, launched) = started(
        f.spawn
            .spawn(&wish(
                &f,
                Some("Running task."),
                Some("decl-running"),
                PlaceWish::Here,
            ))
            .unwrap(),
    );
    let mut bound = wish(&f, None, Some("decl-running"), PlaceWish::Here);
    bound.declare.model_spec = Some(Id::new([7; 16]).unwrap());
    let (declaring, why) = declared(f.spawn.spawn(&bound).unwrap());
    assert!(why.contains("runs here"), "{why}");
    assert_eq!(declaring.follows, vec![launched.realises.unwrap()]);
    assert_eq!(
        head(&f, "decl-running").model_spec,
        vec![Id::new([7; 16]).unwrap()]
    );
    assert_eq!(f.launcher.started.lock().unwrap().len(), 1);
}

#[test]
fn spawning_with_another_brief_records_it_in_the_lineage_first() {
    let f = fixture();
    let (_, first) = started(
        f.spawn
            .spawn(&wish(
                &f,
                Some("First brief."),
                Some("decl-brief"),
                PlaceWish::Here,
            ))
            .unwrap(),
    );
    rest(&f, "decl-brief", &first);
    let (briefing, second) = started(
        f.spawn
            .spawn(&wish(
                &f,
                Some("Second brief."),
                Some("decl-brief"),
                PlaceWish::Here,
            ))
            .unwrap(),
    );
    let briefing = briefing.expect("a brief revision was recorded");
    assert!(!briefing.already);
    assert_eq!(second.brief, crate::spawn::text_handle("Second brief."));
    let view = f.spawn.show("decl-brief").unwrap();
    assert_eq!(
        view.briefed.current,
        crate::spawn::text_handle("Second brief.")
    );
    assert_eq!(view.id, first.spawn, "still the same zooid");
}

#[test]
fn a_spawn_needs_a_brief_unless_it_names_an_existing_zooid() {
    let f = fixture();
    let error = f
        .spawn
        .spawn(&wish(&f, None, None, PlaceWish::Here))
        .unwrap_err()
        .to_string();
    assert!(error.contains("--brief"), "{error}");
    let error = f
        .spawn
        .spawn(&wish(&f, None, Some("decl-new"), PlaceWish::Here))
        .unwrap_err()
        .to_string();
    assert!(error.contains("new zooid"), "{error}");
    let error = f
        .spawn
        .spawn(&wish(
            &f,
            Some("Rest."),
            Some("decl-rest"),
            PlaceWish::At(Place::Rest),
        ))
        .unwrap_err()
        .to_string();
    assert!(error.contains("zooid despawn"), "{error}");
    assert!(f.launcher.started.lock().unwrap().is_empty());
}

#[test]
fn anyone_else_despawning_puts_it_at_rest_without_a_report() {
    let f = fixture();
    started(
        f.spawn
            .spawn(&wish(
                &f,
                Some("Other's task."),
                Some("decl-other"),
                PlaceWish::Here,
            ))
            .unwrap(),
    );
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
    let again = despawn(None, None).unwrap();
    assert!(again.already);
}

#[test]
fn a_run_that_declares_nothing_realises_the_declaration_that_places_it_here() {
    let f = fixture();
    let (_, first) = started(
        f.spawn
            .spawn(&wish(
                &f,
                Some("Next context task."),
                Some("decl-next"),
                PlaceWish::Here,
            ))
            .unwrap(),
    );
    rest(&f, "decl-next", &first);
    let here = f
        .spawn
        .declare(&crate::spawn::DeclareRequest {
            name: "decl-next".to_owned(),
            place: PlaceWish::Here,
            model_spec: None,
            model_label: None,
            reason: None,
            persona: "agent-cc".to_owned(),
        })
        .unwrap();
    let launched = f
        .spawn
        .run(&named(&f, "Next context task.", "decl-next", false))
        .unwrap();
    assert!(launched.declaring.is_none());
    assert_eq!(launched.realises, Some(here.declaration));
    assert_eq!(
        head(&f, "decl-next").id,
        here.declaration,
        "it declared nothing new"
    );
}
