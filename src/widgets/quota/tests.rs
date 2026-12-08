use std::rc::Rc;
use std::time::{Duration, Instant};

use ed25519_dalek::SigningKey;
use egui::epaint::Shape;
use triblespace::core::collection::{
    AdmissionPolicy, Collection, CollectionPolicy, CollectionStoreExt,
};
use triblespace::core::repo::pile::Pile;
use triblespace::prelude::*;

use super::*;
use crate::quota::{observation_fragment, Observation};
use crate::schemas::quota::{quota, DEFAULT_SCOPE_ID, PROVIDER_CLAUDE};
use crate::storage::CollectionRoutes;
use crate::viewer::{compose_hosted, Host, HostAction, Target};
use crate::widgets::storage::WorkspaceObservation;

#[test]
fn bounded_projection_preserves_account_window_bucket_and_equal_time_readings() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let signer = SigningKey::from_bytes(&[42; 32]);
    let mut pile = Pile::open_as(file.path(), signer.verifying_key()).unwrap();
    let collection = pile.collection("quota", open()).unwrap();
    let now = 1_790_000_000;
    let mut primary = reading("alpha-digest", now - 30_000, 30.0);
    primary.resets_at = now - 20_000;
    let mut over = reading("alpha-digest", now - 60, 104.5);
    over.resets_at = now + 600;
    let mut same_time = over.clone();
    same_time.used_percent = 71.0;
    same_time.host = "peer".into();
    let mut other_window = over.clone();
    other_window.window_secs = 7 * DAY as u64;
    let mut bucketed = over.clone();
    bucketed.bucket = Some("review".into());
    for reading in [
        primary,
        over,
        same_time,
        other_window,
        bucketed,
        reading("beta-digest", now - 60, 18.0),
        reading("future-digest", now + 60, 38.0),
    ] {
        publish(&mut pile, &signer, collection, reading);
    }
    let (mut fragment, event) =
        observation_fragment(&reading("alpha-digest", now - 121, 44.0)).unwrap();
    let unavailable: Blob<blobencodings::UTF8String> = "unpublished bucket label".to_blob();
    fragment += entity! {
        ExclusiveId::force_ref(&event) @ quota::bucket: unavailable.get_handle(),
    };
    pile.commit(collection, &signer, fragment).unwrap();
    let observed = observe(&mut pile, &signer, Some(collection));
    let view = observed.loaded_context().dataset(SourceKey::Quota).unwrap();
    let now = unix_to_tai_ns(now);
    let Projection::Ready(history) = project(view, now, DAY) else {
        panic!("the current observation should be readable");
    };
    assert_eq!(history.allowances.len(), 5);
    assert!(history
        .allowances
        .iter()
        .all(|group| !group.label.contains("-digest")));
    assert_eq!(
        history
            .allowances
            .iter()
            .filter(|group| group.key.bucket.is_some())
            .count(),
        2
    );
    let unavailable = history
        .allowances
        .iter()
        .find(|allowance| allowance.label.contains("label unavailable"))
        .unwrap();
    assert_eq!(unavailable.readings[0].used, [44.0]);
    assert_eq!(
        history
            .allowances
            .iter()
            .filter(|group| group.key.window == i128::from(7 * DAY) * SECOND)
            .count(),
        1
    );
    let main = history
        .allowances
        .iter()
        .find(|group| group.readings.len() == 3)
        .unwrap();
    let rows = &main.readings;
    assert!(rows[0].stale(now));
    assert!(rows[0].status(now).contains("reset since reading"));
    assert!(!rows[0].status(now).contains("resets in"));
    assert!(rows[1].at - rows[0].at > 7 * 3_600 * SECOND);
    assert_eq!(rows[1].at, rows[2].at);
    assert_ne!(rows[1].resets, rows[0].resets);
    let over = rows.iter().find(|reading| reading.used == [104.5]).unwrap();
    assert_eq!(over.amount(), "0% remaining");
    assert!(!over.stale(now));
    assert!(over.status(now).contains("resets in 10m"));
    let Projection::Ready(short) = project(view, now, 3_600) else {
        panic!("the shorter window should be readable");
    };
    assert_eq!(
        short
            .allowances
            .iter()
            .find(|group| group.key == main.key)
            .unwrap()
            .readings
            .len(),
        2
    );
    drop(observed);
    pile.close().unwrap();
}

