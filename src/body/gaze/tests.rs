//! The loop against a mock world: a textured sphere at infinity drawn through
//! the live Wireless calibration carried onto a 320x180 view, and a head that
//! falls short of its targets the way pisib-patod measured the real one.

use super::*;
use crate::body::{text_handle, TextHandle};
use crate::schemas::body::{camera_frame, capture, KIND_CAPTURE};
use soma_client::camera_model::View;
use std::cell::{Cell, RefCell};
use std::fs::{self, File};
use std::sync::atomic::{AtomicU64, Ordering};
use triblespace::prelude::inlineencodings::{F64, U256BE};

/// The calibration Soma served on 8 Dec 2026 for the Wireless's 1280x720 frames.
const LIVE: &str = r#"{"width":1280,"height":720,"fx":834.0865177702794,"fy":834.6157869143376,"cx":633.8233582611255,"cy":373.1766549139831,"distortion":[-1.4652320301298614,0.6542714131667414,0.012147809271745047,-0.002677286460143648,0.3035939941825349,-1.4300809080461876,0.570024082887235,0.3567299243352951,0.003057363348400015,0.0003357614008682464,-0.009897126394310923,-0.002050919484589521],"source":"Pollen daemon /api/camera/specs (wireless), at 3840x2592; frames show its 384,432,3072,1728 at 1280x720"}"#;

fn calibration() -> CameraCalibration {
    let live: CameraCalibration = serde_json::from_str(LIVE).unwrap();
    let small = live.on_view(
        View {
            x: 0.0,
            y: 0.0,
            width: 1280.0,
            height: 720.0,
        },
        320,
        180,
        "live wireless calibration at 320x180 (test)".to_owned(),
    );
    small.validate().unwrap();
    small
}

fn hash(i: i64, j: i64, seed: u64) -> f64 {
    let mut z = (i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ (j as u64).wrapping_mul(0xC2B2_AE3D_27D4_EB4F)
        ^ seed.wrapping_mul(0x1656_67B1_9E37_79F9);
    z ^= z >> 30;
    z = z.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z ^= z >> 27;
    z = z.wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    (z >> 11) as f64 / (1u64 << 53) as f64
}

/// Smooth value noise over azimuth and elevation: no two places alike.
fn noise(a: f64, e: f64, cell: f64, seed: u64) -> f64 {
    let (x, y) = (a / cell, e / cell);
    let (i, j) = (x.floor() as i64, y.floor() as i64);
    let s = |t: f64| t * t * (3.0 - 2.0 * t);
    let (fx, fy) = (s(x - x.floor()), s(y - y.floor()));
    let top = hash(i, j, seed) * (1.0 - fx) + hash(i + 1, j, seed) * fx;
    let bottom = hash(i, j + 1, seed) * (1.0 - fx) + hash(i + 1, j + 1, seed) * fx;
    top * (1.0 - fy) + bottom * fy
}

/// Brightness of the scene in world direction `d`.
fn scene(d: [f64; 3], seed: u64) -> u8 {
    let azimuth = d[1].atan2(d[0]);
    let elevation = d[2].atan2(d[0].hypot(d[1]));
    let v = 0.65 * noise(azimuth, elevation, 0.03, seed)
        + 0.35 * noise(azimuth, elevation, 0.011, seed ^ 7);
    (30.0 + 195.0 * v).round() as u8
}

fn rotate(pose: &Pose, r: [f64; 3]) -> [f64; 3] {
    let mut out = [0.0; 3];
    for (i, o) in out.iter_mut().enumerate() {
        *o = (0..3).map(|j| pose[i][j] * r[j]).sum();
    }
    out
}

/// A world, a head and an eye in one.
struct World {
    calibration: CameraCalibration,
    head: Cell<Pose>,
    seq: Cell<u64>,
    /// Fraction of a commanded yaw / pitch change that happens.
    realise: [f64; 2],
    /// Pitch dragged down per radian of realised yaw.
    drag: f64,
    /// Changes under this on an axis do not happen at all.
    deadband: f64,
    commanded: RefCell<Vec<(Pose, Pose)>>,
    /// Scene seed of the first frame, then of every later one.
    seeds: (u64, u64),
    flat: bool,
    /// Frames are this size regardless of the calibration (0 = calibration's).
    frame_size: (u32, u32),
    body_yaw: Option<f64>,
    /// `(z, floor)`: with the head lower than `z` metres, its pitch cannot go
    /// below `floor` radians (pitch is positive down): a head that does not
    /// follow a pitch-up from one pose and does from another. On 8 Dec 2026
    /// the live head at z -0.006 settled near +2° on some pitch-ups and
    /// reached -10° on others from the same pose, with its legs short of
    /// their targets when it stopped (pisib-patod); the cause is not known
    /// and need not be z. The fixture only needs some pose that blocks.
    pitch_floor: Option<(f64, f64)>,
}

impl World {
    fn new(start: Pose) -> Self {
        Self {
            calibration: calibration(),
            head: Cell::new(start),
            seq: Cell::new(0),
            realise: [0.7, 0.6],
            drag: 0.15,
            deadband: 0.012,
            commanded: RefCell::new(Vec::new()),
            seeds: (11, 11),
            flat: false,
            frame_size: (0, 0),
            body_yaw: Some(0.0),
            pitch_floor: None,
        }
    }

    fn render(&self) -> EyeFrame {
        let seq = self.seq.get();
        self.seq.set(seq + 1);
        let seed = if seq == 0 { self.seeds.0 } else { self.seeds.1 };
        let pose = self.head.get();
        let (w, h) = match self.frame_size {
            (0, 0) => (self.calibration.width, self.calibration.height),
            size => size,
        };
        let image = image::GrayImage::from_fn(w, h, |u, v| {
            if self.flat {
                return image::Luma([128]);
            }
            let value = geometry::head_ray(&self.calibration, [u as f64, v as f64])
                .map(|ray| scene(rotate(&pose, ray), seed))
                .unwrap_or(0);
            image::Luma([value])
        });
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 90)
            .encode_image(&image)
            .unwrap();
        EyeFrame {
            bytes: Bytes::from_source(jpeg),
            mime: "image/jpeg".to_owned(),
            stamp: Some(FrameStamp {
                epoch: 3,
                seq,
                capture_unix_ns: 1_796_000_000_000_000_000 + seq as i64 * 33_000_000,
                capture_mono_ns: 5_000_000_000 + seq * 33_000_000,
            }),
            taken_at: clock::point_now().unwrap(),
        }
    }
}

