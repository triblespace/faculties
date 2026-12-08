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
//! (today the Pollen daemon through Body's existing goto; Soma's `/motion/goto`
//! once Soma owns the Wireless's motors, by implementing [`Head`] there).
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
use soma_client::camera::{self, FrameStamp};
use soma_client::camera_model::{self, CameraCalibration};
use soma_client::gaze::{self as geometry, Gray, Pose};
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
    /// When the frame was received.
    pub taken_at: IntervalValue,
}

/// Where frames come from.
pub trait Eye {
    /// The calibration of the frames this eye returns.
    fn calibration(&self) -> Result<CameraCalibration>;
    /// The latest frame.
    fn frame(&self) -> Result<EyeFrame>;
    /// A frame whose capture began after this call: never one already in
    /// flight when the head stopped.
    fn fresh_frame(&self) -> Result<EyeFrame>;
}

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

/// Whether a world yaw is within the neck's reach over `body_yaw`.
pub fn within_neck(yaw: f64, body_yaw: Option<f64>) -> bool {
    let Some(body) = body_yaw else { return true };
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
    /// it settled. Antennas and body yaw stay where they are.
    fn turn(&self, pose: &Pose, duration_s: f64) -> Result<()>;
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
        }
    }
}

/// One move and what the fresh frame showed.
#[derive(Clone, Debug)]
pub struct GazeMove {
    pub step: geometry::Step,
    pub settled: Pose,
    pub settled_state: String,
    pub fresh: EyeFrame,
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
    /// the heading the move started from (yaw the short way round).
    pub fn realised(&self) -> [f64; 2] {
        let to = geometry::heading(&self.settled);
        let d = (to[0] - self.step.from[0]).rem_euclid(std::f64::consts::TAU);
        let yaw = if d > std::f64::consts::PI {
            d - std::f64::consts::TAU
        } else {
            d
        };
        [yaw, to[1] - self.step.from[1]]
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
    pub body_yaw: Option<f64>,
    pub moves: Vec<GazeMove>,
    pub outcome: Outcome,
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
    let aimed_in = eye.frame()?;
    let HeadReading {
        pose: before,
        body_yaw,
        state: before_state,
    } = head.pose()?;
    let ray = geometry::head_ray(&calibration, pixel).ok_or_else(|| {
        anyhow::anyhow!(
            "pixel ({}, {}) has no trustworthy ray in this calibration (beyond the lens model's fold)",
            pixel[0],
            pixel[1]
        )
    })?;
    let mut target = geometry::bearing(&before, ray);
    if !within_neck(target[0], body_yaw) {
        bail!(
            "pixel ({}, {}) lies at yaw {:.1}°, past the neck's {:.0}° either side of the body's yaw {:.1}°; \
             the gaze does not turn the body: turn it first (body act), then gaze",
            pixel[0],
            pixel[1],
            target[0].to_degrees(),
            NECK_YAW.to_degrees(),
            body_yaw.unwrap_or_default().to_degrees()
        );
    }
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
        before,
        before_state,
        body_yaw,
        moves: Vec::new(),
        outcome: Outcome::Cap,
    };
    if geometry::angle(ray, [1.0, 0.0, 0.0]) < settings.tolerance {
        run.outcome = Outcome::Centred;
        return Ok(run);
    }
    let mut pose = before;
    for _ in 0..settings.iterations {
        let step = geometry::step_toward(&pose, target, settings.max_step);
        head.turn(&step.pose, settings.duration_s)?;
        let HeadReading {
            pose: settled,
            state: settled_state,
            ..
        } = head.pose()?;
        let fresh = eye.fresh_frame()?;
        let predicted = geometry::pixel_of(&calibration, &settled, target);
        let moved = {
            let (a, b) = (geometry::heading(&pose), geometry::heading(&settled));
            (a[0] - b[0]).abs().max((a[1] - b[1]).abs()) >= settings.min_motion
        };
        let Some(cut) = template.as_ref() else {
            // Nothing to find again: the one move stands unchecked.
            run.moves.push(GazeMove {
                step,
                settled,
                settled_state,
                fresh,
                predicted,
                search: None,
            });
            run.outcome = Outcome::Untextured;
            return Ok(run);
        };
        let (pixels, gw, gh) = grey(&fresh, &calibration)?;
        let image = Gray {
            width: gw,
            height: gh,
            pixels: &pixels,
        };
        let search = predicted.map(|near| {
            geometry::locate(
                cut,
                &image,
                near,
                settings.search_radius,
                settings.min_score,
            )
        });
        let found = search.and_then(|s| s.found);
        if let Some(f) = found {
            // Follow the target in the newest view: the lens draws it
            // differently away from where it was first cut.
            if let Some(recut) = geometry::template(&image, f.at, settings.patch_half) {
                template = Some(recut);
            }
        }
        run.moves.push(GazeMove {
            step,
            settled,
            settled_state,
            fresh,
            predicted,
            search,
        });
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
        let last = run.moves.last().expect("just pushed");
        if let Some(axis) = unfollowed(last.commanded(), last.realised()) {
            run.outcome = Outcome::OutOfReach(axis);
            return Ok(run);
        }
        let Some(seen) = seen else {
            run.outcome = Outcome::Lost;
            return Ok(run);
        };
        target = geometry::bearing(&settled, seen);
        if !within_neck(target[0], body_yaw) {
            run.outcome = Outcome::OutOfReach(Axis::Yaw);
            return Ok(run);
        }
        pose = settled;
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
    let mut before = run.before_state.as_str();
    for (i, m) in run.moves.iter().enumerate() {
        let fresh = capture(
            &mut fragment,
            run,
            &m.fresh,
            &m.settled_state,
            Some(format!("gaze move {}", i + 1)),
        )?;
        let found = m.found();
        let error = m.prediction_error();
        let off_centre = run.off_centre(m);
        let commanded = fragment.put::<blobencodings::UTF8String, _>(pose_json(&m.step.pose));
        let before_state = fragment.put::<blobencodings::UTF8String, _>(before.to_owned());
        before = &m.settled_state;
        let stamp = m.fresh.stamp;
        let step = entity! {
            gaze_step::index: i as u64 + 1,
            gaze_step::commanded: commanded,
            gaze_step::duration: run.settings.duration_s,
            gaze_step::before: before_state,
            gaze_step::fresh: fresh,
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
        gaze::step*: steps.iter(),
        camera_frame::epoch?: stamp.map(|s| s.epoch),
        camera_frame::seq?: stamp.map(|s| s.seq),
        camera_frame::capture_unix_ns?: stamp.and_then(|s| u64::try_from(s.capture_unix_ns).ok()),
        camera_frame::capture_mono_ns?: stamp.map(|s| s.capture_mono_ns),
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
                .build()
                .context("build Soma HTTP client")?,
            base: base.trim_end_matches('/').to_owned(),
            fresh_timeout: Duration::from_secs(3),
        })
    }

