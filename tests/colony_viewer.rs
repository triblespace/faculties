//! A private fixture with named parents, unfinished work, an unread settlement,
//! an explicit request for JP and a roster member with no current evidence.
#![cfg(feature = "widgets")]

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use ed25519_dalek::SigningKey;
use egui::epaint::Shape;
use faculties::storage::CollectionRoutes;
use faculties::viewer::{compose_hosted, Host, HostAction, Target};
use faculties::widgets::storage::WorkspaceObservation;
use faculties::widgets::WidgetContext;
use faculties::{clock, goals, message, relations, schemas, spawn};
use hifitime::Epoch;
use triblespace::core::collection::lww_register::register_coordinates;
use triblespace::core::collection::observed_store::DependencyTracker;
use triblespace::core::collection::{
    AdmissionPolicy, Collection, CollectionPolicy, CollectionStoreExt,
};
use triblespace::core::metadata;
use triblespace::core::repo::pile::Pile;
use triblespace::core::repo::{SnapshotSource, StoreChanges, StoreSnapshot};
use triblespace::prelude::*;
use GORBIE::prelude::CardCtx;

/// What every faculty writer does after its commit: publish the views a
/// workspace observation reads.
fn upkeep(
    pile: &mut Pile,
    collection: Collection<blobencodings::SimpleArchive>,
    signer: &SigningKey,
) {
    pollster::block_on(faculties::storage::ensure_downstream(
        pile, collection, signer,
    ))
    .unwrap();
}

/// The Goals writer's upkeep: seed the status register first (the
/// coordinates `goals::status_register_for_source` attaches), then the views.
fn goals_upkeep(
    pile: &mut Pile,
    collection: Collection<blobencodings::SimpleArchive>,
    signer: &SigningKey,
) {
    let status = pile
        .attach(
            collection,
            register_coordinates(
                schemas::compass::board::status_of.id(),
                metadata::created_at.id(),
            ),
        )
        .unwrap();
    pollster::block_on(faculties::storage::seed_attached(pile, status, signer)).unwrap();
    upkeep(pile, collection, signer);
}

/// A prepared opening input larger than a page, Agy's 933,083 bytes.
fn huge_prompt() -> String {
    let mut prompt = "wake text ".repeat(93_305);
    prompt.push_str("# Brief\nCheck the second synthetic track.");
    assert!(prompt.len() >= 933_083);
    prompt
}

/// A Claude Code session: the opening input, a call, its result, a reply.
fn claude_session(id: &str, opening: &str) -> String {
    let opening = serde_json::to_string(opening).unwrap();
    format!(
        r#"{{"type":"user","sessionId":"{id}","uuid":"u1","parentUuid":null,"timestamp":"2026-11-18T08:04:01Z","message":{{"role":"user","content":{opening}}}}}
{{"type":"assistant","sessionId":"{id}","uuid":"a1","parentUuid":"u1","timestamp":"2026-11-18T08:04:02Z","message":{{"role":"assistant","model":"claude-fixture","content":[{{"type":"text","text":"Listening to {id} first."}},{{"type":"tool_use","id":"toolu_1","name":"Bash","input":{{"command":"ls tracks"}}}}]}}}}
{{"type":"user","sessionId":"{id}","uuid":"u2","parentUuid":"a1","timestamp":"2026-11-18T08:04:03Z","message":{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"toolu_1","content":[{{"type":"text","text":"track-two.wav"}}]}}]}}}}
{{"type":"assistant","sessionId":"{id}","uuid":"a2","parentUuid":"u2","timestamp":"2026-11-18T08:04:05Z","message":{{"role":"assistant","model":"claude-fixture","content":[{{"type":"text","text":"Track two of {id} is there."}}]}}}}
"#
    )
}

struct Fixture {
    _file: tempfile::NamedTempFile,
    pile: Pile,
    signer: SigningKey,
    routes: CollectionRoutes,
    child: String,
    ended_child: String,
    title_hash: [u8; 32],
    spawner: Id,
}