impl Eye for World {
    fn calibration(&self) -> Result<CameraCalibration> {
        Ok(self.calibration.clone())
    }
    fn frame(&self) -> Result<EyeFrame> {
        Ok(self.render())
    }
    fn fresh_frame(&self) -> Result<EyeFrame> {
        Ok(self.render())
    }
}

impl Head for World {
    fn pose(&self) -> Result<HeadReading> {
        let pose = self.head.get();
        Ok(HeadReading {
            pose,
            body_yaw: self.body_yaw,
            state: serde_json::json!({
                "head_pose": serde_json::from_str::<serde_json::Value>(&pose_json(&pose)).unwrap(),
                "body_yaw": self.body_yaw,
                "antennas_position": [0.1, -0.1],
            })
            .to_string(),
        })
    }
    fn turn(&self, pose: &Pose, _duration_s: f64) -> Result<()> {
        let now = self.head.get();
        self.commanded.borrow_mut().push((now, *pose));
        let (a, b) = (geometry::heading(&now), geometry::heading(pose));
        let mut change = [0.0; 2];
        for axis in 0..2 {
            let d = b[axis] - a[axis];
            if d.abs() >= self.deadband {
                change[axis] = self.realise[axis] * d;
            }
        }
        change[1] += self.drag * change[0].abs();
        let mut pitch = a[1] + change[1];
        if let Some((z, floor)) = self.pitch_floor {
            if now[2][3] < z {
                pitch = pitch.max(floor);
            }
        }
        self.head
            .set(geometry::orient(now, [a[0] + change[0], pitch]));
        Ok(())
    }
}

/// The pixel a bearing offset of (`left`, `down`) radians from the optical axis lands on.
fn pixel_off_axis(left: f64, down: f64) -> [f64; 2] {
    geometry::pixel_of(&calibration(), &geometry::IDENTITY, [left, down]).unwrap()
}

fn start() -> Pose {
    geometry::pose_from_xyz_rpy([0.0, 0.0, 0.0, 0.0, 0.05, -0.1])
}

