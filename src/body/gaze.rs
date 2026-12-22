//! Point the head at a pixel of a frame, and check that it got there.
//!
//! A short closed loop: take a frame and the head pose, find the world bearing
//! of the chosen pixel (`soma_client::gaze`, the same geometry as Mary's gaze
//! reflex), turn toward it by a bounded step, take a frame captured after the
//! head settled, and find the patch around the pixel again by normalized
//! cross-correlation. If it is not yet centred, aim again from where it was
//! seen, at most [`GazeSettings::iterations`] moves. No object model and no
//! policy: the caller chooses the pixel.
//!
//! Why a loop: the Reachy Mini's head does not reach its targets (pisib-patod,
//! 8 Dec 2026: 60 to 81% of a move in the same direction, 37 to 43% after a
//! reversal, a drag on the other axis, nothing below about 0.03 rad). Each
//! move is commanded as an absolute pose from the pose read back, toward the
//! bearing the target was last SEEN at, so the shortfall is closed by the next
//! move, approaching from the same side.
//!
//! The robot is reached through two seams. [`Eye`] gives the calibration and
//! frames (Soma's held camera); [`Head`] reads and commands the head pose
//! (the Pollen daemon's goto, or Soma's `/motion/goto` when Soma holds the
//! Wireless's motors: [`super::soma::SomaHead`]). Every move names the frame
//! its bearing came from, the one aimed in or the last move's fresh frame, so
//! Soma can refuse a move derived from an older frame or one too old.
//!
//! Everything is recorded as Body facts: every frame as an ordinary vision
//! capture with the body state read back when it was taken (the daemon's full
//! state: head pose, body yaw, antennas), and a gaze entity naming the pixel,
//! the calibration (the whole JSON as a blob), the bound, every move and how
//! it ended. Each move carries the state before it, the pose commanded and
//! the move's duration, its fresh frame (whose pose is the state after), the
//! patch match, its prediction error and how far off centre the target was
//! seen; each frame's camera stamp (epoch, seq,
//! capture instants) sits on the entity that names it, so command against
//! outcome and frame against time read straight off the record.

use super::{Body, CaptureInput, IntervalValue, Signal};
use crate::clock;
use crate::schemas::body::{camera_frame, gaze, gaze_step, KIND_GAZE};
use anybytes::Bytes;
use anyhow::{bail, Context, Result};
use soma_client::camera::{self, FrameStamp, Latest};
use soma_client::camera_model::{self, CameraCalibration};
use soma_client::gaze::{self as geometry, Gray, Pose};
use soma_client::motion::GotoBasis;
use std::time::{Duration, Instant};
use triblespace::core::metadata;
use triblespace::prelude::*;

/// A frame as the loop needs it.
#[derive(Clone, Debug)]
pub struct EyeFrame {
    /// The encoded frame, archived exactly.
    pub bytes: Bytes,
    pub mime: String,
    /// The camera's own stamp, when it gives one.
    pub stamp: Option<FrameStamp>,
    /// When the eye handed the frame out, on the clock of the stamp's
    /// `capture_mono_ns` (Soma's `x-soma-served-mono-ns`).
    pub served_mono_ns: Option<u64>,
    /// True only when Soma propagated producer-originated lower-bound timestamp
    /// proof (`x-soma-capture-bound: lower-bound`, from `SOMACAM1`
    /// `FLAG_CAPTURE_LOWER_BOUND`). False for legacy `flags = 0` producers and
    /// older Soma builds.
    pub capture_lower_bound: bool,
    /// When the frame was received.
    pub taken_at: IntervalValue,
}

/// A frame exposed after an instant, and the instant.
#[derive(Clone, Debug)]
pub struct Fresh {
    /// The eye's clock (the clock of `capture_mono_ns`) read when the call
    /// began: after everything the caller did before it.
    pub boundary_mono_ns: u64,
    pub frame: EyeFrame,
}

/// Where frames come from.
pub trait Eye {
    /// The calibration of the frames this eye returns.
    fn calibration(&self) -> Result<CameraCalibration>;
    /// The latest frame the eye holds, stamped, with when it was served.
    fn frame(&self) -> Result<EyeFrame>;
    /// A frame whose exposure began at or after the eye's clock when this
    /// was called, with that instant. [`run`] checks the stamp against the
    /// boundary itself; an eye that hands out an older frame stops the gaze.
    fn fresh_frame(&self) -> Result<Fresh>;
}

/// The oldest the frame aimed in may be when the eye serves it: capture to
/// served, on the eye's clock. The held camera runs at 10 frames a second
/// and its pipeline adds tens of milliseconds, so a healthy held frame is
/// well under this; an older one is a camera that stopped delivering.
pub const AIMED_IN_MAX_AGE: Duration = Duration::from_secs(1);

/// The oldest the frame a move was aimed from may be when Soma's control loop
/// takes the move (`max_age_ms`): up to [`AIMED_IN_MAX_AGE`] until served,
/// then a decode, a match and two state reads, over Wi-Fi.
pub const BASIS_MAX_AGE: Duration = Duration::from_secs(2);