impl Fixture {
    fn new() -> Self {
        let file = tempfile::NamedTempFile::new().unwrap();
        let signer = SigningKey::from_bytes(&[19; 32]);
        let mut pile = Pile::open_as(file.path(), signer.verifying_key()).unwrap();
        let mut collection = |label| {
            pile.collection(
                label,
                CollectionPolicy::new(AdmissionPolicy::Open, AdmissionPolicy::Open),
            )
            .unwrap()
        };
        let runs = collection("Worker runs fixture");
        let goals = collection("Goals fixture");
        let messages = collection("Messages fixture");
        let people = collection("People fixture");
        let history = collection("Archive fixture");
        let routes = CollectionRoutes::from([
            (schemas::blockdag::DEFAULT_SCOPE_ID, history.handle()),
            (schemas::spawn::DEFAULT_SCOPE_ID, runs.handle()),
            (schemas::compass::DEFAULT_SCOPE_ID, goals.handle()),
            (schemas::message::DEFAULT_SCOPE_ID, messages.handle()),
            (schemas::relations::DEFAULT_SCOPE_ID, people.handle()),
        ]);
        let rowan = genid().id;
        let iris = genid().id;
        let ash = genid().id;
        let child_id = genid().id;
        let ended_id = genid().id;
        let time = |minute| {
            clock::point(Epoch::from_gregorian_utc(2026, 11, 18, 8, minute, 0, 0)).unwrap()
        };
        let (mut observations, task) = goals::goal_fragment(
            "Inspect the rehearsal audio",
            vec!["Rowan".into()],
            None,
            time(0),
        )
        .unwrap();
        observations += goals::status_fragment(task, "doing", Some(rowan), time(1)).unwrap();
        let (mut request, ask) = goals::goal_fragment(
            "Confirm the studio date",
            vec!["Iris".into(), "ask-jp".into()],
            None,
            time(2),
        )
        .unwrap();
        request += goals::status_fragment(ask, "blocked", Some(iris), time(3)).unwrap();
        observations += goals::note_fragment(
            task,
            "Listening to track two",
            vec![],
            vec![],
            vec![],
            Some(rowan),
            time(4),
        )
        .unwrap()
        .0;
        request += goals::note_fragment(
            ask,
            "The room booking needs a date",
            vec![],
            vec![],
            vec![],
            Some(iris),
            time(5),
        )
        .unwrap()
        .0;
        pile.commit(goals, &signer, observations + request).unwrap();
        goals_upkeep(&mut pile, goals, &signer);

        let mut workers = Fragment::empty();
        let mut mail = Fragment::empty();
        let mut archived = Fragment::empty();
        let mut names = vec![];
        for (index, (brief, persona)) in [
            ("Inspect the first synthetic track", child_id),
            ("Check the second synthetic track", ended_id),
        ]
        .into_iter()
        .enumerate()
        {
            let (declaration, spawn_id, _, name) = spawn::spawn_fragment(brief).unwrap();
            workers += declaration;
            workers += spawn::goal_fragment(spawn_id, task, &[]);
            let (start, run) = spawn::run_fragment(&spawn::RunFacts {
                spawn: spawn_id,
                previous_context: None,
                started_at: time(4 + index as u8),
                persona,
                spawner: rowan,
                unit: format!("fixture-{index}.service"),
                workdir: "/fixture".into(),
                effort: "medium".into(),
                prompt: if index == 1 {
                    huge_prompt()
                } else {
                    brief.into()
                },
                wake: None,
                provider: "fixture".into(),
                provider_reason: "testing".into(),
                account: None,
                model: None,
                model_unset: None,
                untinted: None,
                resumes: None,
                cover: None,
                resident: false,
            });
            workers += start;
            // Each run names its own provider conversation, archived here.
            let session = format!("fixture-{index}");
            let locator = workers.put::<blobencodings::UTF8String, _>(format!("session/{session}"));
            workers += entity! { ExclusiveId::force_ref(&run) @
                schemas::blockdag::source_projection::source_locator: locator,
            };
            let received = if index == 1 {
                format!("{}<truncated 741501 bytes>", &huge_prompt()[..191_985])
            } else {
                brief.to_owned()
            };
            faculties::archive_claude_code::project_bytes(
                "/fixture/session.jsonl",
                anybytes::Bytes::from_source(claude_session(&session, &received).into_bytes()),
                |projected| {
                    archived += projected.fragment;
                    Ok(())
                },
            )
            .unwrap();
            if index == 1 {
                workers += spawn::settlement_fragment(
                    run,
                    time(7),
                    &spawn::Exit {
                        code: Some(0),
                        ..Default::default()
                    },
                    Some("Complete"),
                    None,
                    &Default::default(),
                )
                .0;
                let (envelope, message_id) = message::message_fragment(
                    persona,
                    &message::Recipient::Person(rowan),
                    "Second track checked",
                    time(8),
                );
                mail += envelope;
                workers += spawn::run_annotation(run, Some(message_id), None, None);
            }
            names.push(name);
        }
        mail += message::message_fragment(
            rowan,
            &message::Recipient::Person(iris),
            "I am checking the rehearsal audio",
            time(1),
        )
        .0;
        mail += message::message_fragment(
            iris,
            &message::Recipient::Person(rowan),
            "The studio needs a date",
            time(3),
        )
        .0;
        // A historical statement in a message is not a present-tense activity record.
        mail += message::message_fragment(
            ash,
            &message::Recipient::Person(rowan),
            "I am idle during the interval",
            clock::point(Epoch::from_gregorian_utc(2025, 1, 10, 17, 30, 0, 0)).unwrap(),
        )
        .0;
        let mut roster = Fragment::empty();
        for (id, label) in [
            (rowan, "Rowan"),
            (iris, "Iris"),
            (ash, "Ash"),
            (child_id, &names[0]),
            (ended_id, &names[1]),
        ] {
            roster += relations::person_fragment(
                id,
                relations::ProfileInput {
                    label: label.into(),
                    affinities: vec![relations::ZOOID_AFFINITY.into()],
                    ..Default::default()
                },
            )
            .unwrap()
            .0;
        }
        pile.commit(people, &signer, roster).unwrap();
        pile.commit(messages, &signer, mail).unwrap();
        pile.commit(runs, &signer, workers).unwrap();
        pile.commit(history, &signer, archived).unwrap();
        for collection in [people, messages, runs, history] {
            upkeep(&mut pile, collection, &signer);
        }
        let blob: Blob<blobencodings::UTF8String> = "Inspect the rehearsal audio".to_blob();
        let title_hash = blob.get_handle().raw;
        Self {
            _file: file,
            pile,
            signer,
            routes,
            child: names[0].clone(),
            ended_child: names[1].clone(),
            title_hash,
            spawner: rowan,
        }
    }