/// Every commanded change of yaw and pitch, from the pose it was commanded at.
fn commanded_changes(world: &World) -> Vec<[f64; 2]> {
    world
        .commanded
        .borrow()
        .iter()
        .map(|(from, to)| {
            let (a, b) = (geometry::heading(from), geometry::heading(to));
            [b[0] - a[0], b[1] - a[1]]
        })
        .collect()
}

fn describe(run: &GazeRun) -> String {
    let moves: Vec<String> = run
        .moves
        .iter()
        .map(|m| {
            format!(
                "step {:?} clamped {} found {:?} predicted {:?} best {:?}",
                m.step.step,
                m.step.clamped,
                m.found().map(|f| f.at),
                m.predicted,
                m.search.map(|s| s.best)
            )
        })
        .collect();
    format!(
        "{:?} after {} moves: {moves:#?}",
        run.outcome,
        run.moves.len()
    )
}

#[test]
fn centres_a_target_despite_a_head_that_falls_short() {
    let world = World::new(start());
    let pixel = pixel_off_axis(-0.2, -0.12);
    let settings = GazeSettings::default();
    let run = run(&world, &world, pixel, settings).unwrap();
    eprintln!("{}", describe(&run));
    assert_eq!(run.outcome, Outcome::Centred, "{}", describe(&run));
    assert!(
        run.moves.len() >= 2,
        "a head realising 70% cannot centre in one move"
    );
    for m in &run.moves {
        let r = m.prediction_error().expect("found after every move");
        // The world is at infinity and the head turns about the camera here,
        // so what remains is the patch match's own error.
        assert!(r[0].hypot(r[1]) < 1.0, "prediction error {r:?} px");
        assert!(run.prediction_error_angle(m).unwrap() < 0.3f64.to_radians());
    }
    assert!(run.off_centre(run.moves.last().unwrap()).unwrap() < settings.tolerance);
}

#[test]
fn every_move_keeps_within_the_bound() {
    let world = World::new(start());
    let pixel = pixel_off_axis(-0.2, -0.12);
    let settings = GazeSettings {
        max_step: 0.1,
        ..Default::default()
    };
    let run = run(&world, &world, pixel, settings).unwrap();
    let changes = commanded_changes(&world);
    assert!(!changes.is_empty());
    assert!(
        run.moves[0].step.clamped,
        "a 0.2 rad target must be cut to 0.1"
    );
    for c in &changes {
        assert!(
            c[0].abs() <= 0.1 + 1e-9 && c[1].abs() <= 0.1 + 1e-9,
            "commanded {c:?} over 0.1 rad"
        );
    }
    // The target is right of and above the view (bearing yaw is positive to
    // the left, pitch positive down): the first move turns right and up, by
    // the whole bound on both axes.
    assert!((changes[0][0] + 0.1).abs() < 1e-9, "{changes:?}");
    assert!((changes[0][1] + 0.1).abs() < 1e-9, "{changes:?}");
    assert_ne!(run.outcome, Outcome::Lost, "{}", describe(&run));
}

#[test]
fn a_pixel_already_centred_needs_no_move() {
    let world = World::new(start());
    let c = calibration();
    let run = run(
        &world,
        &world,
        [c.cx + 1.0, c.cy - 1.0],
        GazeSettings::default(),
    )
    .unwrap();
    assert_eq!(run.outcome, Outcome::Centred);
    assert!(run.moves.is_empty());
    assert!(world.commanded.borrow().is_empty());
}

#[test]
fn a_target_that_is_gone_is_reported_not_found() {
    let mut world = World::new(start());
    world.seeds = (11, 99);
    let run = run(
        &world,
        &world,
        pixel_off_axis(-0.15, 0.05),
        GazeSettings::default(),
    )
    .unwrap();
    assert_eq!(run.outcome, Outcome::Lost, "{}", describe(&run));
    assert_eq!(run.moves.len(), 1);
    let m = &run.moves[0];
    assert!(m.found().is_none() && m.prediction_error().is_none());
    assert!(m.search.unwrap().best < GazeSettings::default().min_score);
}