#[test]
fn routed_dashboard_opens_quota_and_paints_recorded_points() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let signer = SigningKey::from_bytes(&[48; 32]);
    let mut pile = Pile::open_as(file.path(), signer.verifying_key()).unwrap();
    let now = tai_ns_to_unix(crate::clock::tai_nanoseconds_now().unwrap());
    let alternate = pile.collection("quota", open()).unwrap();
    publish(
        &mut pile,
        &signer,
        alternate,
        reading("alternate-digest", now - 240, 22.0),
    );

    let selected = pile
        .collection(
            "quota",
            CollectionPolicy::new(
                AdmissionPolicy::Open,
                AdmissionPolicy::direct(signer.verifying_key()),
            ),
        )
        .unwrap();
    publish(
        &mut pile,
        &signer,
        selected,
        reading("selected-digest", now - 3_500, 25.0),
    );
    publish(
        &mut pile,
        &signer,
        selected,
        reading("selected-digest", now - 240, 104.5),
    );
    let observed = observe(&mut pile, &signer, Some(selected));
    let exact = observed.loaded_context().dataset(SourceKey::Quota).unwrap();
    let Projection::Ready(history) = project(exact, unix_to_tai_ns(now), DAY) else {
        panic!("the selected route should supply the projection");
    };
    assert_eq!(
        history.allowances.len(),
        1,
        "another quota root must not contribute"
    );
    assert_eq!(history.allowances[0].readings.len(), 2);

    let frame = frame_containing(
        Target::Dashboard,
        observed,
        "104.5% used · 0% remaining · 4.5% over",
    );
    // The row names the allowance and its account alias once each.
    assert!(frame
        .text
        .iter()
        .any(|text| text.starts_with("Claude · 5h")));
    assert!(frame.text.iter().any(|text| text.starts_with("Account ")));
    assert!(frame
        .text
        .iter()
        .any(|text| text.contains("Blank periods have no readings")));
    assert!(!frame
        .text
        .iter()
        .any(|text| text.contains("selected-digest") || text.contains("alternate-digest")));
    assert_eq!(
        frame.dots.len(),
        2,
        "only the two recorded readings should be plotted"
    );
    assert!(frame.dots[0].x < frame.dots[1].x);
    assert!(
        frame.dots[0].y < frame.dots[1].y,
        "zero remaining should be below 75%"
    );

    let missing = observe(&mut pile, &signer, None);
    assert!(missing.loaded_context().missing_route(SourceKey::Quota));
    let frame = frame_containing(
        Target::Dashboard,
        missing,
        "Quota route missing from this workspace.",
    );
    assert!(frame.dots.is_empty());

    let denied = pile
        .collection(
            "quota",
            CollectionPolicy::new(
                AdmissionPolicy::direct(SigningKey::from_bytes(&[47; 32]).verifying_key()),
                AdmissionPolicy::Open,
            ),
        )
        .unwrap();
    let unavailable = observe(&mut pile, &signer, Some(denied));
    assert!(!unavailable.loaded_context().missing_route(SourceKey::Quota));
    let frame = frame_containing(
        Target::Dashboard,
        unavailable,
        "Quota collection unavailable.",
    );
    assert!(frame.dots.is_empty());

    let empty = pile.collection("empty-quota-fixture", open()).unwrap();
    let frame = frame_containing(
        Target::Quota,
        observe(&mut pile, &signer, Some(empty)),
        "No quota observations in this range.",
    );
    assert!(frame.dots.is_empty());
    pile.close().unwrap();
}

#[test]
fn explicitly_refuses_a_preview_with_more_values_than_it_can_safely_draw() {
    use triblespace::core::metadata;

    let file = tempfile::NamedTempFile::new().unwrap();
    let signer = SigningKey::from_bytes(&[50; 32]);
    let mut pile = Pile::open_as(file.path(), signer.verifying_key()).unwrap();
    let collection = pile.collection("quota", open()).unwrap();
    let now = 1_790_000_000;
    let (mut fragment, event) =
        observation_fragment(&reading("alpha-digest", now - 1, 10.0)).unwrap();
    let additional: Vec<_> = (0..=MAX_VALUES_PER_READING)
        .map(|value| value as f64)
        .collect();
    fragment += entity! {
        ExclusiveId::force_ref(&event) @
        quota::used_percent*: additional,
        metadata::tag: &crate::schemas::quota::KIND_QUOTA_OBSERVATION,
    };
    pile.commit(collection, &signer, fragment).unwrap();
    let observed = observe(&mut pile, &signer, Some(collection));
    let view = observed.loaded_context().dataset(SourceKey::Quota).unwrap();
    assert!(matches!(
        project(view, unix_to_tai_ns(now), DAY),
        Projection::TooManyReadings
    ));
    drop(observed);
    pile.close().unwrap();
}

#[test]
fn long_labels_stay_bounded_without_merging_native_allowances() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let signer = SigningKey::from_bytes(&[51; 32]);
    let mut pile = Pile::open_as(file.path(), signer.verifying_key()).unwrap();
    let collection = pile.collection("quota", open()).unwrap();
    let now = 1_790_000_000;
    let prefix = "é".repeat(20_000);
    for (suffix, used) in [("first", 12.0), ("second", 34.0)] {
        let mut input = reading("same-account", now - 1, used);
        input.bucket = Some(format!("{prefix}{suffix}"));
        publish(&mut pile, &signer, collection, input);
    }
    let unknown = ufoid();
    pile.commit(
        collection,
        &signer,
        entity! {
            &unknown @ metadata::name: format!("{prefix}provider"),
        },
    )
    .unwrap();
    let short = pile.put::<blobencodings::UTF8String, _>("café").unwrap();
    let observed = observe(&mut pile, &signer, Some(collection));
    let view = observed.loaded_context().dataset(SourceKey::Quota).unwrap();
    let Projection::Ready(history) = project(view, unix_to_tai_ns(now), DAY) else {
        panic!("long display labels must not reject otherwise usable readings");
    };
    assert_eq!(history.allowances.len(), 2);
    let a = &history.allowances[0];
    let b = &history.allowances[1];
    assert_ne!(a.key.bucket, b.key.bucket);
    assert_ne!(a.label, b.label);
    let mut used = vec![a.readings[0].used[0], b.readings[0].used[0]];
    used.sort_by(f64::total_cmp);
    assert_eq!(used, [12.0, 34.0]);
    for allowance in &history.allowances {
        assert!(allowance.label.contains("long label ["));
        assert!(allowance.label.len() < 128);
        assert!(!allowance.label.contains('é'));
    }
    let provider_label = allowance_label(
        view,
        GroupKey {
            provider: unknown.id,
            ..a.key
        },
    );
    assert!(provider_label.starts_with("long label ["));
    assert!(provider_label.len() < 128);
    assert!(!provider_label.contains('é'));
    // A short multibyte name remains complete; neither byte boundaries nor
    // a Unicode label require replacing the actual grouping identity.
    assert_eq!(display_text(view.reader, short).as_deref(), Some("café"));
    drop(observed);
    pile.close().unwrap();
}