/// The head pose read back, in the world (base) frame: Pollen's head pose is
/// the platform in the world frame and body yaw turns the motor mounts under
/// it, so the head's yaw is where it looks whatever the body's yaw.
#[derive(Clone, Debug)]
pub struct HeadReading {
    pub pose: Pose,
    /// The body's yaw, when the head reports it: the neck reaches
    /// [`NECK_YAW`] either side of it.
    pub body_yaw: Option<f64>,
    /// The state as the body reports it, kept verbatim as the capture's pose
    /// (the daemon's full state: head pose, body yaw, antennas).
    pub state: String,
}

/// How far the head may turn from the body: Pollen's `max_relative_yaw`
/// (65°, reachy-mini 1.15.1 `AnalyticalKinematics.ik`; Soma's
/// `control::kinematics::MAX_RELATIVE_YAW`). The gaze leaves the body's yaw
/// alone and does not aim past this.
pub const NECK_YAW: f64 = 65.0 * std::f64::consts::PI / 180.0;

/// Whether a world yaw is within the neck's reach over the body's yaw.
pub fn within_neck(yaw: f64, body: f64) -> bool {
    let d = (yaw - body).rem_euclid(std::f64::consts::TAU);
    let d = if d > std::f64::consts::PI {
        d - std::f64::consts::TAU
    } else {
        d
    };
    d.abs() <= NECK_YAW
}

/// The head as read and commanded. The one seam to change when the move goes
/// through Soma instead of the Pollen daemon.
pub trait Head {
    /// The head now.
    fn pose(&self) -> Result<HeadReading>;
    /// Move the head to `pose` (world frame) over `duration_s` and return once
    /// it settled. Antennas and body yaw stay where they are. `basis` names
    /// the frame the move was aimed from; a head that can order moves by it
    /// (Soma) refuses one from a frame not newer than the last it admitted.
    fn turn(&self, pose: &Pose, duration_s: f64, basis: Option<GotoBasis>) -> Result<()>;
}

#[derive(Clone, Copy, Debug)]
pub struct GazeSettings {
    /// Largest change of yaw and of pitch in one move, radians.
    pub max_step: f64,
    /// Centred when the target's ray is within this of the optical axis, radians.
    pub tolerance: f64,
    /// Most moves.
    pub iterations: usize,
    /// Each move's duration, seconds.
    pub duration_s: f64,
    /// Half the side of the patch that is searched for, pixels.
    pub patch_half: usize,
    /// How far from its predicted place the patch is searched, pixels.
    pub search_radius: usize,
    /// Correlation the patch must reach to count as found.
    pub min_score: f64,
    /// A move whose settled heading changed less than this on both axes did
    /// not happen, radians.
    pub min_motion: f64,
}

impl Default for GazeSettings {
    fn default() -> Self {
        Self {
            max_step: 0.3,
            tolerance: 1.5f64.to_radians(),
            iterations: 3,
            duration_s: 0.6,
            patch_half: 15,
            search_radius: 220,
            min_score: 0.7,
            min_motion: 0.002,
        }
    }
}

impl GazeSettings {
    pub fn validate(&self) -> Result<()> {
        let positive = |name: &str, v: f64| -> Result<()> {
            if !(v.is_finite() && v > 0.0) {
                bail!("{name} must be finite and positive, got {v}");
            }
            Ok(())
        };
        positive("max step", self.max_step)?;
        positive("tolerance", self.tolerance)?;
        positive("duration", self.duration_s)?;
        if self.max_step > 0.6 {
            bail!(
                "max step {} rad is over the 0.6 rad a gaze may take in one move",
                self.max_step
            );
        }
        if !(1..=5).contains(&self.iterations) {
            bail!("iterations must be 1 to 5, got {}", self.iterations);
        }
        Ok(())
    }
}

/// An axis of the head the gaze turns.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Axis {
    Yaw,
    Pitch,
    /// Yaw and pitch together.
    Both,
}

impl Axis {
    pub fn word(self) -> &'static str {
        match self {
            Axis::Yaw => "yaw",
            Axis::Pitch => "pitch",
            Axis::Both => "both",
        }
    }
}

/// A commanded change smaller than this on an axis is not judged, radians.
/// On the live head (pisib-patod, 8 Dec 2026) corrections under about 0.03
/// rad may not move at all, and a move drags the other axis by 0.01 to 0.05
/// rad, so a smaller command can be undone by the other axis's motion alone.
pub const JUDGED_CHANGE: f64 = 0.05;

/// An axis followed its command when it realised at least this fraction of
/// the change commanded on it, in its direction. The same measurement found a
/// continued move realising 60 to 81% and a move after a reversal 37 to 43%,
/// so a third lies below every move the head could make. On 8 Dec a pitch-up
/// from the low rest pose realised about a quarter on its first move and
/// nothing after; later the same day the same pitch-ups realised over 90%.
/// That block is a contact (at full extension and backward tilt the neck's
/// rear ball-joint retaining screws catch the body's outer plastic), so a
/// gaze ends `out_of_reach` there and never pushes harder into it.
pub const FOLLOWED_FRACTION: f64 = 1.0 / 3.0;