#[test]
fn a_head_that_does_not_move_is_stuck() {
    let mut world = World::new(start());
    world.realise = [0.0, 0.0];
    world.drag = 0.0;
    let run = run(
        &world,
        &world,
        pixel_off_axis(-0.15, 0.05),
        GazeSettings::default(),
    )
    .unwrap();
    assert_eq!(run.outcome, Outcome::Stuck, "{}", describe(&run));
    assert_eq!(run.moves.len(), 1);
    // It was seen where it was: nothing moved, nothing to correct.
    assert!(run.moves[0].prediction_error().unwrap()[0].abs() < 1.0);
}

#[test]
fn a_flat_patch_takes_one_unchecked_move() {
    let mut world = World::new(start());
    world.flat = true;
    let run = run(
        &world,
        &world,
        pixel_off_axis(-0.15, 0.05),
        GazeSettings::default(),
    )
    .unwrap();
    assert_eq!(run.outcome, Outcome::Untextured);
    assert_eq!(run.moves.len(), 1);
    assert!(run.moves[0].search.is_none());
}

#[test]
fn the_cap_ends_a_slow_approach() {
    let mut world = World::new(start());
    // 0.4 of each move: slow, but above the third a followed axis realises.
    world.realise = [0.4, 0.4];
    let settings = GazeSettings {
        max_step: 0.08,
        ..Default::default()
    };
    let run = run(&world, &world, pixel_off_axis(-0.3, 0.0), settings).unwrap();
    assert_eq!(run.outcome, Outcome::Cap, "{}", describe(&run));
    assert_eq!(run.moves.len(), settings.iterations);
}

#[test]
fn a_frame_of_another_size_is_refused() {
    let mut world = World::new(start());
    world.frame_size = (640, 360);
    let error = run(
        &world,
        &world,
        pixel_off_axis(-0.1, 0.0),
        GazeSettings::default(),
    )
    .unwrap_err();
    assert!(error.to_string().contains("never rescaled"), "{error:#}");
    assert!(world.commanded.borrow().is_empty());
}

#[test]
fn settings_and_pixels_are_checked_before_moving() {
    let world = World::new(start());
    for settings in [
        GazeSettings {
            max_step: 0.7,
            ..Default::default()
        },
        GazeSettings {
            max_step: f64::NAN,
            ..Default::default()
        },
        GazeSettings {
            iterations: 0,
            ..Default::default()
        },
        GazeSettings {
            tolerance: 0.0,
            ..Default::default()
        },
    ] {
        assert!(run(&world, &world, pixel_off_axis(-0.1, 0.0), settings).is_err());
    }
    assert!(run(&world, &world, [320.0, 10.0], GazeSettings::default()).is_err());
    assert!(run(&world, &world, [10.0, -1.0], GazeSettings::default()).is_err());
    assert!(world.commanded.borrow().is_empty());
}

fn f64_of(value: Inline<F64>) -> f64 {
    value.try_from_inline::<f64>().unwrap()
}