#[test]
fn earlier_reading_click_changes_the_visible_native_observation() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let signer = SigningKey::from_bytes(&[52; 32]);
    let mut pile = Pile::open_as(file.path(), signer.verifying_key()).unwrap();
    let collection = pile.collection("quota", open()).unwrap();
    let now = 1_790_000_000;
    publish(
        &mut pile,
        &signer,
        collection,
        reading("account", now - 600, 20.0),
    );
    publish(
        &mut pile,
        &signer,
        collection,
        reading("account", now - 60, 80.0),
    );
    let observed = observe(&mut pile, &signer, Some(collection));
    let view = observed.loaded_context().dataset(SourceKey::Quota).unwrap();
    let now = unix_to_tai_ns(now);
    let Projection::Ready(history) = project(view, now, DAY) else {
        panic!("history")
    };
    let ctx = egui::Context::default();
    let (mut selected, mut inspected) = (None, None);
    let (mut allowance_page, mut reading_page) = (0, 0);
    let mut render = |events| {
        ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(900.0, 900.0))),
                events,
                ..Default::default()
            },
            |ui| {
                draw_history(
                    ui,
                    &history,
                    now,
                    &mut selected,
                    &mut allowance_page,
                    &mut inspected,
                    &mut reading_page,
                )
            },
        )
    };
    let first = render(vec![]);
    fn text_position(shape: &Shape, wanted: &str) -> Option<Pos2> {
        match shape {
            Shape::Text(text) if text.galley.text() == wanted => {
                Some(text.pos + text.galley.size() * 0.5)
            }
            Shape::Vec(shapes) => shapes.iter().find_map(|s| text_position(s, wanted)),
            _ => None,
        }
    }
    let button = first
        .shapes
        .iter()
        .find_map(|s| text_position(&s.shape, "Earlier reading"))
        .expect("actual Earlier reading button");
    let mut before = Frame::default();
    for shape in &first.shapes {
        before.visit(&shape.shape);
    }
    // The inspected reading's own line, not the row's strip above, which
    // always shows the latest reading.
    let inspected_line = |s: &String, used: &str| s.starts_with(&format!("{used} used  ·  "));
    assert!(before.text.iter().any(|s| inspected_line(s, "80%")));
    for pressed in [true, false] {
        let output = render(vec![
            egui::Event::PointerMoved(button),
            egui::Event::PointerButton {
                pos: button,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::default(),
            },
        ]);
        if !pressed {
            let mut after = Frame::default();
            for shape in &output.shapes {
                after.visit(&shape.shape);
            }
            assert!(after.text.iter().any(|s| inspected_line(s, "20%")));
            assert!(!after.text.iter().any(|s| inspected_line(s, "80%")));
        }
    }
    drop(render);
    assert_eq!(inspected, Some(history.allowances[0].readings[0].at));
    drop(observed);
    pile.close().unwrap();
}

/// The navigation under the chart fits the panel at a narrow width: no part
/// of it extends past the panel's right edge (Astra, on the 390 pt capture
/// of 7796c5bb, where "Later reading" sat past it). At a wide width it stays
/// one row.
#[test]
fn reading_navigation_stays_inside_a_narrow_panel() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let signer = SigningKey::from_bytes(&[55; 32]);
    let mut pile = Pile::open_as(file.path(), signer.verifying_key()).unwrap();
    let collection = pile.collection("quota", open()).unwrap();
    let now = 1_790_000_000;
    for (at, used) in [(now - 900, 10.0), (now - 600, 20.0), (now - 60, 80.0)] {
        publish(&mut pile, &signer, collection, reading("account", at, used));
    }
    let observed = observe(&mut pile, &signer, Some(collection));
    let view = observed.loaded_context().dataset(SourceKey::Quota).unwrap();
    let now = unix_to_tai_ns(now);
    let Projection::Ready(history) = project(view, now, DAY) else {
        panic!("history")
    };
    // Inspect the middle reading, so both buttons are enabled.
    let middle = history.allowances[0].readings[1].at;
    // The right edge of each navigation text and of the panel it is drawn in.
    let layout = |width: f32| {
        let ctx = egui::Context::default();
        // Selected up front: with no selection, draw_history selects the
        // first allowance and forgets the inspected reading.
        let (mut selected, mut inspected) = (Some(history.allowances[0].key), Some(middle));
        let (mut allowance_page, mut reading_page) = (0, 0);
        let mut panel = Rect::NOTHING;
        let output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(
                    Pos2::ZERO,
                    egui::vec2(1_000.0, 1_200.0),
                )),
                ..Default::default()
            },
            |ui| {
                ui.scope(|ui| {
                    ui.set_max_width(width);
                    panel = ui.max_rect();
                    draw_history(
                        ui,
                        &history,
                        now,
                        &mut selected,
                        &mut allowance_page,
                        &mut inspected,
                        &mut reading_page,
                    );
                });
            },
        );
        let find = |wanted: &str| {
            output
                .shapes
                .iter()
                .find_map(|s| text_rect(&s.shape, wanted))
                .unwrap_or_else(|| panic!("{wanted:?} is drawn"))
        };
        let stamp = utc(middle, "%d %b %Y %H:%M:%S");
        (
            panel,
            find("Earlier reading"),
            find(&stamp),
            find("Later reading"),
        )
    };
    let padding = egui::Style::default().spacing.button_padding.x;
    for width in [240.0, 300.0, 366.0] {
        let (panel, earlier, stamp, later) = layout(width);
        for (name, rect, pad) in [
            ("Earlier reading", earlier, padding),
            ("the time", stamp, 0.0),
            ("Later reading", later, padding),
        ] {
            assert!(
                rect.right() + pad <= panel.right() + 0.5,
                "at {width} pt {name} ends at {} past the panel's {}",
                rect.right() + pad,
                panel.right()
            );
        }
    }
    let (_, earlier, stamp, later) = layout(900.0);
    assert_eq!(earlier.center().y, later.center().y, "one row when it fits");
    assert_eq!(earlier.center().y, stamp.center().y, "one row when it fits");
    drop(observed);
    pile.close().unwrap();
}