/// The axis that did not follow: a change of at least [`JUDGED_CHANGE`] was
/// commanded on it and less than [`FOLLOWED_FRACTION`] of it happened.
pub fn unfollowed(commanded: [f64; 2], realised: [f64; 2]) -> Option<Axis> {
    let missed = |k: usize| {
        commanded[k].abs() >= JUDGED_CHANGE
            && realised[k] * commanded[k].signum() < FOLLOWED_FRACTION * commanded[k].abs()
    };
    match (missed(0), missed(1)) {
        (true, true) => Some(Axis::Both),
        (true, false) => Some(Axis::Yaw),
        (false, true) => Some(Axis::Pitch),
        (false, false) => None,
    }
}

/// How a gaze ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Outcome {
    /// The target is within the tolerance of the optical axis.
    Centred,
    /// The patch was not found with confidence in a fresh frame.
    Lost,
    /// A move did not change the settled heading.
    Stuck,
    /// The iteration cap came first.
    Cap,
    /// The head cannot get there on this axis: seen after a move, the target
    /// lay past the neck's reach over the body (yaw), or the settled head did
    /// not follow the command on the axis ([`unfollowed`]).
    OutOfReach(Axis),
    /// The patch around the pixel is too flat to find again: one move, unchecked.
    Untextured,
    /// Something failed or could not be shown, and the loop stopped there;
    /// [`GazeRun::stopped`] says where and why. What happened before it is
    /// kept.
    Stopped,
}

impl Outcome {
    pub fn word(self) -> &'static str {
        match self {
            Outcome::Centred => "centred",
            Outcome::Lost => "lost",
            Outcome::Stuck => "stuck",
            Outcome::Cap => "cap",
            Outcome::OutOfReach(_) => "out_of_reach",
            Outcome::Untextured => "untextured",
            Outcome::Stopped => "stopped",
        }
    }
}

/// What became of a command sent to the head.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Delivery {
    /// The head took it and returned.
    Accepted,
    /// The turn failed: the command may or may not have reached the head.
    Unknown,
}

impl Delivery {
    pub fn word(self) -> &'static str {
        match self {
            Delivery::Accepted => "accepted",
            Delivery::Unknown => "unknown",
        }
    }
}

/// One move and what the fresh frame showed. Everything after the command is
/// optional: a move the loop stopped in keeps what was observed before it
/// stopped.
#[derive(Clone, Debug)]
pub struct GazeMove {
    /// The head reading sampled immediately before authorizing and dispatching
    /// this move (never carried across a preceding camera wait).
    pub before: HeadReading,
    pub step: geometry::Step,
    pub delivery: Delivery,
    /// The head read back immediately after the move settled (pre-exposure);
    /// absent when the readback failed. Combined with the matched pixel to
    /// compute the next world bearing under the explicit assumption that the
    /// head stays stationary between readback and exposure; the next move's
    /// neck check and step construction always re-read `head.pose()` right
    /// before dispatch.
    pub settled: Option<HeadReading>,
    /// The fresh frame's boundary on the eye's clock ([`Fresh`]).
    pub boundary_mono_ns: Option<u64>,
    pub fresh: Option<EyeFrame>,
    /// Where the target's bearing lands under the settled pose.
    pub predicted: Option<[f64; 2]>,
    pub search: Option<geometry::Search>,
}

impl GazeMove {
    pub fn found(&self) -> Option<geometry::Found> {
        self.search.and_then(|s| s.found)
    }
    /// The change of yaw and pitch commanded.
    pub fn commanded(&self) -> [f64; 2] {
        self.step.step
    }
    /// The change of yaw and pitch that happened: the settled heading minus
    /// the heading the move started from (yaw the short way round). Absent
    /// without a readback.
    pub fn realised(&self) -> Option<[f64; 2]> {
        let to = geometry::heading(&self.settled.as_ref()?.pose);
        let d = (to[0] - self.step.from[0]).rem_euclid(std::f64::consts::TAU);
        let yaw = if d > std::f64::consts::PI {
            d - std::f64::consts::TAU
        } else {
            d
        };
        Some([yaw, to[1] - self.step.from[1]])
    }
    /// Found minus predicted, pixels: the prediction error of the geometry
    /// under the SETTLED pose (calibration, parallax, timing). It says
    /// nothing about how far the head fell short; that is
    /// [`GazeRun::off_centre`].
    pub fn prediction_error(&self) -> Option<[f64; 2]> {
        let f = self.found()?;
        let p = self.predicted?;
        Some([f.at[0] - p[0], f.at[1] - p[1]])
    }
}

/// A whole gaze, ready to be recorded.
#[derive(Clone, Debug)]
pub struct GazeRun {
    pub pixel: [f64; 2],
    pub calibration: CameraCalibration,
    pub settings: GazeSettings,
    pub started_at: IntervalValue,
    pub aimed_in: EyeFrame,
    pub before: Pose,
    pub before_state: String,
    /// The body's yaw before the first move; the gaze does not change it.
    /// Each move's neck check uses the body yaw read just before it.
    pub body_yaw: Option<f64>,
    pub moves: Vec<GazeMove>,
    pub outcome: Outcome,
    /// With [`Outcome::Stopped`]: where the loop stopped and why.
    pub stopped: Option<String>,
}

