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
    /// The basis each turn named.
    bases: RefCell<Vec<Option<GotoBasis>>>,
    /// Scene seed of the first frame, then of every later one.
    seeds: (u64, u64),
    flat: bool,
    /// Frames are this size regardless of the calibration (0 = calibration's).
    frame_size: (u32, u32),
    body_yaw: Cell<Option<f64>>,
    /// `(z, floor)`: with the head lower than `z` metres, its pitch cannot go
    /// below `floor` radians (pitch is positive down): a head that does not
    /// follow a pitch-up from one pose and does from another. On 8 Dec 2026
    /// the live head at z -0.006 settled near +2° on some pitch-ups and
    /// reached -10° on others from the same pose, with its legs short of
    /// their targets when it stopped (pisib-patod). The cause, found by hand
    /// with the motors off: at full extension and backward tilt the rear
    /// ball-joint retaining screws in the neck catch the body's outer
    /// plastic, and more upward tilt would need the front levers to rise.
    /// One contact configuration, not a z cutoff; the fixture only needs
    /// some pose that blocks.
    pitch_floor: Option<(f64, f64)>,
    /// The camera host's monotonic clock, ns: frames are stamped with it,
    /// each frame takes a 100 ms period and each turn its duration.
    clock: Cell<u64>,
    /// How long before being served the frame aimed in was captured, ns.
    aimed_in_age: u64,
    /// Serve frames without a served instant (a Soma older than the header).
    no_served: bool,
    /// On this fresh frame (1-based), hand out a frame exposed while the
    /// head was still at the pose before the move, delayed in the
    /// producer's buffer: captured before the boundary, with a real jump in
    /// seq. What a camera that buffers two frames can deliver.
    stale_fresh_at: Option<usize>,
    fresh_calls: Cell<usize>,
    /// The head before the last turn and the clock when the turn began.
    last_turn: Cell<Option<(Pose, u64)>>,
    /// The turn (1-based) that fails.
    fail_turn_at: Option<usize>,
    /// The readback after this turn (1-based) fails.
    fail_readback_after: Option<usize>,
    /// The fresh frame (1-based) that times out.
    fail_fresh_at: Option<usize>,
    /// From this turn on (1-based), the body reports this yaw.
    body_yaw_after: Option<(usize, Option<f64>)>,
    /// On this fresh frame (1-based), return `capture = boundary + offset_ns`
    /// (with `served = Some(capture + served_delta_ns)`), simulating clock skew
    /// or a frame captured after its own served instant.
    fresh_timing_override: Option<(usize, u64, Option<i64>)>,
    /// Inside this fresh frame wait (1-based, after `settled = head.pose()`),
    /// update `body_yaw` to simulate body rotation during the camera wait.
    body_yaw_during_fresh: Option<(usize, Option<f64>)>,
    /// Inside this fresh frame wait (1-based, after `settled = head.pose()`),
    /// shift head yaw by this delta (radians) to simulate head movement during
    /// the camera wait.
    head_yaw_shift_during_fresh: Option<(usize, f64)>,
    /// Strip producer lower-bound attestation on the initial aimed-in frame
    /// (`capture_lower_bound = false`), simulating a mixed old-producer/new-Body
    /// or un-upgraded Soma deployment before any move is dispatched.
    initial_unbounded: bool,
    /// On this fresh frame (1-based), strip producer lower-bound attestation
    /// (`capture_lower_bound = false`), simulating an older producer or Soma.
    fresh_unbounded_at: Option<usize>,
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
            bases: RefCell::new(Vec::new()),
            seeds: (11, 11),
            flat: false,
            frame_size: (0, 0),
            body_yaw: Cell::new(Some(0.0)),
            pitch_floor: None,
            clock: Cell::new(5_000_000_000),
            aimed_in_age: 40_000_000,
            no_served: false,
            stale_fresh_at: None,
            fresh_calls: Cell::new(0),
            last_turn: Cell::new(None),
            fail_turn_at: None,
            fail_readback_after: None,
            fail_fresh_at: None,
            body_yaw_after: None,
            fresh_timing_override: None,
            body_yaw_during_fresh: None,
            head_yaw_shift_during_fresh: None,
            initial_unbounded: false,
            fresh_unbounded_at: None,
        }
    }

    fn turns(&self) -> usize {
        self.commanded.borrow().len()
    }

    /// The next frame, exposed now, showing the head where it is.
    fn render(&self) -> EyeFrame {
        let capture = self.clock.get();
        self.clock.set(capture + 100_000_000);
        self.render_at(self.head.get(), capture, self.seq.get())
    }

    fn render_at(&self, pose: Pose, capture: u64, seq: u64) -> EyeFrame {
        self.seq.set(seq + 1);
        let seed = if seq == 0 { self.seeds.0 } else { self.seeds.1 };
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
                capture_unix_ns: 1_796_000_000_000_000_000 + capture as i64,
                capture_mono_ns: capture,
            }),
            served_mono_ns: None,
            capture_lower_bound: true,
            taken_at: clock::point_now().unwrap(),
        }
    }
}