/// Where a text shape with exactly this text is drawn.
fn text_rect(shape: &Shape, wanted: &str) -> Option<Rect> {
    match shape {
        Shape::Text(text) if text.galley.text() == wanted => {
            Some(Rect::from_min_size(text.pos, text.galley.size()))
        }
        Shape::Vec(shapes) => shapes.iter().find_map(|s| text_rect(s, wanted)),
        _ => None,
    }
}

fn reading(account: &str, observed_at: i64, used_percent: f64) -> Observation {
    Observation {
        provider: PROVIDER_CLAUDE,
        account: account.into(),
        window_secs: 5 * 3_600,
        used_percent,
        resets_at: observed_at + 3_600,
        observed_at,
        host: "fixture".into(),
        bucket: None,
    }
}

fn open() -> CollectionPolicy {
    CollectionPolicy::new(AdmissionPolicy::Open, AdmissionPolicy::Open)
}

fn publish(
    pile: &mut Pile,
    signer: &SigningKey,
    collection: Collection<blobencodings::SimpleArchive>,
    reading: Observation,
) {
    let (fragment, _) = observation_fragment(&reading).unwrap();
    pile.commit(collection, signer, fragment).unwrap();
}

fn observe(
    pile: &mut Pile,
    signer: &SigningKey,
    collection: Option<Collection<blobencodings::SimpleArchive>>,
) -> WorkspaceObservation {
    // Read what the Quota writer leaves behind: its upkeep after a commit
    // publishes the fact attachments the routed view reads.
    if let Some(collection) = collection {
        pollster::block_on(crate::storage::ensure_downstream(pile, collection, signer)).unwrap();
    }
    let routes = collection
        .into_iter()
        .map(|collection| (DEFAULT_SCOPE_ID, collection.handle()))
        .collect::<CollectionRoutes>();
    pollster::block_on(WorkspaceObservation::observe(pile, signer, &routes)).unwrap()
}

#[derive(Clone)]
struct DataHost(Rc<WorkspaceObservation>);

impl Host for DataHost {
    fn with_context(
        &self,
        ctx: &mut CardCtx<'_>,
        render: impl FnOnce(
            &mut CardCtx<'_>,
            WidgetContext<'_>,
            u64,
            &mut dyn FnMut(HostAction) -> Result<(), String>,
        ),
    ) {
        ctx.set_default_section_open(true);
        render(ctx, self.0.loaded_context(), 0, &mut |_| {
            panic!("quota is read-only")
        });
    }
}

#[derive(Default)]
struct Frame {
    text: Vec<String>,
    dots: Vec<Pos2>,
    /// Filled rectangles in the accent: meter segments lit past even pace.
    accent_rects: usize,
}

impl Frame {
    fn visit(&mut self, shape: &Shape) {
        match shape {
            Shape::Text(text) => self.text.push(text.galley.text().to_owned()),
            Shape::Circle(circle)
                if circle.radius == 3.0 && circle.fill == GORBIE::themes::button_light_on() =>
            {
                self.dots.push(circle.center);
            }
            Shape::Rect(rect) if rect.fill == GORBIE::themes::button_light_on() => {
                self.accent_rects += 1;
            }
            Shape::Vec(shapes) => shapes.iter().for_each(|shape| self.visit(shape)),
            _ => {}
        }
    }
}

