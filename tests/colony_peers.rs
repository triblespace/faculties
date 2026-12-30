//! The Colony view's peer section over a real workspace observation: three
//! hosts, zooids hosted, embedded, silent and unended, and health observers
//! bound by the viewer's own key, by a reporter's recorded placement name, or
//! not at all. Synthetic data only.
#![cfg(feature = "widgets")]

use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use ed25519_dalek::SigningKey;
use egui::epaint::Shape;
use faculties::spawn::declaration::{declaration_fragment, DeclarationFacts, Place};
use faculties::storage::CollectionRoutes;
use faculties::viewer::{compose_hosted, Host, HostAction, Target};
use faculties::widgets::storage::WorkspaceObservation;
use faculties::widgets::WidgetContext;
use faculties::{clock, schemas, spawn};
use hifitime::Epoch;
use triblespace::core::collection::lww_register::register_coordinates;
use triblespace::core::collection::{
    AdmissionPolicy, Collection, CollectionPolicy, CollectionStoreExt,
};
use triblespace::core::metadata;
use triblespace::core::repo::pile::Pile;
use triblespace::prelude::*;
use GORBIE::prelude::CardCtx;

use schemas::orient::{KIND_NEWS_PATH_BEAT, KIND_NEWS_PATH_DELIVERED};
use schemas::swarm_health::{self as health, attrs as health_attrs};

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

/// The health writer's upkeep: the `(node, created_at)` register maintenance
/// keeps for swarm health, then the views.
fn health_upkeep(
    pile: &mut Pile,
    collection: Collection<blobencodings::SimpleArchive>,
    signer: &SigningKey,
) {
    let latest = pile
        .attach(
            collection,
            register_coordinates(health_attrs::node.id(), metadata::created_at.id()),
        )
        .unwrap();
    pollster::block_on(faculties::storage::seed_attached(pile, latest, signer)).unwrap();
    upkeep(pile, collection, signer);
}