    fn observe(&mut self, serial: u64) -> (WorkspaceObservation, DependencyTracker) {
        let tracker = DependencyTracker::default();
        let view = pollster::block_on(WorkspaceObservation::observe_tracked(
            &mut self.pile,
            &self.signer,
            &self.routes,
            tracker.clone(),
        ))
        .unwrap()
        .with_presentation_revision(serial);
        (view, tracker)
    }
}

#[derive(Clone)]
struct FixtureHost {
    observation: Rc<RefCell<WorkspaceObservation>>,
    open: Rc<Cell<bool>>,
}

impl Host for FixtureHost {
    fn with_context(
        &self,
        card: &mut CardCtx<'_>,
        render: impl FnOnce(
            &mut CardCtx<'_>,
            WidgetContext<'_>,
            u64,
            &mut dyn FnMut(HostAction) -> Result<(), String>,
        ),
    ) {
        let ui = card.ui_mut();
        let id = ui.make_persistent_id("Colony");
        ui.ctx()
            .data_mut(|data| data.insert_persisted(id, self.open.get()));
        let observation = self.observation.borrow();
        render(card, observation.loaded_context(), 1, &mut |_| {
            panic!("read-only colony requested an action")
        });
    }
}

fn shape_text(shape: &Shape, result: &mut Vec<String>) {
    match shape {
        Shape::Text(t) => result.push(t.galley.text().to_owned()),
        Shape::Vec(v) => v.iter().for_each(|shape| shape_text(shape, result)),
        _ => {}
    }
}