fn frame_containing(target: Target, observation: WorkspaceObservation, expected: &str) -> Frame {
    let ctx = egui::Context::default();
    let host = DataHost(Rc::new(observation));
    let mut notebook = GORBIE::NotebookConfig::new("Data quota control")
        .without_editor()
        .embedded(&ctx, move |nb| {
            nb.view(|ctx| {
                ctx.label("Workspace selector");
            });
            compose_hosted(nb, target, host.clone());
        });
    ctx.style_mut(|style| style.animation_time = 0.0);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(
                    Pos2::ZERO,
                    egui::vec2(1_200.0, 1_800.0),
                )),
                ..Default::default()
            },
            |ui| notebook.show(ui, None),
        );
        let mut frame = Frame::default();
        for shape in output.shapes {
            frame.visit(&shape.shape);
        }
        if frame.text.iter().any(|text| text.contains(expected)) {
            return frame;
        }
        assert!(
            Instant::now() < deadline,
            "missing {expected:?} from {:?}",
            frame.text
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A commit whose payload is not here: the routed Quota view still shows
/// the resident readings and names the missing foundation, and a range that
/// holds nothing resident is not presented as an empty history.
#[test]
fn a_stranded_foundation_shows_what_is_here_and_never_an_empty_history() {
    use triblespace::core::collection::{
        empty_metadata_handle, CollectionCommit, CollectionRecord, CollectionStore,
    };
    use triblespace::prelude::inlineencodings::Handle;

    fn strand(
        pile: &mut Pile,
        signer: &SigningKey,
        collection: Collection<blobencodings::SimpleArchive>,
    ) -> String {
        let withheld: Blob<blobencodings::SimpleArchive> =
            observation_fragment(&reading("withheld-digest", 1_790_000_000, 12.0))
                .unwrap()
                .0
                .into_facts()
                .to_blob();
        pile.insert(CollectionRecord::Commit(CollectionCommit::sign(
            signer,
            collection.handle(),
            Handle::<blobencodings::SimpleArchive>::to_hash(withheld.get_handle()),
            empty_metadata_handle(),
        )))
        .unwrap();
        hex::encode(withheld.get_handle().raw)
    }

    let file = tempfile::NamedTempFile::new().unwrap();
    let signer = SigningKey::from_bytes(&[51; 32]);
    let mut pile = Pile::open_as(file.path(), signer.verifying_key()).unwrap();
    let now = tai_ns_to_unix(crate::clock::tai_nanoseconds_now().unwrap());
    let collection = pile.collection("quota", open()).unwrap();
    publish(
        &mut pile,
        &signer,
        collection,
        reading("resident-digest", now - 240, 33.0),
    );
    let away = strand(&mut pile, &signer, collection);
    let observed = observe(&mut pile, &signer, Some(collection));
    let context = observed.loaded_context();
    assert!(!context.missing_route(SourceKey::Quota));
    let view = context.dataset(SourceKey::Quota).unwrap();
    assert!(
        view.notes.iter().any(|note| note.contains(&away)),
        "{:?}",
        view.notes
    );
    assert!(observed.partial_notes().any(|note| note.contains(&away)));
    let Projection::Ready(history) = project(view, unix_to_tai_ns(now), DAY) else {
        panic!("the resident reading should be readable");
    };
    assert_eq!(history.allowances.len(), 1);
    let frame = frame_containing(Target::Quota, observed, "Showing what is here");
    assert!(frame.text.iter().any(|text| text.contains(&away)));

    let lonely = pile.collection("stranded-quota-fixture", open()).unwrap();
    let away = strand(&mut pile, &signer, lonely);
    let observed = observe(&mut pile, &signer, Some(lonely));
    let frame = frame_containing(
        Target::Quota,
        observed,
        "No quota observations here in this range; some could not be loaded.",
    );
    assert!(frame.text.iter().any(|text| text.contains(&away)));
    assert!(!frame
        .text
        .iter()
        .any(|text| text == "No quota observations in this range."));
    pile.close().unwrap();
}

#[test]
fn codex_and_gemini_project_alongside_claude_without_leaking_digests() {
    use crate::schemas::quota::{PROVIDER_CODEX, PROVIDER_GEMINI};
    let file = tempfile::NamedTempFile::new().unwrap();
    let signer = SigningKey::from_bytes(&[52; 32]);
    let mut pile = Pile::open_as(file.path(), signer.verifying_key()).unwrap();
    let collection = pile.collection("quota", open()).unwrap();
    let now = 1_795_970_000;
    for obs in [
        Observation {
            provider: PROVIDER_CLAUDE,
            account: "claude-secret-digest".into(),
            window_secs: 604_800,
            used_percent: 10.0,
            resets_at: now + 5 * DAY,
            observed_at: now - 60,
            host: "sky".into(),
            bucket: None,
        },
        Observation {
            provider: PROVIDER_CODEX,
            account: "codex-home-a-digest".into(),
            window_secs: 604_800,
            used_percent: 6.0,
            resets_at: now + 6 * DAY,
            observed_at: now - 60,
            host: "sky".into(),
            bucket: Some("codex".into()),
        },
        Observation {
            provider: PROVIDER_CODEX,
            account: "codex-home-b-digest".into(),
            window_secs: 604_800,
            used_percent: 54.0,
            resets_at: now + 2 * DAY,
            observed_at: now - 60,
            host: "stars".into(),
            bucket: Some("codex".into()),
        },
        Observation {
            provider: PROVIDER_GEMINI,
            account: "gemini-secret-digest".into(),
            window_secs: 18_000,
            used_percent: 11.1261,
            resets_at: now + 5_533,
            observed_at: now - 30,
            host: "sky".into(),
            bucket: Some("gemini-5h".into()),
        },
        Observation {
            provider: PROVIDER_GEMINI,
            account: "gemini-secret-digest".into(),
            window_secs: 604_800,
            used_percent: 20.808196,
            resets_at: now + 326_641,
            observed_at: now - 30,
            host: "sky".into(),
            bucket: Some("gemini-weekly".into()),
        },
    ] {
        publish(&mut pile, &signer, collection, obs);
    }
    let observed = observe(&mut pile, &signer, Some(collection));
    let view = observed.loaded_context().dataset(SourceKey::Quota).unwrap();
    let Projection::Ready(history) = project(view, unix_to_tai_ns(now), DAY) else {
        panic!("projection should be ready");
    };
    assert_eq!(history.allowances.len(), 5);
    assert!(history
        .allowances
        .iter()
        .all(|a| !a.label.contains("secret-digest") && !a.label.contains("home-")));
    assert!(history.allowances.iter().any(
        |a| a.label.starts_with("Claude · Account ") && a.label.ends_with(" · 7d · No bucket")
    ));
    assert_eq!(
        history
            .allowances
            .iter()
            .filter(
                |a| a.label.starts_with("Codex · Account ") && a.label.ends_with(" · 7d · codex")
            )
            .count(),
        2
    );
    assert!(history.allowances.iter().any(
        |a| a.label.starts_with("Gemini · Account ") && a.label.ends_with(" · 5h · gemini-5h")
    ));
    assert!(history
        .allowances
        .iter()
        .any(|a| a.label.starts_with("Gemini · Account ")
            && a.label.ends_with(" · 7d · gemini-weekly")));
    drop(observed);
    pile.close().unwrap();
}

/// Synthetic allowances at `now` (unix seconds): one over pace, one under,
/// one stale, in three providers and two window lengths.
fn paced_fixture(now: i64) -> Vec<Observation> {
    use crate::schemas::quota::{PROVIDER_CODEX, PROVIDER_GEMINI};
    vec![
        // 3 of 7 days elapsed (42.9%), 70% used: over pace.
        Observation {
            provider: PROVIDER_CLAUDE,
            account: "synthetic-claude".into(),
            window_secs: 7 * DAY as u64,
            used_percent: 70.0,
            resets_at: now + 4 * DAY,
            observed_at: now - 600,
            host: "fixture".into(),
            bucket: None,
        },
        // 2 of 7 days elapsed (28.6%), 10% used: under pace.
        Observation {
            provider: PROVIDER_CODEX,
            account: "synthetic-codex".into(),
            window_secs: 7 * DAY as u64,
            used_percent: 10.0,
            resets_at: now + 5 * DAY,
            observed_at: now - 900,
            host: "fixture".into(),
            bucket: Some("codex".into()),
        },
        // Seven hours old: stale, so its pace is unknown.
        Observation {
            provider: PROVIDER_GEMINI,
            account: "synthetic-gemini".into(),
            window_secs: 5 * 3_600,
            used_percent: 40.0,
            resets_at: now + 3_600,
            observed_at: now - 7 * 3_600,
            host: "fixture".into(),
            bucket: Some("gemini-5h".into()),
        },
    ]
}

#[test]
fn rows_state_pace_in_words_and_show_each_account_once() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let signer = SigningKey::from_bytes(&[53; 32]);
    let mut pile = Pile::open_as(file.path(), signer.verifying_key()).unwrap();
    let collection = pile.collection("quota", open()).unwrap();
    let now = tai_ns_to_unix(crate::clock::tai_nanoseconds_now().unwrap());
    for reading in paced_fixture(now) {
        publish(&mut pile, &signer, collection, reading);
    }
    let frame = frame_containing(
        Target::Quota,
        observe(&mut pile, &signer, Some(collection)),
        "pace unknown · the last reading is older than 6h",
    );
    let has = |wanted: &str| frame.text.iter().any(|text| text.contains(wanted));
    // 70% used at 42.8% elapsed (three days less ten minutes of seven).
    assert!(has("27.2 pp over even pace at the "), "{:?}", frame.text);
    assert!(has(
        " reading: 70% used, 42.8% of the window elapsed · at that rate, runs out about"
    ));
    // 10% used at 28.4% elapsed.
    assert!(has("18.4 pp under even pace at the "), "{:?}", frame.text);
    // The strip's marks and its gap, on the same scale.
    for label in ["70% used", "42.8% elapsed", "10% used", "28.4% elapsed"] {
        assert!(
            frame.text.iter().any(|text| text == label),
            "{label}: {:?}",
            frame.text
        );
    }
    assert!(frame
        .text
        .iter()
        .any(|text| text == "27.2 pp over even pace"));
    assert!(frame
        .text
        .iter()
        .any(|text| text == "18.4 pp under even pace"));
    // A stale reading draws no comparison as if it were current.
    assert!(!has("40% used"), "{:?}", frame.text);
    assert!(has("30% left"), "the remaining quota is the readout");
    // ...and only the readout: the sentence beside it does not repeat it.
    assert!(
        !frame
            .text
            .iter()
            .any(|text| text.contains("pace") && text.contains("% left")),
        "{:?}",
        frame.text
    );
    assert!(has("even pace"), "the chart labels its even-spending guide");
    // The account alias appears once per allowance, never again inside a
    // repeated full label (Sol's critique of the 48.2 card).
    let accounts = frame
        .text
        .iter()
        .filter(|text| text.contains("Account "))
        .collect::<Vec<_>>();
    assert_eq!(accounts.len(), 3, "{accounts:?}");
    assert!(accounts.iter().all(|text| text.starts_with("Account ")));
    let over_accents = frame.accent_rects;

    let calm = pile.collection("calm-quota", open()).unwrap();
    publish(&mut pile, &signer, calm, paced_fixture(now)[1].clone());
    let frame = frame_containing(
        Target::Quota,
        observe(&mut pile, &signer, Some(calm)),
        "18.4 pp under even pace at the ",
    );
    // The frame's chrome has its own accent marks; over pace adds the span
    // of usage past the elapsed mark (70% used against 42.8% elapsed).
    assert!(
        over_accents > frame.accent_rects,
        "over pace fills its excess in the accent: {over_accents} vs {} under pace",
        frame.accent_rects
    );
    pile.close().unwrap();
}