struct Fixture {
    _file: tempfile::NamedTempFile,
    pile: Pile,
    signer: SigningKey,
    routes: CollectionRoutes,
    names: Vec<(&'static str, String)>,
}

/// `seconds` from now: the view reads ages against the real clock.
fn ago(now: Epoch, seconds: i64) -> Inline<inlineencodings::NsTAIInterval> {
    clock::point(now - hifitime::Duration::from_seconds(seconds as f64)).unwrap()
}

impl Fixture {
    fn new() -> Self {
        let file = tempfile::NamedTempFile::new().unwrap();
        let signer = SigningKey::from_bytes(&[23; 32]);
        let mut pile = Pile::open_as(file.path(), signer.verifying_key()).unwrap();
        let mut collection = |label| {
            pile.collection(
                label,
                CollectionPolicy::new(AdmissionPolicy::Open, AdmissionPolicy::Open),
            )
            .unwrap()
        };
        let runs = collection("Peer runs fixture");
        let mail = collection("Peer messages fixture");
        let observations = collection("Peer health fixture");
        let routes = CollectionRoutes::from([
            (schemas::spawn::DEFAULT_SCOPE_ID, runs.handle()),
            (schemas::message::DEFAULT_SCOPE_ID, mail.handle()),
            (health::DEFAULT_SCOPE_ID, observations.handle()),
        ]);
        let now = clock::now().unwrap();
        // This host is the viewer's own: its legacy key is its placement name
        // and its health endpoint.
        let here: Inline<inlineencodings::ED25519PublicKey> =
            Inline::new(signer.verifying_key().to_bytes());
        let stars: Inline<inlineencodings::ED25519PublicKey> = Inline::new([0x96; 32]);
        let mac: Inline<inlineencodings::ED25519PublicKey> = Inline::new([0xC5; 32]);

        let mut workers = Fragment::empty();
        let mut heard = Fragment::empty();
        let mut names = Vec::new();
        // (what, brief, place, label, runs: (start ago, provider, unit, host, end ago), news)
        type RunSpec = (
            i64,
            &'static str,
            &'static str,
            Inline<inlineencodings::ED25519PublicKey>,
            Option<i64>,
        );
        let zooids: Vec<(
            &str,
            &str,
            Place,
            Option<&str>,
            Vec<RunSpec>,
            Option<(Id, i64)>,
        )> = vec![
            (
                "heard",
                "Mix the second rehearsal take",
                Place::Host(here),
                Some("sky"),
                vec![(3600, "claude", "spawn-heard.scope", here, None)],
                Some((KIND_NEWS_PATH_BEAT, 90)),
            ),
            (
                "ended",
                "Tune the snare once",
                Place::Host(here),
                Some("sky"),
                vec![(9000, "codex", "spawn-ended.scope", here, Some(8000))],
                Some((KIND_NEWS_PATH_DELIVERED, 8100)),
            ),
            (
                "history",
                "An old take nobody closed",
                Place::Rest,
                None,
                vec![(90_000, "claude", "spawn-history.scope", here, None)],
                None,
            ),
            (
                "embedded",
                "Keep the studio lights company",
                Place::Host(stars),
                Some("stars"),
                vec![(7200, "local", "", stars, None)],
                Some((KIND_NEWS_PATH_DELIVERED, 240)),
            ),
            (
                "silent",
                "Listen for the bass amp",
                Place::Host(stars),
                Some("stars"),
                vec![(7200, "agy", "spawn-silent.scope", stars, None)],
                Some((KIND_NEWS_PATH_BEAT, 2400)),
            ),
            (
                "earlier",
                "Restarted after the power cut",
                Place::Host(stars),
                Some("stars"),
                vec![
                    (7200, "agy", "spawn-earlier.scope", stars, Some(3000)),
                    (600, "agy", "spawn-earlier.scope", stars, None),
                ],
                Some((KIND_NEWS_PATH_BEAT, 3500)),
            ),
        ];
        for (what, brief, place, label, run_specs, news) in zooids {
            let (core, spawn_id, _, name) = spawn::spawn_fragment(brief).unwrap();
            workers += core;
            workers += declaration_fragment(&DeclarationFacts {
                zooid: spawn_id,
                place,
                model_spec: None,
                follows: vec![],
                launch: Default::default(),
                cover: Default::default(),
                author: None,
                declared_at: Some(ago(now, 10_000)),
                host_label: label.map(str::to_owned),
                model_label: None,
                reason: None,
                despawn: false,
                report: None,
            })
            .0;
            let persona = genid().id;
            for (started, provider, unit, host, ended) in run_specs {
                let (fragment, run) = spawn::run_fragment(&spawn::RunFacts {
                    spawn: spawn_id,
                    previous_context: None,
                    started_at: ago(now, started),
                    persona,
                    spawner: persona,
                    unit: unit.into(),
                    workdir: "/fixture".into(),
                    effort: "high".into(),
                    prompt: brief.into(),
                    wake: None,
                    provider: provider.into(),
                    provider_reason: "synthetic peer fixture".into(),
                    account: None,
                    model: None,
                    model_unset: None,
                    untinted: None,
                    resumes: None,
                    cover: None,
                    resident: true,
                });
                workers += fragment;
                workers += entity! { ExclusiveId::force_ref(&run) @
                    metadata::tag: schemas::spawn::TAG_PARENT_OWNED_RUN,
                    schemas::spawn::spawn::host: host,
                };
                if let Some(ended) = ended {
                    workers += spawn::settlement_fragment(
                        run,
                        ago(now, ended),
                        &spawn::Exit {
                            code: Some(0),
                            ..Default::default()
                        },
                        None,
                        None,
                        &Default::default(),
                    )
                    .0;
                }
            }
            if let Some((kind, seconds)) = news {
                let session = genid().id;
                heard += entity! { _ @
                    metadata::tag: &kind,
                    health_attrs::node: &persona,
                    health_attrs::session: &session,
                    metadata::created_at: ago(now, seconds),
                };
            }
            names.push((what, name));
        }
        // Health: this node fresh (by its legacy key), Stars' keyed observer
        // fresh with the placement name its reporter recorded, the Mac's
        // keyed observer stale with its own, and one keyed observer that
        // recorded none.
        let mut report = |endpoint: Fragment,
                          place: Option<Inline<inlineencodings::ED25519PublicKey>>,
                          seconds: i64| {
            let anchor = endpoint.root().unwrap();
            heard += endpoint;
            if let Some(place) = place {
                heard += entity! { ExclusiveId::force_ref(&anchor) @
                    schemas::spawn::spawn::host: place,
                };
            }
            let session = genid().id;
            heard += entity! { _ @
                metadata::tag: &health::KIND_REPORT,
                health_attrs::node: &anchor,
                health_attrs::session: &session,
                metadata::created_at: ago(now, seconds),
            };
        };
        report(
            entity! { health_attrs::endpoint: signer.verifying_key() },
            None,
            30,
        );
        report(
            entity! { health_attrs::endpoint_key: Inline::<_>::new([0xA5; 32]) },
            Some(stars),
            20,
        );
        report(
            entity! { health_attrs::endpoint_key: Inline::<_>::new([0xB7; 32]) },
            Some(mac),
            900,
        );
        report(
            entity! { health_attrs::endpoint_key: Inline::<_>::new([0xE9; 32]) },
            None,
            40,
        );
        pile.commit(runs, &signer, workers).unwrap();
        pile.commit(observations, &signer, heard).unwrap();
        pile.commit(
            mail,
            &signer,
            faculties::message::message_fragment(
                genid().id,
                &faculties::message::Recipient::Person(genid().id),
                "A synthetic line nobody reads",
                ago(now, 50),
            )
            .0,
        )
        .unwrap();
        upkeep(&mut pile, runs, &signer);
        upkeep(&mut pile, mail, &signer);
        health_upkeep(&mut pile, observations, &signer);
        Self {
            _file: file,
            pile,
            signer,
            routes,
            names,
        }
    }