#[test]
fn the_run_is_recorded_as_body_facts() {
    let world = World::new(start());
    let pixel = pixel_off_axis(-0.2, -0.12);
    let run = run(&world, &world, pixel, GazeSettings::default()).unwrap();
    assert_eq!(run.outcome, Outcome::Centred, "{}", describe(&run));
    let (id, fragment) = gaze_fragment(&run, Some("the blue mug")).unwrap();
    let facts = fragment.facts();

    let gazes: Vec<(
        Id,
        Id,
        Inline<F64>,
        Inline<F64>,
        TextHandle,
        TextHandle,
        Inline<F64>,
        Inline<F64>,
    )> = find!(
        (g: Id, aimed: Id, u: Inline<F64>, v: Inline<F64>, outcome: TextHandle, cal: TextHandle,
         bound: Inline<F64>, tol: Inline<F64>),
        pattern!(facts, [{ ?g @
            metadata::tag: KIND_GAZE,
            gaze::aimed_in: ?aimed,
            gaze::u: ?u,
            gaze::v: ?v,
            gaze::outcome: ?outcome,
            gaze::calibration: ?cal,
            gaze::max_step: ?bound,
            gaze::tolerance: ?tol,
        }])
    )
    .collect();
    assert_eq!(gazes.len(), 1);
    let (g, aimed, u, v, outcome, cal, bound, tol) = gazes[0];
    assert_eq!(g, id);
    assert_eq!((f64_of(u), f64_of(v)), (pixel[0], pixel[1]));
    assert_eq!(outcome, text_handle("centred"));
    assert_eq!(
        cal,
        text_handle(&serde_json::to_string(&run.calibration).unwrap())
    );
    assert_eq!(f64_of(bound), run.settings.max_step);
    assert_eq!(f64_of(tol), run.settings.tolerance);

    // The frame aimed in is an ordinary vision capture with the pose before.
    let captures: Vec<(Id, TextHandle, TextHandle)> = find!(
        (c: Id, pose: TextHandle, note: TextHandle),
        pattern!(facts, [{ ?c @ metadata::tag: KIND_CAPTURE, capture::pose: ?pose, capture::note: ?note }])
    )
    .collect();
    assert_eq!(captures.len(), 1 + run.moves.len(), "one capture per frame");
    assert!(captures.contains(&(
        aimed,
        text_handle(&run.before_state),
        text_handle("the blue mug")
    )));

    // One step per move, carrying its prediction error, how far off centre
    // the target was seen, and its fresh frame.
    let steps: Vec<Id> = find!(s: Id, pattern!(facts, [{ id @ gaze::step: ?s }])).collect();
    assert_eq!(steps.len(), run.moves.len());
    for (i, m) in run.moves.iter().enumerate() {
        let index: Inline<U256BE> = (i as u64 + 1).to_inline();
        let rows: Vec<(
            Id,
            TextHandle,
            Id,
            Inline<F64>,
            Inline<F64>,
            Inline<F64>,
            Inline<F64>,
            Inline<F64>,
            Inline<F64>,
        )> = find!(
            (s: Id, commanded: TextHandle, fresh: Id, fu: Inline<F64>, fv: Inline<F64>,
             eu: Inline<F64>, ev: Inline<F64>, off: Inline<F64>, score: Inline<F64>),
            pattern!(facts, [{ ?s @
                gaze_step::index: index,
                gaze_step::commanded: ?commanded,
                gaze_step::fresh: ?fresh,
                gaze_step::found_u: ?fu,
                gaze_step::found_v: ?fv,
                gaze_step::prediction_error_u: ?eu,
                gaze_step::prediction_error_v: ?ev,
                gaze_step::off_centre: ?off,
                gaze_step::score: ?score,
            }])
        )
        .collect();
        assert_eq!(rows.len(), 1, "move {}", i + 1);
        let (s, commanded, fresh, fu, fv, eu, ev, off, score) = rows[0];
        assert!(steps.contains(&s));
        assert_eq!(commanded, text_handle(&pose_json(&m.step.pose)));
        let found = m.found().unwrap();
        assert_eq!([f64_of(fu), f64_of(fv)], found.at);
        assert_eq!([f64_of(eu), f64_of(ev)], m.prediction_error().unwrap());
        assert_eq!(Some(f64_of(off)), run.off_centre(m));
        assert_eq!(f64_of(score), found.score);
        assert!(captures
            .iter()
            .any(|(c, pose, _)| *c == fresh && *pose == text_handle(&m.settled_state)));

        // Command against what happened: the state before, the pose
        // commanded with its duration, and (above) the state after.
        let before = if i == 0 {
            &run.before_state
        } else {
            &run.moves[i - 1].settled_state
        };
        let timing: Vec<(TextHandle, Inline<F64>, Inline<U256BE>, Inline<U256BE>, Inline<U256BE>)> = find!(
            (b: TextHandle, d: Inline<F64>, seq: Inline<U256BE>, mono: Inline<U256BE>, unix: Inline<U256BE>),
            pattern!(facts, [{ s @
                gaze_step::before: ?b,
                gaze_step::duration: ?d,
                camera_frame::seq: ?seq,
                camera_frame::capture_mono_ns: ?mono,
                camera_frame::capture_unix_ns: ?unix,
            }])
        )
        .collect();
        assert_eq!(timing.len(), 1);
        let (b, d, seq, mono, unix) = timing[0];
        assert_eq!(b, text_handle(before));
        assert_eq!(f64_of(d), run.settings.duration_s);
        let stamp = m.fresh.stamp.unwrap();
        assert_eq!(seq, stamp.seq.to_inline());
        assert_eq!(mono, stamp.capture_mono_ns.to_inline());
        assert_eq!(unix, (stamp.capture_unix_ns as u64).to_inline());
    }
    let aimed_seq: Vec<Inline<U256BE>> =
        find!(q: Inline<U256BE>, pattern!(facts, [{ g @ camera_frame::seq: ?q }])).collect();
    assert_eq!(aimed_seq, vec![run.aimed_in.stamp.unwrap().seq.to_inline()]);
    // Only an out_of_reach gaze names an axis.
    let axes: Vec<TextHandle> =
        find!(a: TextHandle, pattern!(facts, [{ gaze::out_of_reach_axis: ?a }])).collect();
    assert!(axes.is_empty());
}