/// Astra's case through the card: a 5h window read an hour ago at 50%
/// elapsed with 60% used. The window is now 70% through, but the row says
/// what the reading says: 10 pp over even pace, at that reading.
#[test]
fn the_row_compares_at_the_reading_not_at_now() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let signer = SigningKey::from_bytes(&[55; 32]);
    let mut pile = Pile::open_as(file.path(), signer.verifying_key()).unwrap();
    let collection = pile.collection("quota", open()).unwrap();
    let now = tai_ns_to_unix(crate::clock::tai_nanoseconds_now().unwrap());
    let observed = now - 3_600;
    publish(
        &mut pile,
        &signer,
        collection,
        Observation {
            provider: PROVIDER_CLAUDE,
            account: "synthetic-five-hour".into(),
            window_secs: 5 * 3_600,
            used_percent: 60.0,
            resets_at: observed + 9_000,
            observed_at: observed,
            host: "fixture".into(),
            bucket: None,
        },
    );
    let frame = frame_containing(
        Target::Quota,
        observe(&mut pile, &signer, Some(collection)),
        "10 pp over even pace at the ",
    );
    let exact = |wanted: &str| frame.text.iter().any(|text| text == wanted);
    assert!(
        exact("60% used") && exact("50% elapsed"),
        "{:?}",
        frame.text
    );
    assert!(exact("10 pp over even pace · on pace") || exact("10 pp over even pace"));
    assert!(
        !frame.text.iter().any(|text| text.contains("70%")),
        "{:?}",
        frame.text
    );
    pile.close().unwrap();
}