    fn name(&self, what: &str) -> &str {
        &self.names.iter().find(|(key, _)| *key == what).unwrap().1
    }

    fn observe(&mut self) -> WorkspaceObservation {
        pollster::block_on(WorkspaceObservation::observe(
            &mut self.pile,
            &self.signer,
            &self.routes,
        ))
        .unwrap()
    }
}

#[derive(Clone)]
struct FixtureHost {
    observation: Rc<WorkspaceObservation>,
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
        render(card, self.observation.loaded_context(), 1, &mut |_| {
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
fn the_colony_view_shows_each_peer_its_zooids_and_what_is_unknown() {
    let mut fixture = Fixture::new();
    let observation = fixture.observe();
    let local = observation.loaded_context().local_node().expect("own node");
    assert_eq!(
        local.place.map(|place| place.raw),
        Some(fixture.signer.verifying_key().to_bytes())
    );
    let host = FixtureHost {
        observation: Rc::new(observation),
        open: Rc::new(Cell::new(true)),
    };
    let ctx = egui::Context::default();
    let mut notebook = GORBIE::NotebookConfig::new("Peer fixture")
        .without_editor()
        .embedded(&ctx, move |nb| {
            compose_hosted(nb, Target::Colony, host.clone())
        });
    let mut frame = || {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1100.0, 4000.0),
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
    let deadline = Instant::now() + Duration::from_secs(20);
    let text = loop {
        let text = frame();
        if text.contains(fixture.name("earlier")) && text.contains("Health observers not bound") {
            break text;
        }
        assert!(Instant::now() < deadline, "peers never rendered: {text}");
        std::thread::sleep(Duration::from_millis(5));
    };
    for expected in [
        "Peers",
        "sky",
        "this host",
        "stars",
        "host c5c5c5c5c5c5",
        fixture.name("heard"),
        fixture.name("embedded"),
        fixture.name("silent"),
        fixture.name("ended"),
        "hosted (claude)",
        "embedded (local model)",
        "heard 1 min ago: news path beat",
        "heard 4 min ago: news path accepted a delivery",
        "silent: news path last beat 40 min ago",
        "nothing heard since this run started",
        "declared here, no open run · last run started",
        "Unended older runs (1)",
        "this node's own key",
        "its reporter recorded this placement name",
        "stale: current health unknown",
        "No zooid is declared here now.",
        "Health observers not bound to a host (1)",
    ] {
        assert!(text.contains(expected), "missing {expected:?} in\n{text}");
    }
    // The resting zooid's unended run is history under a closed header in
    // the peer section, and never stands for when this host was last heard.
    // (The colony overview below may name it as a recorded spawner; that is
    // another section and finishes on its own time.)
    let peers = &text[..text.find("Health observers not bound").unwrap()];
    assert!(!peers.contains(fixture.name("history")), "{peers}");
    assert!(peers.contains(&format!("news path of {}", fixture.name("heard"))));
    assert!(!text.to_lowercase().contains("idle"));
    fixture.pile.close().unwrap();
}

#[test]
#[ignore = "uses a native graphics device to export the synthetic peer fixture"]
fn export_peers_fixture() {
    let directory = std::path::PathBuf::from(
        std::env::var_os("COLONY_FIXTURE_OUTPUT").expect("fixture output directory"),
    );
    let mut fixture = Fixture::new();
    let host = FixtureHost {
        observation: Rc::new(fixture.observe()),
        open: Rc::new(Cell::new(true)),
    };
    let mut pages = 0;
    GORBIE::NotebookConfig::new("Colony peers fixture")
        .without_editor()
        .capture(
            GORBIE::CaptureOptions {
                pixels_per_point: 1.5,
                settle_timeout: Duration::from_secs(5),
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