#[test]
fn a_lost_move_is_recorded_without_a_prediction_error() {
    let mut world = World::new(start());
    world.seeds = (11, 99);
    let run = run(
        &world,
        &world,
        pixel_off_axis(-0.15, 0.05),
        GazeSettings::default(),
    )
    .unwrap();
    let (_, fragment) = gaze_fragment(&run, None).unwrap();
    let facts = fragment.facts();
    let outcome: Vec<TextHandle> =
        find!(o: TextHandle, pattern!(facts, [{ metadata::tag: KIND_GAZE, gaze::outcome: ?o }]))
            .collect();
    assert_eq!(outcome, vec![text_handle("lost")]);
    let scores: Vec<Inline<F64>> =
        find!(s: Inline<F64>, pattern!(facts, [{ gaze_step::score: ?s }])).collect();
    assert_eq!(scores.len(), 1);
    for errors in [
        find!(r: Inline<F64>, pattern!(facts, [{ gaze_step::prediction_error_u: ?r }]))
            .collect::<Vec<_>>(),
        find!(r: Inline<F64>, pattern!(facts, [{ gaze_step::off_centre: ?r }])).collect(),
    ] {
        assert!(errors.is_empty());
    }
}

static NEXT: AtomicU64 = AtomicU64::new(0);