/// Usage exactly at even pace says so, with no direction.
#[test]
fn a_row_at_even_pace_says_so() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let signer = SigningKey::from_bytes(&[56; 32]);
    let mut pile = Pile::open_as(file.path(), signer.verifying_key()).unwrap();
    let collection = pile.collection("quota", open()).unwrap();
    let now = tai_ns_to_unix(crate::clock::tai_nanoseconds_now().unwrap());
    // 2.5h of a 5h window gone when read: 50% elapsed, 50% used.
    publish(
        &mut pile,
        &signer,
        collection,
        Observation {
            provider: PROVIDER_CLAUDE,
            account: "synthetic-even".into(),
            window_secs: 5 * 3_600,
            used_percent: 50.0,
            resets_at: now - 60 + 9_000,
            observed_at: now - 60,
            host: "fixture".into(),
            bucket: None,
        },
    );
    let frame = frame_containing(
        Target::Quota,
        observe(&mut pile, &signer, Some(collection)),
        "on pace, at even pace at the ",
    );
    assert!(frame.text.iter().any(|text| text == "at even pace"));
    assert!(!frame
        .text
        .iter()
        .any(|text| text.contains(" pp over") || text.contains(" pp under")));
    pile.close().unwrap();
}

#[test]
fn mark_labels_slide_apart_at_edges_and_never_overlap() {
    let (min, max) = (0.0_f32, 360.0_f32);
    let cases = [
        // Far apart: each beside its own mark.
        (100.0, 60.0, 200.0, 70.0),
        // Nearly equal in the middle.
        (180.0, 60.0, 181.0, 70.0),
        // Both near zero, both near the right edge.
        (2.0, 60.0, 5.0, 70.0),
        (355.0, 60.0, 359.0, 70.0),
        // Equal at either edge.
        (0.0, 60.0, 0.0, 70.0),
        (360.0, 60.0, 360.0, 70.0),
    ];
    for (left_mark, left_width, right_mark, right_width) in cases {
        let (left, right) = place_pair(left_mark, left_width, right_mark, right_width, min, max);
        assert!(
            left >= min && right + right_width <= max,
            "{left_mark} {right_mark}"
        );
        assert!(
            left + left_width + LABEL_GAP <= right + 0.001,
            "{left_mark} {right_mark}"
        );
    }
    // Far apart, the labels hug their marks.
    let (left, right) = place_pair(100.0, 60.0, 200.0, 70.0, min, max);
    assert_eq!(left + 60.0 + LABEL_PAD, 100.0);
    assert_eq!(right, 200.0 + LABEL_PAD);
}

/// Renders the card the way a host does, but with the column narrowed, as a
/// layout stress test (Sol: 390 pt beside the Mac's 768 pt minimum).
#[derive(Clone)]
struct NarrowHost(Rc<WorkspaceObservation>, f32);

impl Host for NarrowHost {
    fn with_context(
        &self,
        ctx: &mut CardCtx<'_>,
        render: impl FnOnce(
            &mut CardCtx<'_>,
            WidgetContext<'_>,
            u64,
            &mut dyn FnMut(HostAction) -> Result<(), String>,
        ),
    ) {
        ctx.set_default_section_open(true);
        let width = self.1;
        ctx.scope(|ctx| {
            ctx.ui_mut().set_max_width(width);
            render(ctx, self.0.loaded_context(), 0, &mut |_| {
                panic!("quota is read-only")
            });
        });
    }
}