#[test]
fn routed_colony_reads_on_open_and_replaces_stale_results() {
    let mut fixture = Fixture::new();
    let (first, tracker) = fixture.observe(1);
    let baseline = fixture.pile.snapshot().unwrap();
    let host = FixtureHost {
        observation: Rc::new(RefCell::new(first)),
        open: Rc::new(Cell::new(false)),
    };
    let ctx = egui::Context::default();
    let nb_host = host.clone();
    let mut notebook = GORBIE::NotebookConfig::new("Test dashboard")
        .without_editor()
        .embedded(&ctx, move |nb| {
            compose_hosted(nb, Target::Colony, nb_host.clone())
        });
    let mut frame = || {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1100.0, 1600.0),
            )),
            ..Default::default()
        };
        let output = ctx.run_ui(input, |ui| notebook.show(ui, None));
        let mut text = vec![];
        for shape in output.shapes {
            shape_text(&shape.shape, &mut text);
        }
        text.join("\n")
    };
    let read = |tracker: &DependencyTracker| {
        tracker
            .lock()
            .unwrap()
            .blobs
            .iter()
            .any(|hash| hash.raw == fixture.title_hash)
    };
    assert!(!read(&tracker));
    assert!(frame().contains("Colony"));
    assert!(
        !read(&tracker),
        "a closed section must not start the projection"
    );
    host.open.set(true);
    let wait = |frame: &mut dyn FnMut() -> String, wanted: &str| {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let text = frame();
            if text.contains(wanted) {
                return text;
            }
            assert!(Instant::now() < deadline, "missing {wanted:?} in {text:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let text = wait(&mut frame, &fixture.child);
    for expected in [
        "Rowan",
        "Iris",
        "Ash",
        "Inspect the rehearsal audio",
        "Confirm the studio date",
        &fixture.ended_child,
        "unknown",
        "2025-01-10",
        "Latest note",
        "unread",
        "Started · current run state unknown",
        "Run ended · exit 0",
        "Assigned goal",
    ] {
        assert!(text.contains(expected), "missing {expected:?} in {text:?}");
    }
    assert!(!text.to_lowercase().contains("idle"));
    assert_eq!(text.matches("Relations roster").count(), 3);
    assert!(read(&tracker));
    tracker.lock().unwrap().blobs = Default::default();
    frame();
    assert!(
        !read(&tracker),
        "a stable open observation reuses its result"
    );
    host.open.set(false);
    let runs = faculties::collection_names::open_workspace_in(
        &baseline,
        fixture.routes[&schemas::spawn::DEFAULT_SCOPE_ID],
    )
    .unwrap();
    let (mut appended, worker, _, name) =
        spawn::spawn_fragment("A new fixture brief after the observation").unwrap();
    appended += spawn::run_fragment(&spawn::RunFacts {
        spawn: worker,
        previous_context: None,
        started_at: clock::point_now().unwrap(),
        persona: genid().id,
        spawner: fixture.spawner,
        unit: "fixture-later.service".into(),
        workdir: "/fixture".into(),
        effort: "medium".into(),
        prompt: "fixture".into(),
        wake: None,
        provider: "fixture".into(),
        provider_reason: "testing".into(),
        account: None,
        model: None,
        model_unset: None,
        untinted: None,
        resumes: None,
        cover: None,
        resident: false,
    })
    .0;
    // A request of the removed host queue that nothing ever answered, as it
    // was written then: history, which this view does not list.
    let (asked, zooid, _, unanswered) =
        spawn::spawn_fragment("A fixture brief once asked of a host").unwrap();
    appended += asked;
    let provider = appended.put::<blobencodings::UTF8String, _>("fixture".to_owned());
    let effort = appended.put::<blobencodings::UTF8String, _>("medium".to_owned());
    let label = appended.put::<blobencodings::UTF8String, _>("studio fixture".to_owned());
    let core = entity! { _ @
        metadata::tag: schemas::spawn::KIND_REQUEST,
        schemas::spawn::spawn::zooid: zooid,
        schemas::spawn::spawn::host: Inline::new(fixture.signer.verifying_key().to_bytes()),
        schemas::spawn::spawn::provider: provider,
        schemas::spawn::spawn::effort: effort,
        metadata::created_at: clock::point_now().unwrap(),
    };
    let request = core.root().unwrap();
    appended += core;
    appended += entity! { ExclusiveId::force_ref(&request) @
        schemas::archive::archive::author: fixture.spawner,
        schemas::spawn::spawn::host_label: label,
    };
    fixture
        .pile
        .commit(runs, &fixture.signer, appended)
        .unwrap();
    upkeep(&mut fixture.pile, runs, &fixture.signer);
    assert_ne!(
        fixture
            .pile
            .snapshot()
            .unwrap()
            .changes_for(&baseline, &tracker.lock().unwrap()),
        StoreChanges::NONE,
        "a new Spawn commit must wake the resident viewer"
    );
    let (changed, _) = fixture.observe(2);
    *host.observation.borrow_mut() = changed;
    frame();
    host.open.set(true);
    let updated = wait(&mut frame, &name);
    for past in [unanswered.as_str(), "studio fixture", "Requests without"] {
        assert!(
            !updated.contains(past),
            "a past request is not work waiting: {past} in {updated:?}"
        );
    }
    host.open.set(false);
    fixture.routes.remove(&schemas::spawn::DEFAULT_SCOPE_ID);
    let (partial, _) = fixture.observe(3);
    *host.observation.borrow_mut() = partial;
    frame();
    host.open.set(true);
    let first = frame();
    assert!(first.contains("Spawn route missing"));
    let remaining = wait(&mut frame, "Inspect the rehearsal audio");
    assert!(remaining.contains("Spawn route missing"));
    // Relations still names these people. Only Spawn supplied their runs.
    assert!(remaining.contains(&fixture.child));
    for frame in [&first, &remaining] {
        for stale in ["Run ended", "Started ·", "Assigned goal", &name] {
            assert!(!frame.contains(stale), "stale Spawn evidence: {stale}");
        }
    }
    fixture.pile.close().unwrap();
}

#[test]
fn resident_observation_defers_an_unreadable_spawn_payload_until_requested() {
    use faculties::widgets::SourceKey;
    use triblespace::core::collection::{
        empty_metadata_handle, CollectionCommit, CollectionRecord, CollectionStore,
    };
    use triblespace::prelude::inlineencodings::Handle;

    let mut fixture = Fixture::new();
    let root = fixture.routes[&schemas::spawn::DEFAULT_SCOPE_ID];
    let withheld: Blob<blobencodings::SimpleArchive> = entity! { _ @ metadata::name: "withheld" }
        .into_facts()
        .to_blob();
    fixture
        .pile
        .insert(CollectionRecord::Commit(CollectionCommit::sign(
            &fixture.signer,
            root,
            Handle::<blobencodings::SimpleArchive>::to_hash(withheld.get_handle()),
            empty_metadata_handle(),
        )))
        .unwrap();
    let (observed, _) = fixture.observe(1);
    let context = observed.loaded_context();
    assert!(
        context.contains(SourceKey::Spawn),
        "the closed viewer freezes a routed selection before reading its archive"
    );
    assert!(
        context.dataset(SourceKey::Spawn).is_none(),
        "opening must surface a missing archive instead of partial evidence"
    );
    assert!(context.dataset(SourceKey::Goals).is_some());
    fixture.pile.close().unwrap();
}

#[test]
#[ignore = "uses a native graphics device to export the named synthetic fixture"]
fn export_colony_fixture() {
    let directory = std::path::PathBuf::from(
        std::env::var_os("COLONY_FIXTURE_OUTPUT").expect("fixture output directory"),
    );
    let mut fixture = Fixture::new();
    let (observation, _) = fixture.observe(1);
    let host = FixtureHost {
        observation: Rc::new(RefCell::new(observation)),
        open: Rc::new(Cell::new(true)),
    };
    let mut pages = 0;
    GORBIE::NotebookConfig::new("Colony fixture")
        .without_editor()
        .capture(
            GORBIE::CaptureOptions {
                pixels_per_point: 1.5,
                settle_timeout: Duration::from_secs(2),
            },
            move |nb| compose_hosted(nb, Target::Colony, host.clone()),
            |image| {
                std::fs::write(directory.join(image.filename()), image.bytes)?;
                pages += 1;
                Ok(())
            },
        )
        .unwrap();
    assert!(pages > 0);
    fixture.pile.close().unwrap();
}

/// Only the latest synthetic frame, printed on failure, never a history cache.
#[derive(Default)]
struct FrameDiagnostics(RefCell<Vec<String>>);

impl Drop for FrameDiagnostics {
    fn drop(&mut self) {
        if std::thread::panicking() {
            use std::io::Write;
            let mut stderr = std::io::stderr().lock();
            let _ = writeln!(stderr, "Latest frame geometry (at most 256 text shapes):");
            for line in self.0.get_mut().iter() {
                let _ = writeln!(stderr, "{line}");
            }
        }
    }
}

/// Text shapes with a visible intersection, and a visible interaction anchor.
/// Galley text is layout content, not proof that every glyph is on screen.
fn shape_texts(
    shape: &Shape,
    clip: egui::Rect,
    result: &mut Vec<(String, egui::Rect)>,
    geometry: &mut Vec<String>,
) {
    match shape {
        Shape::Text(t) => {
            let rect = t.galley.rect.translate(t.pos.to_vec2());
            let visible = rect.intersect(clip);
            if geometry.len() <= 256 {
                let label: String = t.galley.text().chars().take(96).collect();
                geometry.push(format!(
                    "{label:?}: rect={rect:?}, clip={clip:?}, visible={visible:?}"
                ));
            }
            if visible.is_positive() {
                result.push((t.galley.text().to_owned(), visible));
            }
        }
        Shape::Vec(v) => v
            .iter()
            .for_each(|shape| shape_texts(shape, clip, result, geometry)),
        _ => {}
    }
}

#[test]
fn the_opening_renders_the_exact_prompt_without_reading_a_separate_wake() {
    const PROMPT: &str = "PROMPT-ONLY: Read the named wake parts, then inspect the track.";
    const WAKE: &str = "WAKE-ONLY: Separate retained context that is not the first input.";
    let mut fixture = Fixture::new();
    // Select a real Spawn collection holding just this run, so its controls
    // cannot be confused with another run's prepared input.
    let runs = fixture
        .pile
        .collection(
            "Distinct prompt and wake fixture",
            CollectionPolicy::new(AdmissionPolicy::Open, AdmissionPolicy::Open),
        )
        .unwrap();
    let (mut facts, spawn_id, _, _) = spawn::spawn_fragment("Separate prompt and wake").unwrap();
    let (recorded, run) = spawn::run_fragment(&spawn::RunFacts {
        spawn: spawn_id,
        previous_context: None,
        started_at: clock::point_now().unwrap(),
        persona: genid().id,
        spawner: fixture.spawner,
        unit: "prompt-wake-fixture.service".into(),
        workdir: "/fixture".into(),
        effort: "medium".into(),
        prompt: PROMPT.into(),
        wake: Some(WAKE.into()),
        provider: "agy".into(),
        provider_reason: "synthetic first-input selection".into(),
        account: None,
        model: None,
        model_unset: None,
        untinted: None,
        resumes: None,
        cover: None,
        resident: true,
    });
    let prompt: Blob<blobencodings::UTF8String> = PROMPT.to_blob();
    let wake: Blob<blobencodings::UTF8String> = WAKE.to_blob();
    let prompt_handle = prompt.get_handle();
    let wake_handle = wake.get_handle();
    assert!(
        exists!(pattern!(recorded.facts(), [{ run @
            schemas::spawn::spawn::prompt: prompt_handle,
            schemas::spawn::spawn::wake: wake_handle,
        }])),
        "the real run fragment must contain both distinct inputs"
    );
    facts += recorded;
    let route = runs.handle();
    fixture.pile.commit(runs, &fixture.signer, facts).unwrap();
    upkeep(&mut fixture.pile, runs, &fixture.signer);
    fixture
        .routes
        .insert(schemas::spawn::DEFAULT_SCOPE_ID, route);
    let (observation, tracker) = fixture.observe(1);
    let host = FixtureHost {
        observation: Rc::new(RefCell::new(observation)),
        open: Rc::new(Cell::new(true)),
    };
    let ctx = egui::Context::default();
    let mut notebook = GORBIE::NotebookConfig::new("Prompt and wake")
        .without_editor()
        .embedded(&ctx, move |nb| {
            compose_hosted(nb, Target::Colony, host.clone())
        });
    ctx.global_style_mut(|style| style.animation_time = 0.0);
    let geometry = FrameDiagnostics::default();
    let mut frame = |events: Vec<egui::Event>| {
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1100.0, 2000.0));
        let output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            },
            |ui| notebook.show(ui, None),
        );
        let mut texts = Vec::new();
        let mut geometry = geometry.0.borrow_mut();
        geometry.clear();
        geometry.push(format!("viewport={screen:?}"));
        for shape in output.shapes {
            shape_texts(&shape.shape, shape.clip_rect, &mut texts, &mut geometry);
        }
        texts
    };
    let fetched = |text: &str| {
        let blob: Blob<blobencodings::UTF8String> = text.to_blob();
        let raw = blob.get_handle().raw;
        tracker
            .lock()
            .unwrap()
            .blobs
            .iter()
            .any(|hash| hash.raw == raw)
    };
    let mut events = Vec::new();
    // These are actual UI clicks and bounded asynchronous reads, not calls
    // to a second renderer or a manually selected opening handle.
    for label in [
        "What it lived",
        "Prepared opening input",
        "End of the prepared opening input.",
    ] {
        let deadline = Instant::now() + Duration::from_secs(20);
        let texts = loop {
            let texts = frame(std::mem::take(&mut events));
            if texts.iter().any(|(text, _)| text == label) {
                break texts;
            }
            assert!(Instant::now() < deadline, "missing {label}: {texts:?}");
            std::thread::sleep(Duration::from_millis(5));
        };
        assert!(
            !fetched(WAKE),
            "opening navigation must not fetch the separate wake"
        );
        if label == "End of the prepared opening input." {
            assert!(fetched(PROMPT), "the actual opening render read its prompt");
            let rendered: Vec<_> = texts
                .iter()
                .map(|(text, _)| text.as_str())
                .filter(|text| text.contains("PROMPT-ONLY") || text.contains("WAKE-ONLY"))
                .collect();
            assert_eq!(
                rendered,
                [PROMPT],
                "exact prompt, without substitution or concatenation"
            );
        } else {
            assert!(!fetched(PROMPT), "a closed opening remains lazy");
            let matches: Vec<_> = texts.iter().filter(|(text, _)| text == label).collect();
            assert_eq!(matches.len(), 1, "the selected Spawn route has one run");
            let pos = matches[0].1.center();
            events = vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: Default::default(),
                },
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: Default::default(),
                },
            ];
        }
    }
    fixture.pile.close().unwrap();
}