    fn latest(&self) -> Result<(FrameStamp, EyeFrame)> {
        let (stamp, jpeg) = camera::latest(&self.client, &self.base)
            .with_context(|| format!("take a frame from Soma at {}", self.base))?;
        let frame = EyeFrame {
            bytes: Bytes::from_source(jpeg),
            mime: "image/jpeg".to_owned(),
            stamp: Some(stamp),
            taken_at: clock::point_now()?,
        };
        Ok((stamp, frame))
    }
}

impl Eye for SomaEye {
    fn calibration(&self) -> Result<CameraCalibration> {
        camera_model::fetch(&self.client, &self.base)
            .with_context(|| format!("read the camera calibration from Soma at {}", self.base))
    }

    fn frame(&self) -> Result<EyeFrame> {
        Ok(self.latest()?.1)
    }

    /// The latest frame when this is called may have been exposed before the
    /// head stopped, and so may the one after it, which could already be
    /// exposing; the second after it began after the call.
    fn fresh_frame(&self) -> Result<EyeFrame> {
        let (first, _) = self.latest()?;
        let deadline = Instant::now() + self.fresh_timeout;
        loop {
            let (stamp, frame) = self.latest()?;
            if stamp.epoch != first.epoch || stamp.seq >= first.seq + 2 {
                return Ok(frame);
            }
            if Instant::now() >= deadline {
                bail!(
                    "Soma's camera gave no new frame within {:?} (still at seq {})",
                    self.fresh_timeout,
                    stamp.seq
                );
            }
            std::thread::sleep(Duration::from_millis(15));
        }
    }
}

impl Body {
    /// Publish a run's facts; returns the gaze id.
    pub fn record_gaze(&self, run: &GazeRun, note: Option<&str>) -> Result<Id> {
        let (id, fragment) = gaze_fragment(run, note)?;
        self.publish_fragment(fragment)?;
        Ok(id)
    }
}

#[cfg(test)]
mod tests;