/// Synthetic history for the screenshots: the paced fixture's 7-day Claude
/// window (it reset three days ago and resets again in four), readings every
/// three hours with an eight-hour gap in the earlier window, plus the paced
/// fixture's latest readings.
fn capture_fixture(now: i64) -> Vec<Observation> {
    let mut rows = paced_fixture(now);
    // An extreme: 93% used with 16 hours of a week left, on pace.
    rows.push(Observation {
        provider: crate::schemas::quota::PROVIDER_CODEX,
        account: "synthetic-codex-b".into(),
        window_secs: 7 * DAY as u64,
        used_percent: 93.0,
        resets_at: now + 16 * 3_600,
        observed_at: now - 300,
        host: "fixture".into(),
        bucket: Some("codex".into()),
    });
    // Astra's case: a 5h window read an hour ago at 50% elapsed, 60% used.
    rows.push(Observation {
        provider: PROVIDER_CLAUDE,
        account: "synthetic-claude".into(),
        window_secs: 5 * 3_600,
        used_percent: 60.0,
        resets_at: now - 3_600 + 9_000,
        observed_at: now - 3_600,
        host: "fixture".into(),
        bucket: Some("five-hour".into()),
    });
    // Exactly even: 50% used at 50% elapsed.
    rows.push(Observation {
        provider: crate::schemas::quota::PROVIDER_GEMINI,
        account: "synthetic-gemini-b".into(),
        window_secs: 5 * 3_600,
        used_percent: 50.0,
        resets_at: now - 120 + 9_000,
        observed_at: now - 120,
        host: "fixture".into(),
        bucket: Some("gemini-5h".into()),
    });
    // Both marks at the left edge: 1% used at 3% elapsed.
    rows.push(Observation {
        provider: crate::schemas::quota::PROVIDER_GEMINI,
        account: "synthetic-gemini-c".into(),
        window_secs: 7 * DAY as u64,
        used_percent: 1.0,
        resets_at: now - 60 + 7 * DAY - 18_144,
        observed_at: now - 60,
        host: "fixture".into(),
        bucket: Some("gemini-week".into()),
    });
    // Used up before the reset: 100% at 80% elapsed.
    rows.push(Observation {
        provider: crate::schemas::quota::PROVIDER_CODEX,
        account: "synthetic-codex-c".into(),
        window_secs: 5 * 3_600,
        used_percent: 100.0,
        resets_at: now - 300 + 3_600,
        observed_at: now - 300,
        host: "fixture".into(),
        bucket: Some("codex-5h".into()),
    });
    let reset = now - 3 * DAY;
    let mut at = now - 7 * DAY + 3_600;
    while at < now - 1_200 {
        let gap = (now - 4 * DAY..now - 4 * DAY + 8 * 3_600).contains(&at);
        if !gap {
            let (start, resets_at) = if at < reset {
                (reset - 7 * DAY, reset)
            } else {
                (reset, reset + 7 * DAY)
            };
            let elapsed = (at - start) as f64 / (7 * DAY) as f64;
            // Spending a little faster than even, with some texture.
            let used = (100.0 * elapsed * 1.6 + 4.0 * ((at / 10_800) % 3) as f64).min(100.0);
            rows.push(Observation {
                provider: PROVIDER_CLAUDE,
                account: "synthetic-claude".into(),
                window_secs: 7 * DAY as u64,
                used_percent: (used * 10.0).round() / 10.0,
                resets_at,
                observed_at: at,
                host: "fixture".into(),
                bucket: None,
            });
        }
        at += 3 * 3_600;
    }
    rows
}

/// Writes PNGs of the card from synthetic rows to $QUOTA_CAPTURE_DIR, at
/// the Mac's 768 pt column and narrowed to 390 pt. Needs a GPU adapter, so
/// it runs only when asked: `cargo test ... capture_quota_card -- --ignored`.
#[test]
#[ignore]
fn capture_quota_card() {
    let dir = std::path::PathBuf::from(std::env::var("QUOTA_CAPTURE_DIR").unwrap());
    std::fs::create_dir_all(&dir).unwrap();
    let file = tempfile::NamedTempFile::new().unwrap();
    let signer = SigningKey::from_bytes(&[54; 32]);
    let mut pile = Pile::open_as(file.path(), signer.verifying_key()).unwrap();
    let collection = pile.collection("quota", open()).unwrap();
    let now = tai_ns_to_unix(crate::clock::tai_nanoseconds_now().unwrap());
    for reading in capture_fixture(now) {
        publish(&mut pile, &signer, collection, reading);
    }
    let observation = Rc::new(observe(&mut pile, &signer, Some(collection)));
    for (name, width) in [("768", 768.0_f32), ("390", 390.0), ("320", 320.0)] {
        let host = NarrowHost(observation.clone(), width);
        let mut written = 0;
        GORBIE::NotebookConfig::new(format!("quota capture {name}"))
            .capture(
                GORBIE::CaptureOptions {
                    pixels_per_point: 1.0,
                    settle_timeout: Duration::from_millis(3_000),
                },
                move |nb| compose_hosted(nb, Target::Quota, host.clone()),
                |image| {
                    let path = dir.join(format!(
                        "quota-{name}-card{}-tile{}.png",
                        image.card_index, image.tile_index
                    ));
                    std::fs::write(&path, &image.bytes)?;
                    written += 1;
                    Ok(())
                },
            )
            .unwrap();
        assert!(written > 0);
    }
    drop(observation);
    pile.close().unwrap();
}