impl GazeRun {
    /// The angle between the found target's ray and the predicted one, radians.
    pub fn prediction_error_angle(&self, m: &GazeMove) -> Option<f64> {
        let f = m.found()?;
        let p = m.predicted?;
        Some(geometry::angle(
            geometry::head_ray(&self.calibration, f.at)?,
            geometry::head_ray(&self.calibration, p)?,
        ))
    }
    /// How far from the optical axis the target was seen after a move, radians.
    pub fn off_centre(&self, m: &GazeMove) -> Option<f64> {
        let f = m.found()?;
        Some(geometry::angle(
            geometry::head_ray(&self.calibration, f.at)?,
            [1.0, 0.0, 0.0],
        ))
    }
}

/// A JPEG or PNG as greyscale, checked against the calibration's size.
pub fn grey(frame: &EyeFrame, calibration: &CameraCalibration) -> Result<(Vec<u8>, usize, usize)> {
    let image = image::load_from_memory(&frame.bytes)
        .with_context(|| format!("decode frame ({})", frame.mime))?
        .to_luma8();
    let (w, h) = image.dimensions();
    if (w, h) != (calibration.width, calibration.height) {
        bail!(
            "frame is {w}x{h} but the calibration is for {}x{}; a calibration is never rescaled silently",
            calibration.width,
            calibration.height
        );
    }
    Ok((image.into_raw(), w as usize, h as usize))
}