#[test]
fn an_opened_run_shows_its_prepared_input_and_its_own_turns_on_demand() {
    let mut fixture = Fixture::new();
    let (observation, tracker) = fixture.observe(1);
    let host = FixtureHost {
        observation: Rc::new(RefCell::new(observation)),
        open: Rc::new(Cell::new(true)),
    };
    let ctx = egui::Context::default();
    let nb_host = host.clone();
    // Exercise the normal Data composition, alongside the Rules card.
    // Other tests below retain the dedicated Colony target coverage.
    let mut notebook = GORBIE::NotebookConfig::new("Data")
        .without_editor()
        .embedded(&ctx, move |nb| {
            compose_hosted(nb, Target::Dashboard, nb_host.clone())
        });
    // embedded installs its themes: set this afterwards so it remains effective.
    // This checks content and real clicks, not decorative expansion timing.
    // Keep native background reads/waits; remove only animated clipping.
    ctx.global_style_mut(|style| style.animation_time = 0.0);
    assert_eq!(ctx.global_style().animation_time, 0.0);
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1100.0, 20_000.0));
    let geometry = FrameDiagnostics::default();
    let mut events = Vec::new();
    let mut frame = |events: Vec<egui::Event>| {
        let input = egui::RawInput {
            screen_rect: Some(screen),
            events,
            ..Default::default()
        };
        let output = ctx.run_ui(input, |ui| notebook.show(ui, None));
        let mut texts = vec![];
        let mut geometry = geometry.0.borrow_mut();
        geometry.clear();
        geometry.push(format!("viewport={screen:?}"));
        for shape in output.shapes {
            shape_texts(&shape.shape, shape.clip_rect, &mut texts, &mut geometry);
        }
        texts
    };
    let joined = |texts: &[(String, egui::Rect)]| {
        texts
            .iter()
            .map(|(text, _)| text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    };
    // Wait until `wanted` is drawn; returns the frame's texts.
    let mut wait = |frame: &mut dyn FnMut(Vec<egui::Event>) -> Vec<(String, egui::Rect)>,
                    events: &mut Vec<egui::Event>,
                    wanted: &str| {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let texts = frame(std::mem::take(events));
            if texts.iter().any(|(text, _)| text.contains(wanted)) {
                return texts;
            }
            assert!(
                Instant::now() < deadline,
                "missing {wanted:?} in {}",
                joined(&texts)
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    // Click the `nth` drawn text equal to `label`.
    let click = |texts: &[(String, egui::Rect)], label: &str, nth: usize| {
        let (_, rect) = texts
            .iter()
            .filter(|(text, _)| text == label)
            .nth(nth)
            .unwrap_or_else(|| panic!("no {label:?} #{nth} in {}", joined(texts)));
        let pos = rect.center();
        vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: Default::default(),
            },
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Default::default(),
            },
        ]
    };

    // Other Dashboard cards can show the child before Colony's async result.
    // Wait for the actual Colony control that the next interaction needs.
    let texts = wait(&mut frame, &mut events, "What it lived");
    let overview = joined(&texts);
    assert!(overview.contains(&fixture.child));
    for absent in [
        "Listening to fixture",
        "wake text wake",
        "Prepared opening input",
    ] {
        assert!(
            !overview.contains(absent),
            "a closed run reads nothing: {absent}"
        );
    }
    let huge: Blob<blobencodings::UTF8String> = huge_prompt().to_blob();
    let huge = huge.get_handle().raw;
    let fetched = |tracker: &DependencyTracker| {
        tracker
            .lock()
            .unwrap()
            .blobs
            .iter()
            .any(|hash| hash.raw == huge)
    };
    assert!(
        !fetched(&tracker),
        "the overview never loads a prepared input"
    );

    // The open run (fixture-0) lists first under its spawner.
    events = click(&texts, "What it lived", 0);
    // The page count appears before the asynchronous turn bodies arrive.
    let texts = wait(&mut frame, &mut events, "End of the archived history.");
    let lived = joined(&texts);
    for expected in [
        "The archived history of session/fixture-0, the conversation this run names.",
        "No other run here names it; that is what is observed, not proof that it holds only this run's context.",
        "Turns 1–",
        "Received",
        "Produced",
        "Listening to fixture-0 first.",
        "track-two.wav",
        "answers call #",
        "answered by #",
        "Track two of fixture-0 is there.",
        "End of the archived history.",
    ] {
        assert!(lived.contains(expected), "missing {expected:?} in {lived}");
    }
    assert!(
        !lived.contains("fixture-1 first"),
        "another run's conversation stays out of this one"
    );
    let call = lived.find("tool-call").unwrap();
    let result = lived.find("tool-result").unwrap();
    assert!(call < result, "causal order: the call before its result");

    // The ended run with the huge prompt: its input loads only when opened.
    let texts = frame(Vec::new());
    events = click(&texts, "What it lived", 1);
    // The first run already has a prepared-input header; await this run.
    let texts = wait(
        &mut frame,
        &mut events,
        "The archived history of session/fixture-1,",
    );
    assert!(
        !fetched(&tracker),
        "a collapsed prepared input is not loaded"
    );
    events = click(&texts, "Prepared opening input", 1);
    let texts = wait(&mut frame, &mut events, "of 933");
    let opened = joined(&texts);
    for expected in [
        "no evidence that every byte reached the model",
        "bytes 0–32768 of",
        "page 1 of",
        "End of the prepared opening input.",
        "The first observed input payload differs from this prepared text",
        "It does not establish the initial message or a whole-message match.",
    ] {
        assert!(
            opened.contains(expected),
            "missing {expected:?} in {opened}"
        );
    }
    assert!(
        !opened.contains("Check the second synthetic track."),
        "only one page is drawn"
    );
    assert!(fetched(&tracker), "an opened prepared input is read whole");
    // Paging to the end reaches the brief's last bytes.
    let mut texts = texts;
    for _ in 0..40 {
        if joined(&texts).contains("Check the second synthetic track.") {
            break;
        }
        let next = texts
            .iter()
            .filter(|(text, _)| text == "▶")
            .next()
            .expect("a next-page button")
            .1;
        let pos = next.center();
        events = vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: Default::default(),
            },
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Default::default(),
            },
        ];
        frame(std::mem::take(&mut events));
        texts = frame(Vec::new());
    }
    assert!(joined(&texts).contains("Check the second synthetic track."));

    // The received payload is separately paged. Close the prepared input so
    // the remaining text pager belongs to the received payload, and wait for
    // its turn bodies rather than the already-visible page count.
    events = click(&texts, "Prepared opening input", 1);
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut texts = loop {
        let texts = frame(std::mem::take(&mut events));
        let shown = joined(&texts);
        if shown.contains("Listening to fixture-1 first.") && !shown.contains("of 933") {
            break texts;
        }
        assert!(Instant::now() < deadline, "{shown}");
        std::thread::sleep(Duration::from_millis(5));
    };
    const CUT_MARKER: &str = "<truncated 741501 bytes>";
    assert!(
        !joined(&texts).contains(CUT_MARKER),
        "the received payload's first page does not contain its final marker"
    );
    // The fixture's received text needs twelve 16-KiB pages, not one eager
    // body. Navigate the actual pager, preserving the end-marker assertion.
    for _ in 0..16 {
        if joined(&texts).contains(CUT_MARKER) {
            break;
        }
        events = click(&texts, "▶", 0);
        frame(std::mem::take(&mut events));
        texts = frame(Vec::new());
    }
    assert!(joined(&texts).contains(CUT_MARKER));
    fixture.pile.close().unwrap();
}