impl Eye for World {
    fn calibration(&self) -> Result<CameraCalibration> {
        Ok(self.calibration.clone())
    }
    fn frame(&self) -> Result<EyeFrame> {
        let mut frame = self.render();
        let capture = frame.stamp.unwrap().capture_mono_ns;
        self.clock.set(capture + self.aimed_in_age);
        frame.served_mono_ns = (!self.no_served).then_some(capture + self.aimed_in_age);
        if self.initial_unbounded {
            frame.capture_lower_bound = false;
        }
        Ok(frame)
    }
    fn fresh_frame(&self) -> Result<Fresh> {
        let n = self.fresh_calls.get() + 1;
        self.fresh_calls.set(n);
        if self.fail_fresh_at == Some(n) {
            bail!("Soma's camera gave no new frame within 3s (test)");
        }
        let boundary = self.clock.get();
        let mut frame = if self.stale_fresh_at == Some(n) {
            // Exposed as the turn began, numbered from the sensor clock: a
            // seq two past the last frame handed out.
            let (pose, began) = self.last_turn.get().expect("a turn came first");
            let seq = self.seq.get() + 2;
            let mut f = self.render_at(pose, began, seq);
            f.served_mono_ns = Some(boundary + 20_000_000);
            f
        } else if let Some((target_n, offset_ns, served_delta_ns)) = self.fresh_timing_override {
            if target_n == n {
                let capture = boundary + offset_ns;
                let seq = self.seq.get();
                let mut f = self.render_at(self.head.get(), capture, seq);
                f.served_mono_ns = served_delta_ns.map(|d| (capture as i64 + d) as u64);
                self.clock.set(capture + 100_000_000);
                f
            } else {
                let capture = boundary + 100_000_000;
                self.clock.set(capture + 40_000_000);
                let mut f = self.render_at(self.head.get(), capture, self.seq.get());
                f.served_mono_ns = Some(capture + 40_000_000);
                f
            }
        } else {
            let capture = boundary + 100_000_000;
            self.clock.set(capture + 40_000_000);
            let mut f = self.render_at(self.head.get(), capture, self.seq.get());
            f.served_mono_ns = Some(capture + 40_000_000);
            f
        };
        if let Some((target_n, yaw)) = self.body_yaw_during_fresh {
            if target_n == n {
                self.body_yaw.set(yaw);
            }
        }
        if let Some((target_n, dyaw)) = self.head_yaw_shift_during_fresh {
            if target_n == n {
                let cur = self.head.get();
                let h = geometry::heading(&cur);
                self.head.set(geometry::orient(cur, [h[0] + dyaw, h[1]]));
            }
        }
        if frame.served_mono_ns.is_none() && self.fresh_timing_override.is_none() {
            frame.served_mono_ns = frame.stamp.map(|s| s.capture_mono_ns + 40_000_000);
        }
        if self.fresh_unbounded_at == Some(n) {
            frame.capture_lower_bound = false;
        }
        Ok(Fresh {
            boundary_mono_ns: boundary,
            frame,
        })
    }
}