/// Run the loop. Moves the head.
pub fn run(
    eye: &impl Eye,
    head: &impl Head,
    pixel: [f64; 2],
    settings: GazeSettings,
) -> Result<GazeRun> {
    settings.validate()?;
    let calibration = eye.calibration()?;
    calibration.validate().map_err(anyhow::Error::msg)?;
    let (w, h) = (calibration.width as f64, calibration.height as f64);
    if !(pixel[0] >= -0.5 && pixel[0] < w - 0.5 && pixel[1] >= -0.5 && pixel[1] < h - 0.5) {
        bail!(
            "pixel ({}, {}) is outside the {w}x{h} frame",
            pixel[0],
            pixel[1]
        );
    }
    let started_at = clock::point_now()?;
    // The frame aimed in: the latest the eye holds when the gaze begins,
    // stamped, served no more than AIMED_IN_MAX_AGE after its capture, and
    // read before the head (the pose is read after the frame was served, and
    // the head is taken to be still between the two).
    let aimed_in = eye.frame()?;
    let (Some(stamp), Some(served)) = (aimed_in.stamp, aimed_in.served_mono_ns) else {
        bail!(
            "the frame to aim in has no capture stamp or no served instant; \
             its age cannot be shown (is Soma older than x-soma-served-mono-ns?)"
        );
    };
    if !aimed_in.capture_lower_bound {
        bail!(
            "the frame to aim in lacks producer lower-bound proof \
             (x-soma-capture-bound: lower-bound); upgrade Soma and soma-camera.py together"
        );
    }
    let age = served.checked_sub(stamp.capture_mono_ns).ok_or_else(|| {
        anyhow::anyhow!(
            "the frame to aim in was served at {served} ns, before its capture at {} ns \
             on the same clock",
            stamp.capture_mono_ns
        )
    })?;
    if age > AIMED_IN_MAX_AGE.as_nanos() as u64 {
        bail!(
            "the frame to aim in was {:.0} ms old when served (seq {}), over {:?}: \
             the camera is not delivering",
            age as f64 / 1e6,
            stamp.seq,
            AIMED_IN_MAX_AGE
        );
    }
    // The frame each move is aimed from: this one first, then the fresh
    // frame the target was last seen in.
    let mut aimed_from = GotoBasis {
        epoch: stamp.epoch,
        capture_mono_ns: stamp.capture_mono_ns,
    };
    let first = head.pose()?;
    let ray = geometry::head_ray(&calibration, pixel).ok_or_else(|| {
        anyhow::anyhow!(
            "pixel ({}, {}) has no trustworthy ray in this calibration (beyond the lens model's fold)",
            pixel[0],
            pixel[1]
        )
    })?;
    let mut target = geometry::bearing(&first.pose, ray);
    let (pixels, gw, gh) = grey(&aimed_in, &calibration)?;
    let mut template = geometry::template(
        &Gray {
            width: gw,
            height: gh,
            pixels: &pixels,
        },
        pixel,
        settings.patch_half,
    );
    let mut run = GazeRun {
        pixel,
        calibration: calibration.clone(),
        settings,
        started_at,
        aimed_in,
        before: first.pose,
        before_state: first.state.clone(),
        body_yaw: first.body_yaw,
        moves: Vec::new(),
        outcome: Outcome::Cap,
        stopped: None,
    };
    if geometry::angle(ray, [1.0, 0.0, 0.0]) < settings.tolerance {
        run.outcome = Outcome::Centred;
        return Ok(run);
    }
    let stop = |mut run: GazeRun, why: String| {
        run.outcome = Outcome::Stopped;
        run.stopped = Some(why);
        Ok(run)
    };
    for n in 1..=settings.iterations {
        // Read the head right before authorizing and dispatching every move,
        // never carrying a pose or body_yaw across a camera wait or patch match.
        let reading = match head.pose() {
            Ok(r) => r,
            Err(e) => {
                return stop(
                    run,
                    format!("before move {n}: failed to read head pose before dispatch: {e:#}"),
                );
            }
        };
        let Some(body_yaw) = reading.body_yaw else {
            return stop(
                run,
                format!("before move {n}: the head reported no body yaw, so the neck's reach cannot be checked"),
            );
        };
        let step = geometry::step_toward(&reading.pose, target, settings.max_step);
        if !within_neck(target[0], body_yaw)
            || !within_neck(geometry::heading(&step.pose)[0], body_yaw)
        {
            run.outcome = Outcome::OutOfReach(Axis::Yaw);
            return Ok(run);
        }
        let mut m = GazeMove {
            before: reading.clone(),
            step,
            delivery: Delivery::Unknown,
            settled: None,
            boundary_mono_ns: None,
            fresh: None,
            predicted: None,
            search: None,
        };
        if let Err(e) = head.turn(&m.step.pose, settings.duration_s, Some(aimed_from)) {
            run.moves.push(m);
            return stop(
                run,
                format!("move {n}: the turn failed, delivery unknown: {e:#}"),
            );
        }
        m.delivery = Delivery::Accepted;
        let settled = match head.pose() {
            Ok(r) => r,
            Err(e) => {
                run.moves.push(m);
                return stop(run, format!("move {n}: accepted, no readback: {e:#}"));
            }
        };
        let moved = {
            let (a, b) = (
                geometry::heading(&reading.pose),
                geometry::heading(&settled.pose),
            );
            (a[0] - b[0]).abs().max((a[1] - b[1]).abs()) >= settings.min_motion
        };
        m.predicted = geometry::pixel_of(&calibration, &settled.pose, target);
        m.settled = Some(settled.clone());
        let Fresh {
            boundary_mono_ns,
            frame: fresh,
        } = match eye.fresh_frame() {
            Ok(f) => f,
            Err(e) => {
                run.moves.push(m);
                return stop(
                    run,
                    format!("move {n}: accepted, read back, no fresh frame: {e:#}"),
                );
            }
        };
        m.boundary_mono_ns = Some(boundary_mono_ns);
        // The proof that the frame shows the settled head: the producer
        // attested a conservative lower-bound capture timestamp
        // (`capture_mono_ns <= true_exposure_mono`, via `FLAG_CAPTURE_LOWER_BOUND`
        // -> `x-soma-capture-bound: lower-bound`), and
        // `boundary_mono_ns <= capture_mono_ns <= served_mono_ns`.
        match check_fresh_frame(boundary_mono_ns, &fresh) {
            Ok(FreshCheck::Ready) => {}
            Ok(FreshCheck::TooEarly {
                epoch,
                seq,
                capture,
            }) => {
                run.moves.push(m);
                return stop(
                    run,
                    format!(
                        "move {n}: the frame offered as fresh (epoch {epoch} seq {seq}) was captured at {capture} ns, \
                         before the move's boundary {boundary_mono_ns} ns; it may show the head moving"
                    ),
                );
            }
            Err(e) => {
                run.moves.push(m);
                return stop(
                    run,
                    format!(
                        "move {n}: the frame offered as fresh failed freshness validation: {e:#}"
                    ),
                );
            }
        }
        m.fresh = Some(fresh);
        let Some(cut) = template.as_ref() else {
            // Nothing to find again: the one move stands unchecked.
            run.moves.push(m);
            run.outcome = Outcome::Untextured;
            return Ok(run);
        };
        let (pixels, gw, gh) = match grey(m.fresh.as_ref().expect("just set"), &calibration) {
            Ok(g) => g,
            Err(e) => {
                run.moves.push(m);
                return stop(
                    run,
                    format!("move {n}: the fresh frame did not decode: {e:#}"),
                );
            }
        };
        let image = Gray {
            width: gw,
            height: gh,
            pixels: &pixels,
        };
        m.search = m.predicted.map(|near| {
            geometry::locate(
                cut,
                &image,
                near,
                settings.search_radius,
                settings.min_score,
            )
        });
        let found = m.found();
        if let Some(f) = found {
            // Follow the target in the newest view: the lens draws it
            // differently away from where it was first cut.
            if let Some(recut) = geometry::template(&image, f.at, settings.patch_half) {
                template = Some(recut);
            }
        }
        let commanded = m.commanded();
        let realised = m.realised().expect("read back");
        let seen_in = m.fresh.as_ref().and_then(|f| f.stamp);
        run.moves.push(m);
        let seen = found.and_then(|f| geometry::head_ray(&calibration, f.at));
        if seen.is_some_and(|seen| geometry::angle(seen, [1.0, 0.0, 0.0]) < settings.tolerance) {
            run.outcome = Outcome::Centred;
            return Ok(run);
        }
        // What the head did is judged before what the eye saw: a move the
        // head could not make is the reason the target is still off (or out
        // of the search), and spending the remaining moves on it changes
        // nothing.
        if !moved {
            run.outcome = Outcome::Stuck;
            return Ok(run);
        }
        if let Some(axis) = unfollowed(commanded, realised) {
            run.outcome = Outcome::OutOfReach(axis);
            return Ok(run);
        }
        let Some(seen) = seen else {
            run.outcome = Outcome::Lost;
            return Ok(run);
        };
        // Next world bearing combines the matched pixel with `settled.pose`,
        // sampled right after the move settled (pre-exposure) under the
        // explicit assumption that the head stayed stationary until exposure.
        // The next iteration's neck check and step construction always re-read
        // `head.pose()` immediately before dispatch.
        target = geometry::bearing(&settled.pose, seen);
        let seen_in = seen_in.expect("a fresh frame passed its stamp check");
        aimed_from = GotoBasis {
            epoch: seen_in.epoch,
            capture_mono_ns: seen_in.capture_mono_ns,
        };
    }
    run.outcome = Outcome::Cap;
    Ok(run)
}