#[test]
fn a_workspace_without_the_archive_route_says_so_and_still_shows_the_prepared_input() {
    let mut fixture = Fixture::new();
    fixture.routes.remove(&schemas::blockdag::DEFAULT_SCOPE_ID);
    let (observation, _) = fixture.observe(1);
    let context = observation.loaded_context();
    assert!(!context.contains(faculties::widgets::SourceKey::Archive));
    let host = FixtureHost {
        observation: Rc::new(RefCell::new(observation)),
        open: Rc::new(Cell::new(true)),
    };
    let ctx = egui::Context::default();
    let nb_host = host.clone();
    let mut notebook = GORBIE::NotebookConfig::new("Test dashboard")
        .without_editor()
        .embedded(&ctx, move |nb| {
            compose_hosted(nb, Target::Colony, nb_host.clone())
        });
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1100.0, 20_000.0));
    let geometry = FrameDiagnostics::default();
    let mut frame = |events: Vec<egui::Event>| {
        let output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            },
            |ui| notebook.show(ui, None),
        );
        let mut texts = vec![];
        let mut geometry = geometry.0.borrow_mut();
        geometry.clear();
        geometry.push(format!("viewport={screen:?}"));
        for shape in output.shapes {
            shape_texts(&shape.shape, shape.clip_rect, &mut texts, &mut geometry);
        }
        texts
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    let texts = loop {
        let texts = frame(Vec::new());
        if texts.iter().any(|(text, _)| text == "What it lived") {
            break texts;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    };
    let (_, rect) = texts
        .iter()
        .find(|(text, _)| text == "What it lived")
        .unwrap();
    let pos = rect.center();
    let mut events = vec![
        egui::Event::PointerMoved(pos),
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: Default::default(),
        },
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: Default::default(),
        },
    ];
    let deadline = Instant::now() + Duration::from_secs(20);
    let shown = loop {
        let texts = frame(std::mem::take(&mut events));
        let joined = texts
            .iter()
            .map(|(text, _)| text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        // The heading can paint before its reason during header expansion.
        if joined.contains("Archive route missing from this workspace.") {
            break joined;
        }
        assert!(Instant::now() < deadline, "{joined}");
        std::thread::sleep(Duration::from_millis(5));
    };
    assert!(
        shown.contains("Archive route missing from this workspace."),
        "{shown}"
    );
    assert!(shown.contains("Archive history unavailable."), "{shown}");
    assert!(shown.contains("Prepared opening input"), "{shown}");
    assert!(!shown.contains("Listening to fixture"), "{shown}");
    fixture.pile.close().unwrap();
}