impl Head for World {
    fn pose(&self) -> Result<HeadReading> {
        if self.fail_readback_after.is_some_and(|n| n == self.turns()) {
            bail!("daemon state: connection reset (test)");
        }
        let pose = self.head.get();
        let body_yaw = match self.body_yaw_after {
            Some((n, yaw)) if self.turns() >= n => yaw,
            _ => self.body_yaw.get(),
        };
        Ok(HeadReading {
            pose,
            body_yaw,
            state: serde_json::json!({
                "head_pose": serde_json::from_str::<serde_json::Value>(&pose_json(&pose)).unwrap(),
                "body_yaw": body_yaw,
                "antennas_position": [0.1, -0.1],
            })
            .to_string(),
        })
    }
    fn turn(&self, pose: &Pose, duration_s: f64, basis: Option<GotoBasis>) -> Result<()> {
        self.bases.borrow_mut().push(basis);
        if self.fail_turn_at == Some(self.turns() + 1) {
            bail!("daemon goto: timed out (test)");
        }
        let now = self.head.get();
        let began = self.clock.get();
        self.last_turn.set(Some((now, began)));
        self.clock.set(began + (duration_s * 1e9) as u64);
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
        "{:?} after {} moves (stopped: {:?}): {moves:#?}",
        run.outcome,
        run.moves.len(),
        run.stopped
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

/// Each move names the frame its bearing came from: the first the frame aimed
/// in, every later one the fresh frame the target was last seen in. A basis
/// repeated (or older) is what Soma refuses as stale_order.
#[test]
fn every_move_names_the_frame_it_was_aimed_from() {
    let world = World::new(start());
    let run = run(
        &world,
        &world,
        pixel_off_axis(-0.2, -0.12),
        GazeSettings::default(),
    )
    .unwrap();
    assert!(run.moves.len() >= 2, "{}", describe(&run));
    let stamp = |frame: &EyeFrame| {
        let s = frame.stamp.expect("stamped");
        Some(GotoBasis {
            epoch: s.epoch,
            capture_mono_ns: s.capture_mono_ns,
        })
    };
    let mut expected = vec![stamp(&run.aimed_in)];
    for m in &run.moves[..run.moves.len() - 1] {
        expected.push(stamp(m.fresh.as_ref().expect("a fresh frame")));
    }
    assert_eq!(*world.bases.borrow(), expected);
    let order: Vec<u64> = expected
        .iter()
        .map(|b| b.unwrap().capture_mono_ns)
        .collect();
    assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}");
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
        let settled = m.settled.as_ref().unwrap();
        assert!(captures
            .iter()
            .any(|(c, pose, _)| *c == fresh && *pose == text_handle(&settled.state)));
        // The command was accepted, the state after was read back, and the
        // fresh frame's boundary is recorded beside its capture instant.
        let delivered: Vec<(TextHandle, TextHandle, Inline<U256BE>)> = find!(
            (d: TextHandle, a: TextHandle, b: Inline<U256BE>),
            pattern!(facts, [{ s @
                gaze_step::delivery: ?d,
                gaze_step::after: ?a,
                gaze_step::fresh_after_mono_ns: ?b,
            }])
        )
        .collect();
        assert_eq!(
            delivered,
            vec![(
                text_handle("accepted"),
                text_handle(&settled.state),
                m.boundary_mono_ns.unwrap().to_inline()
            )]
        );

        // Command against what happened: the state before, the pose
        // commanded with its duration, and (above) the state after.
        let before = if i == 0 {
            &run.before_state
        } else {
            &run.moves[i - 1].settled.as_ref().unwrap().state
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
        let stamp = m.fresh.as_ref().unwrap().stamp.unwrap();
        assert!(stamp.capture_mono_ns >= m.boundary_mono_ns.unwrap());
        assert_eq!(seq, stamp.seq.to_inline());
        assert_eq!(mono, stamp.capture_mono_ns.to_inline());
        assert_eq!(unix, (stamp.capture_unix_ns as u64).to_inline());
    }
    let aimed_seq: Vec<Inline<U256BE>> =
        find!(q: Inline<U256BE>, pattern!(facts, [{ g @ camera_frame::seq: ?q }])).collect();
    assert_eq!(aimed_seq, vec![run.aimed_in.stamp.unwrap().seq.to_inline()]);
    let served: Vec<Inline<U256BE>> =
        find!(q: Inline<U256BE>, pattern!(facts, [{ g @ camera_frame::served_mono_ns: ?q }]))
            .collect();
    assert_eq!(
        served,
        vec![run.aimed_in.served_mono_ns.unwrap().to_inline()]
    );
    let stopped: Vec<TextHandle> =
        find!(w: TextHandle, pattern!(facts, [{ gaze::stopped: ?w }])).collect();
    assert!(stopped.is_empty());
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
fn a_target_past_the_neck_at_the_start_is_out_of_reach_in_yaw() {
    // The head's yaw is a world yaw; the neck reaches 65° either side of the
    // body's. Turned right under a body at -60°, a target 0.3 rad left of the
    // view lies at about +11°, 71° from the body.
    let mut world = World::new(start());
    world.body_yaw.set(Some(-60f64.to_radians()));
    let gaze = run(
        &world,
        &world,
        pixel_off_axis(0.3, 0.0),
        GazeSettings::default(),
    )
    .unwrap();
    assert_eq!(
        gaze.outcome,
        Outcome::OutOfReach(Axis::Yaw),
        "{}",
        describe(&gaze)
    );
    assert!(gaze.moves.is_empty());
    assert!(world.commanded.borrow().is_empty());
    let (id, fragment) = gaze_fragment(&gaze, None).unwrap();
    let facts = fragment.facts();
    let rows: Vec<(TextHandle, TextHandle)> = find!(
        (o: TextHandle, a: TextHandle),
        pattern!(facts, [{ id @ gaze::outcome: ?o, gaze::out_of_reach_axis: ?a }])
    )
    .collect();
    assert_eq!(
        rows,
        vec![(text_handle("out_of_reach"), text_handle("yaw"))]
    );
    // The same target with the body under it is in reach.
    world.body_yaw.set(Some(0.0));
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
    assert!(within_neck(1.1, 0.0));
    assert!(!within_neck(1.2, 0.0));
    assert!(within_neck(1.2, 0.2));
    assert!(within_neck(-3.0, 3.0));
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
        (m.realised().unwrap()[1] - -0.015).abs() < 1e-9,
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
        before: HeadReading {
            pose: geometry::orient(start(), [3.1, 0.0]),
            body_yaw: Some(0.0),
            state: String::new(),
        },
        delivery: Delivery::Accepted,
        settled: Some(HeadReading {
            pose: world.head.get(),
            body_yaw: Some(0.0),
            state: String::new(),
        }),
        boundary_mono_ns: None,
        fresh: Some(world.render()),
        predicted: None,
        search: None,
        step,
    };
    let r = m.realised().unwrap();
    assert!((r[0] - (std::f64::consts::TAU - 6.2)).abs() < 1e-9, "{r:?}");
}

// Astra's review of the lane (8 Dec 2026): freshness, the record of a
// stopped gaze, and the neck's reference.

fn stamped(seq: u64, capture: u64, served: Option<u64>) -> EyeFrame {
    EyeFrame {
        bytes: Bytes::from_source(Vec::<u8>::new()),
        mime: "image/jpeg".to_owned(),
        stamp: Some(FrameStamp {
            epoch: 1,
            seq,
            capture_unix_ns: capture as i64,
            capture_mono_ns: capture,
        }),
        served_mono_ns: served,
        capture_lower_bound: true,
        taken_at: clock::point_now().unwrap(),
    }
}

/// The camera buffers frames and numbers them from the sensor clock, so a
/// frame exposed while the head was still moving can arrive after the move
/// with a jump in seq. Only its capture instant against the boundary tells.
#[test]
fn a_delayed_frame_with_a_seq_gap_is_not_fresh() {
    let mut frames = vec![
        stamped(10, 1_000_000_000, Some(2_000_000_000)),
        stamped(12, 1_900_000_000, Some(2_100_000_000)),
        stamped(13, 2_060_000_000, Some(2_150_000_000)),
    ]
    .into_iter();
    let fresh = wait_fresh(
        |_| Ok(frames.next().expect("asked once too often")),
        Duration::from_secs(1),
        Duration::ZERO,
    )
    .unwrap();
    assert_eq!(fresh.boundary_mono_ns, 2_000_000_000);
    let stamp = fresh.frame.stamp.unwrap();
    assert_eq!(
        stamp.seq, 13,
        "seq 12 was exposed at 1900 ms, before the boundary"
    );
    assert!(stamp.capture_mono_ns >= fresh.boundary_mono_ns);
}

#[test]
fn an_eye_that_does_not_say_when_it_served_cannot_give_a_fresh_frame() {
    let mut frames = vec![stamped(10, 1_000, None), stamped(13, 9_000, None)].into_iter();
    let error = wait_fresh(
        |_| Ok(frames.next().unwrap()),
        Duration::from_secs(1),
        Duration::ZERO,
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("x-soma-served-mono-ns"),
        "{error:#}"
    );
}

#[test]
fn a_frame_exposed_before_the_boundary_stops_the_gaze() {
    let mut world = World::new(start());
    world.stale_fresh_at = Some(1);
    let gaze = run(
        &world,
        &world,
        pixel_off_axis(-0.2, -0.12),
        GazeSettings::default(),
    )
    .unwrap();
    assert_eq!(gaze.outcome, Outcome::Stopped, "{}", describe(&gaze));
    assert_eq!(gaze.moves.len(), 1);
    let m = &gaze.moves[0];
    assert_eq!(m.delivery, Delivery::Accepted);
    assert!(m.settled.is_some() && m.boundary_mono_ns.is_some());
    assert!(m.fresh.is_none(), "a stale frame is not kept as fresh");
    let why = gaze.stopped.as_deref().unwrap();
    assert!(why.contains("before the move's boundary"), "{why}");
    assert_eq!(world.commanded.borrow().len(), 1, "no move aimed from it");
}

#[test]
fn the_frame_aimed_in_must_be_recent_and_dated() {
    let mut world = World::new(start());
    world.aimed_in_age = 2_000_000_000;
    let error = run(
        &world,
        &world,
        pixel_off_axis(-0.2, -0.12),
        GazeSettings::default(),
    )
    .unwrap_err();
    assert!(error.to_string().contains("old when served"), "{error:#}");
    let mut world = World::new(start());
    world.no_served = true;
    let error = run(
        &world,
        &world,
        pixel_off_axis(-0.2, -0.12),
        GazeSettings::default(),
    )
    .unwrap_err();
    assert!(error.to_string().contains("served instant"), "{error:#}");
    assert!(world.commanded.borrow().is_empty());
}

fn step_rows(facts: &TribleSet) -> Vec<(u64, TextHandle)> {
    let mut rows: Vec<(u64, TextHandle)> = find!(
        (i: Inline<U256BE>, d: TextHandle),
        pattern!(facts, [{ gaze_step::index: ?i, gaze_step::delivery: ?d }])
    )
    .map(|(i, d)| (i.try_from_inline::<u64>().unwrap(), d))
    .collect();
    rows.sort_by_key(|r| r.0);
    rows
}

#[test]
fn a_camera_timeout_after_an_accepted_turn_is_recorded() {
    let mut world = World::new(start());
    world.fail_fresh_at = Some(2);
    let gaze = run(
        &world,
        &world,
        pixel_off_axis(-0.2, -0.12),
        GazeSettings::default(),
    )
    .unwrap();
    assert_eq!(gaze.outcome, Outcome::Stopped, "{}", describe(&gaze));
    assert_eq!(gaze.moves.len(), 2, "the completed first move is kept");
    assert!(gaze.moves[0].fresh.is_some());
    let m = &gaze.moves[1];
    assert_eq!(m.delivery, Delivery::Accepted);
    assert!(m.settled.is_some());
    assert!(m.fresh.is_none());
    let why = gaze.stopped.clone().unwrap();
    assert!(
        why.contains("move 2") && why.contains("no fresh frame"),
        "{why}"
    );

    let (id, fragment) = gaze_fragment(&gaze, None).unwrap();
    let facts = fragment.facts();
    assert_eq!(
        step_rows(&facts),
        vec![(1, text_handle("accepted")), (2, text_handle("accepted"))]
    );
    let gazes: Vec<(TextHandle, TextHandle)> = find!(
        (o: TextHandle, w: TextHandle),
        pattern!(&facts, [{ id @ gaze::outcome: ?o, gaze::stopped: ?w }])
    )
    .collect();
    assert_eq!(gazes, vec![(text_handle("stopped"), text_handle(&why))]);
    // The second step has its state after and its command, and no frame.
    let index: Inline<U256BE> = 2u64.to_inline();
    let after: Vec<(TextHandle, TextHandle)> = find!(
        (a: TextHandle, c: TextHandle),
        pattern!(&facts, [{ gaze_step::index: index, gaze_step::after: ?a, gaze_step::commanded: ?c }])
    )
    .collect();
    assert_eq!(
        after,
        vec![(
            text_handle(&m.settled.as_ref().unwrap().state),
            text_handle(&pose_json(&m.step.pose))
        )]
    );
    let frames: Vec<Id> =
        find!(f: Id, pattern!(&facts, [{ gaze_step::index: index, gaze_step::fresh: ?f }]))
            .collect();
    assert!(frames.is_empty());
    let captures: Vec<Id> =
        find!(c: Id, pattern!(&facts, [{ ?c @ metadata::tag: KIND_CAPTURE }])).collect();
    assert_eq!(captures.len(), 2, "the frame aimed in and move 1's");
}

#[test]
fn a_turn_that_fails_is_recorded_as_delivery_unknown() {
    let mut world = World::new(start());
    world.fail_turn_at = Some(1);
    let gaze = run(
        &world,
        &world,
        pixel_off_axis(-0.2, -0.12),
        GazeSettings::default(),
    )
    .unwrap();
    assert_eq!(gaze.outcome, Outcome::Stopped);
    assert_eq!(gaze.moves.len(), 1);
    assert_eq!(gaze.moves[0].delivery, Delivery::Unknown);
    assert!(gaze.moves[0].settled.is_none());
    assert!(gaze
        .stopped
        .as_deref()
        .unwrap()
        .contains("delivery unknown"));
    let (_, fragment) = gaze_fragment(&gaze, None).unwrap();
    let facts = fragment.facts();
    assert_eq!(step_rows(&facts), vec![(1, text_handle("unknown"))]);
    let after: Vec<TextHandle> =
        find!(a: TextHandle, pattern!(&facts, [{ gaze_step::after: ?a }])).collect();
    assert!(after.is_empty());
}

#[test]
fn a_readback_that_fails_after_an_accepted_turn_is_recorded() {
    let mut world = World::new(start());
    world.fail_readback_after = Some(1);
    let gaze = run(
        &world,
        &world,
        pixel_off_axis(-0.2, -0.12),
        GazeSettings::default(),
    )
    .unwrap();
    assert_eq!(gaze.outcome, Outcome::Stopped);
    assert_eq!(gaze.moves.len(), 1);
    assert_eq!(gaze.moves[0].delivery, Delivery::Accepted);
    assert!(gaze.moves[0].settled.is_none());
    assert!(gaze
        .stopped
        .as_deref()
        .unwrap()
        .contains("accepted, no readback"));
    let (_, fragment) = gaze_fragment(&gaze, None).unwrap();
    assert_eq!(
        step_rows(&fragment.facts()),
        vec![(1, text_handle("accepted"))]
    );
}

#[test]
fn no_body_yaw_stops_the_gaze_before_the_first_move() {
    let mut world = World::new(start());
    world.body_yaw.set(None);
    let gaze = run(
        &world,
        &world,
        pixel_off_axis(-0.2, -0.12),
        GazeSettings::default(),
    )
    .unwrap();
    assert_eq!(gaze.outcome, Outcome::Stopped, "{}", describe(&gaze));
    assert!(gaze.moves.is_empty());
    assert!(world.commanded.borrow().is_empty());
    assert!(gaze.stopped.as_deref().unwrap().contains("before move 1"));
}

#[test]
fn a_body_yaw_lost_after_a_move_stops_the_next() {
    let mut world = World::new(start());
    world.body_yaw_after = Some((1, None));
    let gaze = run(
        &world,
        &world,
        pixel_off_axis(-0.2, -0.12),
        GazeSettings::default(),
    )
    .unwrap();
    assert_eq!(gaze.outcome, Outcome::Stopped, "{}", describe(&gaze));
    assert_eq!(gaze.moves.len(), 1);
    assert_eq!(world.commanded.borrow().len(), 1);
    assert!(gaze.stopped.as_deref().unwrap().contains("before move 2"));
}

#[test]
fn a_body_yaw_that_changed_is_the_one_the_next_move_is_checked_against() {
    // In reach over a body at 0; once the body reads -60° after the first
    // move, the target (about +11° in the world) is 71° from it.
    let mut world = World::new(start());
    world.body_yaw_after = Some((1, Some(-60f64.to_radians())));
    let gaze = run(
        &world,
        &world,
        pixel_off_axis(0.3, 0.0),
        GazeSettings::default(),
    )
    .unwrap();
    assert_eq!(
        gaze.outcome,
        Outcome::OutOfReach(Axis::Yaw),
        "{}",
        describe(&gaze)
    );
    assert_eq!(gaze.moves.len(), 1);
    assert_eq!(world.commanded.borrow().len(), 1);
}

// Astra's re-review of ce606b3f (01ad2365 / goal 52aec84a note 5991e487):
// (1) freshness upper bound capture <= served + conservative lower bound for
//     two-clock skew / negative PTS age;
// (2) authorize & construct each move from a pose read right before dispatch;
// (3) verify storage, key, and Body WRITE admission before the first move;
// (4) wait_fresh deadline covers first request and checks before late success.

#[test]
fn a_fresh_frame_captured_after_its_own_served_time_is_refused() {
    // wait_fresh must refuse capture_mono_ns > served_mono_ns (negative PTS age / clock glitch)
    // and missing served_mono_ns on the candidate frame.
    let mut future = vec![
        stamped(10, 1_000_000_000, Some(2_000_000_000)),
        stamped(11, 2_500_000_000, Some(2_400_000_000)),
    ]
    .into_iter();
    let err = wait_fresh(
        |_| Ok(future.next().unwrap()),
        Duration::from_secs(1),
        Duration::ZERO,
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("after its own served")
            || err.to_string().contains("before its capture"),
        "{err:#}"
    );

    let mut unserved = vec![
        stamped(10, 1_000_000_000, Some(2_000_000_000)),
        stamped(11, 2_200_000_000, None),
    ]
    .into_iter();
    let err = wait_fresh(
        |_| Ok(unserved.next().unwrap()),
        Duration::from_secs(1),
        Duration::ZERO,
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("x-soma-served-mono-ns")
            || err.to_string().contains("served instant"),
        "{err:#}"
    );

    // run() must also stop the gaze (retaining the accepted move) if Eye::fresh_frame
    // returns a frame whose capture_mono_ns > served_mono_ns or lacks served_mono_ns.
    let mut world = World::new(start());
    world.fresh_timing_override = Some((1, 100_000_000, Some(-10_000_000)));
    let gaze = run(
        &world,
        &world,
        pixel_off_axis(-0.2, -0.12),
        GazeSettings::default(),
    )
    .unwrap();
    assert_eq!(gaze.outcome, Outcome::Stopped, "{}", describe(&gaze));
    assert_eq!(gaze.moves.len(), 1);
    assert!(gaze.moves[0].fresh.is_none());

    let mut world = World::new(start());
    world.fresh_timing_override = Some((1, 100_000_000, None));
    let gaze = run(
        &world,
        &world,
        pixel_off_axis(-0.2, -0.12),
        GazeSettings::default(),
    )
    .unwrap();
    assert_eq!(gaze.outcome, Outcome::Stopped, "{}", describe(&gaze));
    assert_eq!(gaze.moves.len(), 1);
    assert!(gaze.moves[0].fresh.is_none());
}

#[test]
fn a_frame_without_producer_lower_bound_proof_is_refused() {
    // Even if boundary <= capture <= served, a frame lacking producer-originated
    // lower-bound proof (x-soma-capture-bound: lower-bound, e.g. legacy flags=0
    // producer or older Soma 8120fee4) must be refused by both wait_fresh and run().
    let mut unbounded = stamped(11, 2_060_000_000, Some(2_090_000_000));
    unbounded.capture_lower_bound = false;
    let mut frames = vec![stamped(10, 1_900_000_000, Some(2_000_000_000)), unbounded].into_iter();
    let err = wait_fresh(
        |_| Ok(frames.next().expect("asked once too often")),
        Duration::from_secs(1),
        Duration::ZERO,
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("x-soma-capture-bound"),
        "expected lower-bound proof refusal, got {err:#}"
    );

    let mut world = World::new(start());
    world.fresh_unbounded_at = Some(1);
    let gaze = run(
        &world,
        &world,
        pixel_off_axis(-0.2, -0.12),
        GazeSettings::default(),
    )
    .unwrap();
    assert_eq!(gaze.outcome, Outcome::Stopped, "{}", describe(&gaze));
    assert_eq!(gaze.moves.len(), 1);
    assert!(gaze.moves[0].fresh.is_none());
    assert!(
        gaze.stopped
            .as_deref()
            .unwrap_or_default()
            .contains("x-soma-capture-bound"),
        "{:?}",
        gaze.stopped
    );
}

#[test]
fn an_initial_frame_without_producer_lower_bound_proof_refuses_before_moving() {
    // Mixed old-producer/new-Body (or Soma lacking x-soma-capture-bound: lower-bound)
    // must refuse on the initial aimed-in frame with ZERO motor dispatches.
    let mut world = World::new(start());
    world.initial_unbounded = true;
    let err = run(
        &world,
        &world,
        pixel_off_axis(-0.2, -0.12),
        GazeSettings::default(),
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("x-soma-capture-bound"),
        "expected initial-frame lower-bound proof refusal, got {err:#}"
    );
    assert_eq!(
        world.turns(),
        0,
        "mixed old-producer/new-Body must dispatch zero motor moves"
    );
}

#[test]
fn a_body_yaw_change_during_the_camera_wait_stops_the_next_move() {
    // Move 1 starts with body_yaw = 0 (target at +11° is in reach). After Move 1
    // settles and its pose is read back, body_yaw rotates to -60° DURING the
    // fresh_frame() wait. Move 2 must re-read head.pose() right before dispatch
    // and refuse OutOfReach(Yaw) instead of dispatching Move 2 from stale state.
    let mut world = World::new(start());
    world.body_yaw_during_fresh = Some((1, Some(-60f64.to_radians())));
    let gaze = run(
        &world,
        &world,
        pixel_off_axis(0.3, 0.0),
        GazeSettings::default(),
    )
    .unwrap();
    assert_eq!(
        gaze.outcome,
        Outcome::OutOfReach(Axis::Yaw),
        "{}",
        describe(&gaze)
    );
    assert_eq!(gaze.moves.len(), 1, "Move 2 must not be dispatched");
    assert_eq!(world.turns(), 1);
}

#[test]
fn a_head_shift_during_the_camera_wait_recomputes_the_next_step_and_before_state() {
    // After Move 1 settles, the head shifts +0.12 rad in yaw DURING fresh_frame().
    // Move 2 must construct step_toward from the live pre-dispatch pose (keeping
    // actual commanded change from the live head within max_step) and record that
    // live pose as gaze_step::before rather than Move 1's stale settled state.
    let mut world = World::new(start());
    world.head_yaw_shift_during_fresh = Some((1, 0.12));
    let settings = GazeSettings {
        max_step: 0.1,
        iterations: 2,
        ..Default::default()
    };
    let gaze = run(&world, &world, pixel_off_axis(-0.25, 0.0), settings).unwrap();
    assert_eq!(world.turns(), 2, "{}", describe(&gaze));
    let changes = commanded_changes(&world);
    assert!(
        changes[1][0].abs() <= settings.max_step + 1e-9,
        "Move 2 commanded delta {:?} from live head exceeded max_step {} (built from stale pose)",
        changes[1],
        settings.max_step
    );
    let (_, fragment) = gaze_fragment(&gaze, None).unwrap();
    let facts = fragment.facts();
    let step2_index: Inline<U256BE> = 2u64.to_inline();
    let step2_before: Vec<TextHandle> = find!(
        b: TextHandle,
        pattern!(facts, [{ gaze_step::index: step2_index, gaze_step::before: ?b }])
    )
    .collect();
    assert_eq!(step2_before.len(), 1);
    let stale_after1 = text_handle(&gaze.moves[0].settled.as_ref().unwrap().state);
    assert_ne!(
        step2_before[0], stale_after1,
        "gaze_step::before for Move 2 must record the live pre-dispatch state, not Move 1's stale settled state"
    );
}

#[test]
fn unwritable_body_storage_refuses_gaze_before_moving_the_head() {
    use std::collections::BTreeMap;

    let directory = std::env::temp_dir().join(format!(
        "faculties-body-gaze-preflight-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&directory);
    fs::create_dir_all(&directory).unwrap();

    let pile = directory.join("body.pile");
    let owner_key = directory.join("owner.key");
    let denied_key = directory.join("denied.key");
    let missing_pile = directory.join("missing.pile");
    let missing_key = directory.join("missing.key");
    File::create(&pile).unwrap();
    crate::storage::initialize_signer(&pile, Some(&owner_key)).unwrap();
    crate::storage::initialize_signer(&pile, Some(&denied_key)).unwrap();

    // Open owner's Body collection to obtain its CollectionHandle for routing denied_key to it.
    let owner_signer = crate::storage::load_signer(&pile, Some(&owner_key)).unwrap();
    let mut raw_pile = crate::storage::open_pile_strict(&pile).unwrap();
    let body_col = crate::collection_names::open_configured(
        &mut raw_pile,
        crate::schemas::body::DEFAULT_SCOPE_ID,
        owner_signer.verifying_key(),
    )
    .unwrap();
    raw_pile.close().unwrap();

    let pixel = pixel_off_axis(-0.2, -0.12);
    let settings = GazeSettings::default();

    // (a) Missing pile -> zero moves
    let world = World::new(start());
    let bad_pile = Body::with_storage(crate::storage::Storage::new(
        missing_pile,
        Some(owner_key.clone()),
    ));
    assert!(bad_pile
        .gaze(&world, &world, pixel, settings, None)
        .is_err());
    assert_eq!(
        world.turns(),
        0,
        "missing pile must refuse before any head move"
    );

    // (b) Missing key -> zero moves
    let world = World::new(start());
    let bad_key = Body::with_storage(crate::storage::Storage::new(
        pile.clone(),
        Some(missing_key),
    ));
    assert!(bad_key.gaze(&world, &world, pixel, settings, None).is_err());
    assert_eq!(
        world.turns(),
        0,
        "missing key must refuse before any head move"
    );

    // (c) Valid pile + valid key lacking WRITE admission on Body -> zero moves
    let world = World::new(start());
    let routes = BTreeMap::from([(crate::schemas::body::DEFAULT_SCOPE_ID, body_col.handle())]);
    let denied_body = Body::with_storage(
        crate::storage::Storage::new(pile.clone(), Some(denied_key)).with_collections(routes),
    );
    let err = denied_body
        .gaze(&world, &world, pixel, settings, None)
        .unwrap_err();
    assert_eq!(
        world.turns(),
        0,
        "unadmitted writer must refuse before any head move"
    );
    let err_msg = format!("{err:#}");
    assert!(
        err_msg.contains("not admitted to WRITE") || err_msg.contains("not admitted to write"),
        "expected WRITE admission refusal, got {err_msg}"
    );

    // Control: admitted owner moves and records cleanly.
    let world = World::new(start());
    let owner_body = Body::with_storage(crate::storage::Storage::new(pile, Some(owner_key)));
    let (_, run) = owner_body
        .gaze(&world, &world, pixel, settings, Some("admitted"))
        .unwrap();
    assert_eq!(run.outcome, Outcome::Centred);
    assert!(world.turns() >= 1);
    assert_eq!(owner_body.list().unwrap().value.len(), 1 + run.moves.len());

    let _ = fs::remove_dir_all(&directory);
}

#[test]
fn wait_fresh_enforces_deadline_across_the_first_request_and_late_success() {
    // Case A: first fetch itself exceeds timeout -> must fail timeout, never accept.
    let mut calls = 0usize;
    let err = wait_fresh(
        |_| {
            calls += 1;
            std::thread::sleep(Duration::from_millis(45));
            Ok(stamped(10, 2_060_000_000, Some(2_080_000_000)))
        },
        Duration::from_millis(20),
        Duration::ZERO,
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("within"),
        "slow first request past timeout must fail timeout, got {err:#}"
    );
    assert_eq!(calls, 1);

    // Case B: first fetch is fast (stale), second fetch blocks past timeout and returns
    // a fresh frame -> must fail timeout rather than accepting a late success.
    let mut step = 0usize;
    let err = wait_fresh(
        |_| {
            step += 1;
            if step == 1 {
                Ok(stamped(10, 1_900_000_000, Some(2_000_000_000)))
            } else {
                std::thread::sleep(Duration::from_millis(45));
                Ok(stamped(12, 2_060_000_000, Some(2_090_000_000)))
            }
        },
        Duration::from_millis(20),
        Duration::ZERO,
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("within"),
        "late fresh frame after deadline must fail timeout, got {err:#}"
    );
}

#[test]
fn wait_fresh_caps_each_retry_to_remaining_deadline() {
    let mut budgets = Vec::new();
    let mut step = 0usize;
    let fresh = wait_fresh(
        |remaining| {
            budgets.push(remaining);
            step += 1;
            if step == 1 {
                std::thread::sleep(Duration::from_millis(45));
                Ok(stamped(10, 1_900_000_000, Some(2_000_000_000)))
            } else {
                Ok(stamped(12, 2_060_000_000, Some(2_090_000_000)))
            }
        },
        Duration::from_millis(100),
        Duration::ZERO,
    )
    .unwrap();
    assert_eq!(fresh.frame.stamp.unwrap().seq, 12);
    assert_eq!(budgets.len(), 2);
    assert!(
        budgets[1] <= Duration::from_millis(65),
        "retry budget {:?} was not reduced by the 45 ms spent in the first request (total 100 ms)",
        budgets[1]
    );
}

#[cfg(target_os = "linux")]
fn opens_of<T>(path: &std::path::Path, operation: impl FnOnce() -> T) -> (usize, T) {
    use std::os::unix::ffi::OsStrExt;
    let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    assert!(
        fd >= 0,
        "inotify_init1: {}",
        std::io::Error::last_os_error()
    );
    let mask = libc::IN_OPEN | libc::IN_CLOSE_NOWRITE | libc::IN_CLOSE_WRITE;
    let watch = unsafe { libc::inotify_add_watch(fd, name.as_ptr(), mask) };
    assert!(
        watch >= 0,
        "inotify_add_watch: {}",
        std::io::Error::last_os_error()
    );
    let value = operation();
    let (mut opens, mut closes) = (0, 0);
    let mut buffer = [0u8; 4096];
    loop {
        let read = unsafe { libc::read(fd, buffer.as_mut_ptr().cast(), buffer.len()) };
        if read <= 0 {
            break;
        }
        let mut offset = 0;
        while offset < read as usize {
            let event: libc::inotify_event =
                unsafe { std::ptr::read_unaligned(buffer[offset..].as_ptr().cast()) };
            assert_eq!(
                event.mask & libc::IN_Q_OVERFLOW,
                0,
                "inotify queue overflowed"
            );
            if event.mask & libc::IN_OPEN != 0 {
                opens += 1;
            }
            if event.mask & (libc::IN_CLOSE_NOWRITE | libc::IN_CLOSE_WRITE) != 0 {
                closes += 1;
            }
            offset += std::mem::size_of::<libc::inotify_event>() + event.len as usize;
        }
    }
    unsafe { libc::close(fd) };
    assert_eq!(opens, closes, "{} opens, {} closes", opens, closes);
    (opens, value)
}

#[cfg(target_os = "linux")]
#[test]
fn body_gaze_opens_pile_once_with_and_without_workspace() {
    use crate::cli_workspace::WorkspaceArgs;
    use crate::schemas::{config::config, workspace as ws_attrs};
    use triblespace::core::collection::CollectionStoreExt;

    let directory = std::env::temp_dir().join(format!(
        "faculties-body-gaze-once-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&directory);
    fs::create_dir_all(&directory).unwrap();
    let pile = directory.join("body.pile");
    let key = directory.join("body.key");
    File::create(&pile).unwrap();
    crate::storage::initialize_signer(&pile, Some(&key)).unwrap();

    // Publish a workspace revision selecting a Body collection root so we can test --workspace too.
    let revision = genid();
    let anchor = genid().id;
    let setup = crate::storage::Storage::new(pile.clone(), Some(key.clone()));
    setup
        .with_pile(|p, signer| {
            let body_col = p.collection(
                "body-ws",
                crate::collection_names::private_policy(signer.verifying_key()),
            )?;
            let route = entity! {
                config::anchor: crate::schemas::body::DEFAULT_SCOPE_ID,
                config::selects: body_col.handle(),
            };
            let ws_frag = entity! { &revision @
                metadata::tag: ws_attrs::WORKSPACE,
                config::anchor: anchor,
                ws_attrs::enrolled: true,
                metadata::name: "Gaze Workspace",
                ws_attrs::workspace_route*: route,
            };
            let cfg = p.collection(
                crate::config::COLLECTION_NAME,
                crate::collection_names::private_policy(signer.verifying_key()),
            )?;
            p.commit(cfg, signer, ws_frag)?;
            Ok(())
        })
        .unwrap();

    let pixel = pixel_off_axis(-0.2, -0.12);
    let settings = GazeSettings::default();

    // Case A: without --workspace (plain CLI gaze path) -> exactly 1 pile open.
    let world = World::new(start());
    let (opens_plain, res_plain) = opens_of(&pile, || {
        gaze_with_workspace(
            &WorkspaceArgs { workspace: None },
            pile.clone(),
            Some(key.clone()),
            &world,
            &world,
            pixel,
            settings,
            Some("plain-once"),
        )
    });
    res_plain.unwrap();
    assert_eq!(
        opens_plain, 1,
        "plain gaze_with_workspace must open the pile once, got {opens_plain}"
    );

    // Case B: with explicit --workspace -> still exactly 1 pile open (no separate bootstrap open).
    let world = World::new(start());
    let (opens_ws, res_ws) = opens_of(&pile, || {
        gaze_with_workspace(
            &WorkspaceArgs {
                workspace: Some(revision.id),
            },
            pile.clone(),
            Some(key.clone()),
            &world,
            &world,
            pixel,
            settings,
            Some("ws-once"),
        )
    });
    res_ws.unwrap();
    assert_eq!(
        opens_ws, 1,
        "workspace gaze_with_workspace must open the pile once, got {opens_ws}"
    );

    let _ = fs::remove_dir_all(&directory);
}

#[test]
fn gaze_move_capture_note_states_pre_exposure_pose_assumption() {
    let world = World::new(start());
    let run = run(
        &world,
        &world,
        pixel_off_axis(-0.2, -0.12),
        GazeSettings::default(),
    )
    .unwrap();
    assert!(!run.moves.is_empty());
    let (_, fragment) = gaze_fragment(&run, Some("aim")).unwrap();
    let facts = fragment.facts();
    let expected =
        text_handle("gaze move 1 (pose sampled pre-exposure; assumed stationary until exposure)");
    let matched: Vec<Id> = find!(
        c: Id,
        pattern!(facts, [{ ?c @ metadata::tag: KIND_CAPTURE, capture::note: expected }])
    )
    .collect();
    assert_eq!(
        matched.len(),
        1,
        "move 1 capture note must explicitly record the pre-exposure pose assumption"
    );
}