fn capture(
    fragment: &mut Fragment,
    run: &GazeRun,
    frame: &EyeFrame,
    state: &str,
    note: Option<String>,
) -> Result<Id> {
    let part = super::capture_fragment(
        &CaptureInput {
            signal: Signal::Vision {
                bytes: frame.bytes.clone(),
                mime: frame.mime.clone(),
                width: run.calibration.width as u64,
                height: run.calibration.height as u64,
            },
            pose: state.to_owned(),
            note,
        },
        frame.taken_at,
    )?;
    let id = part.root().expect("capture has one intrinsic root");
    *fragment += part;
    Ok(id)
}

fn pose_json(pose: &Pose) -> String {
    let [x, y, z, roll, pitch, yaw] = geometry::xyz_rpy(pose);
    serde_json::json!({"x": x, "y": y, "z": z, "roll": roll, "pitch": pitch, "yaw": yaw})
        .to_string()
}

/// The facts of a run: a vision capture per frame, a step entity per move,
/// and the gaze entity over them. Returns the gaze id with the fragment.
pub fn gaze_fragment(run: &GazeRun, note: Option<&str>) -> Result<(Id, Fragment)> {
    let mut fragment = Fragment::empty();
    let aimed_in = capture(
        &mut fragment,
        run,
        &run.aimed_in,
        &run.before_state,
        Some(match note {
            Some(n) => n.to_owned(),
            None => format!("gaze at ({:.1}, {:.1})", run.pixel[0], run.pixel[1]),
        }),
    )?;
    let mut steps = Vec::new();
    for (i, m) in run.moves.iter().enumerate() {
        // A fresh frame is only ever had after a readback, so its capture
        // carries the pre-exposure settled state read back after the move
        // (explicitly noted as assumed stationary until exposure).
        let fresh = match (&m.fresh, &m.settled) {
            (Some(frame), Some(settled)) => Some(capture(
                &mut fragment,
                run,
                frame,
                &settled.state,
                Some(format!(
                    "gaze move {} (pose sampled pre-exposure; assumed stationary until exposure)",
                    i + 1
                )),
            )?),
            _ => None,
        };
        let found = m.found();
        let error = m.prediction_error();
        let off_centre = run.off_centre(m);
        let commanded = fragment.put::<blobencodings::UTF8String, _>(pose_json(&m.step.pose));
        let before_state = fragment.put::<blobencodings::UTF8String, _>(m.before.state.clone());
        let delivery = fragment.put::<blobencodings::UTF8String, _>(m.delivery.word().to_owned());
        let after = m
            .settled
            .as_ref()
            .map(|r| fragment.put::<blobencodings::UTF8String, _>(r.state.clone()));
        let stamp = m.fresh.as_ref().and_then(|f| f.stamp);
        let fresh_served = m.fresh.as_ref().and_then(|f| f.served_mono_ns);
        let step = entity! {
            gaze_step::index: i as u64 + 1,
            gaze_step::commanded: commanded,
            gaze_step::duration: run.settings.duration_s,
            gaze_step::before: before_state,
            gaze_step::delivery: delivery,
            gaze_step::after?: after,
            gaze_step::fresh_after_mono_ns?: m.boundary_mono_ns,
            gaze_step::fresh?: fresh,
            gaze_step::found_u?: found.map(|f| f.at[0]),
            gaze_step::found_v?: found.map(|f| f.at[1]),
            gaze_step::prediction_error_u?: error.map(|r| r[0]),
            gaze_step::prediction_error_v?: error.map(|r| r[1]),
            gaze_step::off_centre?: off_centre,
            gaze_step::score?: m.search.map(|s| s.best).filter(|b| b.is_finite()),
            camera_frame::epoch?: stamp.map(|s| s.epoch),
            camera_frame::seq?: stamp.map(|s| s.seq),
            camera_frame::capture_unix_ns?: stamp.and_then(|s| u64::try_from(s.capture_unix_ns).ok()),
            camera_frame::capture_mono_ns?: stamp.map(|s| s.capture_mono_ns),
            camera_frame::served_mono_ns?: fresh_served,
        };
        steps.push(step.root().expect("step has one intrinsic root"));
        fragment += step;
    }
    let calibration = fragment.put::<blobencodings::UTF8String, _>(
        serde_json::to_string(&run.calibration).context("calibration as JSON")?,
    );
    let outcome = fragment.put::<blobencodings::UTF8String, _>(run.outcome.word().to_owned());
    let unreachable = match run.outcome {
        Outcome::OutOfReach(axis) => {
            Some(fragment.put::<blobencodings::UTF8String, _>(axis.word().to_owned()))
        }
        _ => None,
    };
    let stopped = run
        .stopped
        .as_ref()
        .map(|why| fragment.put::<blobencodings::UTF8String, _>(why.clone()));
    let stamp = run.aimed_in.stamp;
    let record = entity! {
        metadata::tag: &KIND_GAZE,
        metadata::created_at: run.started_at,
        gaze::aimed_in: aimed_in,
        gaze::u: run.pixel[0],
        gaze::v: run.pixel[1],
        gaze::calibration: calibration,
        gaze::max_step: run.settings.max_step,
        gaze::tolerance: run.settings.tolerance,
        gaze::outcome: outcome,
        gaze::out_of_reach_axis?: unreachable,
        gaze::stopped?: stopped,
        gaze::step*: steps.iter(),
        camera_frame::epoch?: stamp.map(|s| s.epoch),
        camera_frame::seq?: stamp.map(|s| s.seq),
        camera_frame::capture_unix_ns?: stamp.and_then(|s| u64::try_from(s.capture_unix_ns).ok()),
        camera_frame::capture_mono_ns?: stamp.map(|s| s.capture_mono_ns),
        camera_frame::served_mono_ns?: run.aimed_in.served_mono_ns,
    };
    let id = record.root().expect("gaze has one intrinsic root");
    fragment += record;
    Ok((id, fragment))
}