#[test]
fn recorded_frames_are_listed_as_captures() {
    let directory = std::env::temp_dir().join(format!(
        "faculties-body-gaze-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&directory);
    fs::create_dir_all(&directory).unwrap();
    let pile = directory.join("body.pile");
    let key = directory.join("body.key");
    File::create(&pile).unwrap();
    crate::storage::initialize_signer(&pile, Some(&key)).unwrap();
    let body = Body::with_storage(crate::storage::Storage::new(pile, Some(key)));

    let world = World::new(start());
    let run = run(
        &world,
        &world,
        pixel_off_axis(-0.2, -0.12),
        GazeSettings::default(),
    )
    .unwrap();
    body.record_gaze(&run, None).unwrap();
    let list = body.list().unwrap();
    assert_eq!(list.value.len(), 1 + run.moves.len());
    assert!(list.value.iter().all(|c| c.modality == "vision"));
    let _ = fs::remove_dir_all(&directory);
}

#[test]
fn a_target_past_the_neck_is_refused_before_moving() {
    // The head's yaw is a world yaw; the neck reaches 65° either side of the
    // body's. Turned right under a body at -60°, a target 0.3 rad left of the
    // view lies at about +11°, 71° from the body.
    let mut world = World::new(start());
    world.body_yaw = Some(-60f64.to_radians());
    let error = run(
        &world,
        &world,
        pixel_off_axis(0.3, 0.0),
        GazeSettings::default(),
    )
    .unwrap_err();
    assert!(error.to_string().contains("past the neck"), "{error:#}");
    assert!(world.commanded.borrow().is_empty());
    // The same target with the body under it is in reach.
    world.body_yaw = Some(0.0);
    let run = run(
        &world,
        &world,
        pixel_off_axis(0.3, 0.0),
        GazeSettings::default(),
    )
    .unwrap();
    assert!(
        !matches!(run.outcome, Outcome::OutOfReach(_)),
        "{}",
        describe(&run)
    );
}

#[test]
fn the_neck_is_measured_from_the_body_the_short_way_round() {
    assert!(within_neck(1.1, Some(0.0)));
    assert!(!within_neck(1.2, Some(0.0)));
    assert!(within_neck(1.2, Some(0.2)));
    assert!(within_neck(-3.0, Some(3.0)));
    assert!(within_neck(2.0, None));
}

/// The live head at rest, low: z -0.006, pitched down 0.05.
fn low_start() -> Pose {
    geometry::pose_from_xyz_rpy([0.0, 0.0, -0.006, 0.0, 0.05, 0.0])
}

/// A head that cannot pitch up from where it sits.
fn low_world(start: Pose) -> World {
    let mut world = World::new(start);
    world.pitch_floor = Some((0.005, 0.035));
    world
}

#[test]
fn a_pitch_the_head_does_not_follow_is_out_of_reach_after_one_move() {
    // A target 0.2 rad above the view. The first move commands about -0.2 of
    // pitch; the head stops at +0.035, 0.015 of it, a twelfth.
    let world = low_world(low_start());
    let run = run(
        &world,
        &world,
        pixel_off_axis(0.0, -0.2),
        GazeSettings::default(),
    )
    .unwrap();
    assert_eq!(
        run.outcome,
        Outcome::OutOfReach(Axis::Pitch),
        "{}",
        describe(&run)
    );
    assert_eq!(run.moves.len(), 1, "no correction spent after it");
    let m = &run.moves[0];
    assert!(m.commanded()[1] < -0.15, "{:?}", m.commanded());
    assert!(
        (m.realised()[1] - -0.015).abs() < 1e-9,
        "{:?}",
        m.realised()
    );
    assert_eq!(world.commanded.borrow().len(), 1);
}

#[test]
fn the_same_pitch_from_a_raised_head_is_reached() {
    let mut raised = low_start();
    raised[2][3] = 0.010;
    let world = low_world(raised);
    let run = run(
        &world,
        &world,
        pixel_off_axis(0.0, -0.2),
        GazeSettings::default(),
    )
    .unwrap();
    assert_eq!(run.outcome, Outcome::Centred, "{}", describe(&run));
}

#[test]
fn the_axis_out_of_reach_is_recorded() {
    let world = low_world(low_start());
    let run = run(
        &world,
        &world,
        pixel_off_axis(0.0, -0.2),
        GazeSettings::default(),
    )
    .unwrap();
    let (id, fragment) = gaze_fragment(&run, None).unwrap();
    let facts = fragment.facts();
    let rows: Vec<(TextHandle, TextHandle)> = find!(
        (o: TextHandle, a: TextHandle),
        pattern!(facts, [{ id @ gaze::outcome: ?o, gaze::out_of_reach_axis: ?a }])
    )
    .collect();
    assert_eq!(
        rows,
        vec![(text_handle("out_of_reach"), text_handle("pitch"))]
    );
}

#[test]
fn an_axis_follows_when_it_realises_a_third_of_a_judged_command() {
    // Commands under JUDGED_CHANGE are not judged, whatever happened.
    assert_eq!(unfollowed([0.049, -0.049], [0.0, 0.03]), None);
    // A third or more, in the commanded direction, is followed.
    assert_eq!(unfollowed([0.3, -0.3], [0.1, -0.1]), None);
    assert_eq!(unfollowed([0.3, -0.3], [0.21, -0.12]), None);
    // Less, nothing, or the wrong way is not.
    assert_eq!(unfollowed([0.3, 0.0], [0.09, 0.0]), Some(Axis::Yaw));
    assert_eq!(unfollowed([0.0, -0.2], [0.0, 0.0]), Some(Axis::Pitch));
    assert_eq!(unfollowed([0.0, -0.2], [0.0, 0.1]), Some(Axis::Pitch));
    assert_eq!(unfollowed([-0.2, 0.2], [0.0, 0.01]), Some(Axis::Both));
    assert_eq!(unfollowed([0.1, -0.1], [-0.1, 0.0]), Some(Axis::Both));
}

#[test]
fn realised_yaw_is_measured_the_short_way_round() {
    // Turned from 3.1 to -3.1 is 0.083 rad round, not -6.2.
    let world = World::new(geometry::orient(start(), [3.1, 0.0]));
    let step = geometry::step_toward(&world.head.get(), [-3.1, 0.0], 0.3);
    assert!(step.step[0] > 0.0 && step.step[0] < 0.1, "{:?}", step.step);
    world.head.set(geometry::orient(start(), [-3.1, 0.0]));
    let m = GazeMove {
        settled: world.head.get(),
        settled_state: String::new(),
        fresh: world.render(),
        predicted: None,
        search: None,
        step,
    };
    let r = m.realised();
    assert!((r[0] - (std::f64::consts::TAU - 6.2)).abs() < 1e-9, "{r:?}");
}