/// Soma's held camera and the calibration it serves.
pub struct SomaEye {
    client: reqwest::blocking::Client,
    base: String,
    /// How long [`Eye::fresh_frame`] waits for a frame begun after the call.
    pub fresh_timeout: Duration,
}

impl SomaEye {
    pub fn new(base: &str) -> Result<Self> {
        Ok(Self {
            client: reqwest::blocking::Client::builder()
                .timeout(Duration::from_secs(10))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .context("build Soma HTTP client")?,
            base: base.trim_end_matches('/').to_owned(),
            fresh_timeout: Duration::from_secs(3),
        })
    }

    fn latest(&self) -> Result<EyeFrame> {
        let Latest {
            stamp,
            served_mono_ns,
            capture_lower_bound,
            jpeg,
        } = camera::latest(&self.client, &self.base)
            .with_context(|| format!("take a frame from Soma at {}", self.base))?;
        Ok(EyeFrame {
            bytes: Bytes::from_source(jpeg),
            mime: "image/jpeg".to_owned(),
            stamp: Some(stamp),
            served_mono_ns,
            capture_lower_bound,
            taken_at: clock::point_now()?,
        })
    }

    fn latest_with_timeout(&self, timeout: Duration) -> Result<EyeFrame> {
        let Latest {
            stamp,
            served_mono_ns,
            capture_lower_bound,
            jpeg,
        } = camera::latest_with_timeout(&self.client, &self.base, timeout)
            .with_context(|| format!("take a frame from Soma at {}", self.base))?;
        Ok(EyeFrame {
            bytes: Bytes::from_source(jpeg),
            mime: "image/jpeg".to_owned(),
            stamp: Some(stamp),
            served_mono_ns,
            capture_lower_bound,
            taken_at: clock::point_now()?,
        })
    }
}

enum FreshCheck {
    Ready,
    TooEarly { epoch: u64, seq: u64, capture: u64 },
}

fn check_fresh_frame(boundary_mono_ns: u64, frame: &EyeFrame) -> Result<FreshCheck> {
    let stamp = frame.stamp.ok_or_else(|| {
        anyhow::anyhow!(
            "the eye gave a frame without a capture stamp; its freshness cannot be shown"
        )
    })?;
    let served = frame.served_mono_ns.ok_or_else(|| {
        anyhow::anyhow!(
            "the eye did not say when it served (x-soma-served-mono-ns); \
             a frame exposed after the move cannot be verified against its served instant"
        )
    })?;
    if !frame.capture_lower_bound {
        bail!(
            "the frame (epoch {} seq {}) carries no producer lower-bound timestamp proof \
             (x-soma-capture-bound: lower-bound); upgrade Soma and soma-camera.py together",
            stamp.epoch,
            stamp.seq
        );
    }
    if stamp.capture_mono_ns > served {
        bail!(
            "the frame (epoch {} seq {}) was captured at {} ns, after its own served instant {served} ns on the same clock",
            stamp.epoch,
            stamp.seq,
            stamp.capture_mono_ns
        );
    }
    if stamp.capture_mono_ns < boundary_mono_ns {
        Ok(FreshCheck::TooEarly {
            epoch: stamp.epoch,
            seq: stamp.seq,
            capture: stamp.capture_mono_ns,
        })
    } else {
        Ok(FreshCheck::Ready)
    }
}

impl Eye for SomaEye {
    fn calibration(&self) -> Result<CameraCalibration> {
        camera_model::fetch(&self.client, &self.base)
            .with_context(|| format!("read the camera calibration from Soma at {}", self.base))
    }

    fn frame(&self) -> Result<EyeFrame> {
        self.latest()
    }

    /// The first answer is served after this call began, so its served
    /// instant is the boundary; then the latest frame is taken until one carries
    /// producer lower-bound proof (`x-soma-capture-bound: lower-bound`) with
    /// `boundary <= capture_mono_ns <= served_mono_ns`. Each HTTP fetch is
    /// bounded to the remaining time before `fresh_timeout`.
    fn fresh_frame(&self) -> Result<Fresh> {
        wait_fresh(
            |remaining| self.latest_with_timeout(remaining),
            self.fresh_timeout,
            Duration::from_millis(15),
        )
    }
}

/// The first frame with producer lower-bound proof captured at or past
/// `first`'s served instant and no later than its own served instant, taking
/// frames from `fetch(remaining)` within total `timeout` (measured from before
/// the first fetch, with every retry capped to the remaining time).
pub fn wait_fresh(
    mut fetch: impl FnMut(Duration) -> Result<EyeFrame>,
    timeout: Duration,
    pause: Duration,
) -> Result<Fresh> {
    let deadline = Instant::now() + timeout;
    let first_budget = deadline.saturating_duration_since(Instant::now());
    if first_budget.is_zero() {
        bail!("no fresh frame within {timeout:?} (zero budget before first request)");
    }
    let first = fetch(first_budget)?;
    if Instant::now() > deadline {
        bail!("no fresh frame within {timeout:?} (first request exceeded deadline)");
    }
    let boundary = first.served_mono_ns.ok_or_else(|| {
        anyhow::anyhow!(
            "the eye did not say when it served (x-soma-served-mono-ns); \
             a frame exposed after the move cannot be told from one exposed before it"
        )
    })?;
    let mut frame = first;
    loop {
        match check_fresh_frame(boundary, &frame)? {
            FreshCheck::Ready => {
                if Instant::now() > deadline {
                    let seq = frame.stamp.map(|s| s.seq).unwrap_or(0);
                    bail!(
                        "no frame captured at or after {boundary} ns within {timeout:?} \
                         (seq {seq} arrived after the deadline)"
                    );
                }
                return Ok(Fresh {
                    boundary_mono_ns: boundary,
                    frame,
                });
            }
            FreshCheck::TooEarly { seq, capture, .. } => {
                let now = Instant::now();
                if now >= deadline {
                    bail!(
                        "no frame captured at or after {boundary} ns within {timeout:?} \
                         (the latest, seq {seq}, was captured at {capture} ns)"
                    );
                }
                let remaining = deadline.saturating_duration_since(now);
                let sleep_for = pause.min(remaining);
                if !sleep_for.is_zero() {
                    std::thread::sleep(sleep_for);
                }
                let next_budget = deadline.saturating_duration_since(Instant::now());
                if next_budget.is_zero() {
                    bail!(
                        "no frame captured at or after {boundary} ns within {timeout:?} \
                         (the latest, seq {seq}, was captured at {capture} ns)"
                    );
                }
                frame = fetch(next_budget)?;
            }
        }
    }
}

/// CLI entry point for `body gaze`: resolves optional `--workspace` and runs
/// preflight WRITE admission + gaze + record on a single opened store per process.
#[allow(clippy::too_many_arguments)]
pub(crate) fn gaze_with_workspace(
    workspace: &crate::cli_workspace::WorkspaceArgs,
    pile: std::path::PathBuf,
    key: Option<std::path::PathBuf>,
    eye: &impl Eye,
    head: &impl Head,
    pixel: [f64; 2],
    settings: GazeSettings,
    note: Option<&str>,
) -> Result<(Id, GazeRun)> {
    workspace.scoped(pile, key, |storage| {
        Body::with_storage(storage).gaze(eye, head, pixel, settings, note)
    })
}

impl Body {
    /// Publish a run's facts; returns the gaze id.
    pub fn record_gaze(&self, run: &GazeRun, note: Option<&str>) -> Result<Id> {
        let (id, fragment) = gaze_fragment(run, note)?;
        self.publish_fragment(fragment)?;
        Ok(id)
    }

    /// Verify storage, signing key, and Body WRITE admission before any head
    /// motion, then run the gaze loop and record its facts — opening the pile
    /// at most once for the whole operation.
    pub fn gaze(
        &self,
        eye: &impl Eye,
        head: &impl Head,
        pixel: [f64; 2],
        settings: GazeSettings,
        note: Option<&str>,
    ) -> Result<(Id, GazeRun)> {
        self.scope_storage(|scoped| {
            let body = Body::with_storage(scoped.clone());
            body.verify_write_ready()?;
            let run = run(eye, head, pixel, settings)?;
            let id = body.record_gaze(&run, note)?;
            Ok((id, run))
        })
    }
}

#[cfg(test)]
mod tests;
