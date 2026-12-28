//! The head through Soma, for when Soma holds the Wireless's motors: `/state`,
//! `/motion/goto`, `/motion/wake`, `/motion/sleep` and `/motors/torque`
//! behind the same verbs as the Pollen daemon path in [`super::device`].
//!
//! Three differences from the daemon, all Soma's on purpose:
//! - A goto names every channel (head as a 4x4 pose, body yaw, antennas). A
//!   verb that moves only some of them fills the rest from `/state`, as read
//!   just before.
//! - Soma accepts a goto while torque is off, writes the goal the servos
//!   ignore, and answers `done`. So every move here reads `torque` first and
//!   refuses on a limp body ("wake first"); it never wakes the head by itself.
//! - A goto resolves when its motion ends, so nothing here sleeps and hopes.
//!
//! Soma's refusals (409 stale or too-old basis, 422 safety) are shown as Soma
//! wrote them. Antennas are `[right, left]` here as in Pollen's REST: both
//! stacks carry the controller's order (`ANTENNAS_IDS = [17, 18]`, right then
//! left), so Body's 8th and 9th reals pass through unchanged.

use super::device::{Action, ActionReceipt, GestureStep, PoseObservation, Slept};
use super::gaze::{HeadReading, BASIS_MAX_AGE};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use soma_client::gaze::{pose_from_xyz_rpy, xyz_rpy, Pose, IDENTITY};
use soma_client::motion::GotoBasis;
use std::time::Duration;

/// Soma's INIT antennas (and Pollen's `INIT_ANTENNAS_JOINT_POSITIONS`).
const INIT_ANTENNAS: [f64; 2] = [-0.1745, 0.1745];
/// Soma's sleep pose (`Target::sleep`, Pollen's `SLEEP_HEAD_POSE`).
const SLEEP_HEAD: Pose = [
    [0.911, 0.004, 0.413, -0.021],
    [-0.004, 1.0, -0.001, 0.001],
    [-0.413, -0.001, 0.911, -0.044],
    [0.0, 0.0, 0.0, 1.0],
];
/// Pollen's `goto_sleep` thresholds, in its "magic" units (millimetres of
/// translation plus degrees of rotation): within 10 of the sleep pose it does
/// not move; over 30 from INIT it lifts to INIT for 1 s, pauses 0.2 s, then
/// sleeps (reachy_mini 1.15.1, `daemon/backend/abstract.py`).
const ASLEEP_WITHIN: f64 = 10.0;
const LIFT_OVER: f64 = 30.0;
const LIFT: f64 = 1.0;
const LIFT_PAUSE: Duration = Duration::from_millis(200);
/// What the status probe of `--motion auto` may cost.
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

const LIMP: &str = "the head is limp (torque off): Soma would accept a goto and \
                    move nothing, so nothing was sent; wake first (`body wake`)";

/// One full-body goal, as Soma's `/motion/goto` takes it.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize)]
pub struct Target {
    pub head: Pose,
    pub body_yaw: f64,
    /// `[right, left]`.
    pub antennas: [f64; 2],
}

/// Soma's `/state`, the parts Body moves by, and the whole as it came.
#[derive(Clone, Debug)]
pub struct SomaState {
    pub raw: Value,
    pub head: Pose,
    pub body_yaw: f64,
    pub antennas: [f64; 2],
    pub torque: bool,
}

impl SomaState {
    fn target(&self) -> Target {
        Target {
            head: self.head,
            body_yaw: self.body_yaw,
            antennas: self.antennas,
        }
    }

    /// Body's 9 reals: x, y, z, roll, pitch, yaw, body yaw, antenna right,
    /// antenna left.
    pub fn reals(&self) -> [f64; 9] {
        let [x, y, z, roll, pitch, yaw] = xyz_rpy(&self.head);
        [
            x,
            y,
            z,
            roll,
            pitch,
            yaw,
            self.body_yaw,
            self.antennas[0],
            self.antennas[1],
        ]
    }

    /// The state in the daemon's shape (head pose as x..yaw, body yaw,
    /// antennas), with torque and Soma's own state beside it.
    fn view(&self) -> Value {
        let [x, y, z, roll, pitch, yaw] = xyz_rpy(&self.head);
        json!({
            "head_pose": {"x": x, "y": y, "z": z, "roll": roll, "pitch": pitch, "yaw": yaw},
            "body_yaw": self.body_yaw,
            "antennas_position": self.antennas,
            "torque": self.torque,
            "soma": self.raw,
        })
    }
}

fn parse_state(raw: Value) -> Result<SomaState> {
    let head: Pose = serde_json::from_value(raw["head_pose"].clone())
        .with_context(|| format!("Soma state has no 4x4 head_pose: {raw}"))?;
    let joints = &raw["joints"];
    let body_yaw = joints["body_yaw"]
        .as_f64()
        .with_context(|| format!("Soma state has no joints.body_yaw: {raw}"))?;
    let antennas: [f64; 2] = serde_json::from_value(joints["antennas"].clone())
        .with_context(|| format!("Soma state has no joints.antennas pair: {raw}"))?;
    let torque = raw["torque"]
        .as_bool()
        .with_context(|| format!("Soma state has no torque: {raw}"))?;
    Ok(SomaState {
        raw,
        head,
        body_yaw,
        antennas,
        torque,
    })
}

/// Pollen's `distance_between_poses` "magic" distance: translation in
/// millimetres plus the rotation between the two in degrees.
fn magic(a: &Pose, b: &Pose) -> f64 {
    let millimetres = (0..3)
        .map(|r| (a[r][3] - b[r][3]).powi(2))
        .sum::<f64>()
        .sqrt()
        * 1000.0;
    // trace(Ra^T Rb)
    let trace: f64 = (0..3)
        .flat_map(|r| (0..3).map(move |c| (r, c)))
        .map(|(r, c)| a[r][c] * b[r][c])
        .sum();
    millimetres + ((trace - 1.0) / 2.0).clamp(-1.0, 1.0).acos().to_degrees()
}

#[derive(Clone, Debug)]
pub struct SomaHead {
    client: reqwest::blocking::Client,
    base: String,
}

impl SomaHead {
    /// Construction never contacts Soma.
    pub fn new(base: &str) -> Result<Self> {
        Ok(Self {
            client: reqwest::blocking::Client::builder()
                .timeout(Duration::from_secs(10))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .context("build Soma HTTP client")?,
            base: base.trim_end_matches('/').to_owned(),
        })
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    fn get(&self, path: &str, timeout: Option<Duration>) -> Result<Value> {
        let url = self.url(path);
        let mut request = self.client.get(&url);
        if let Some(timeout) = timeout {
            request = request.timeout(timeout);
        }
        let response = request
            .send()
            .with_context(|| format!("GET {url}: is Soma running?"))?;
        let status = response.status();
        let body = response.text().unwrap_or_default();
        if !status.is_success() {
            bail!("GET {url} → {status}: {body}");
        }
        serde_json::from_str(&body).with_context(|| format!("parse JSON from {url}"))
    }

    fn post(&self, path: &str, body: Option<&Value>, timeout: Duration) -> Result<()> {
        let url = self.url(path);
        let mut request = self.client.post(&url).timeout(timeout);
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request
            .send()
            .with_context(|| format!("POST {url}: is Soma running?"))?;
        let status = response.status();
        if !status.is_success() {
            let answer = response.text().unwrap_or_default();
            bail!("POST {url} → {status}: {answer}");
        }
        Ok(())
    }

    /// Soma's daemon-compat status: backend, motors, audio, camera.
    pub fn status(&self) -> Result<Value> {
        self.get("/api/daemon/status", None)
    }

    /// Whether Soma says it holds the motor bus ("live motors on /dev/..."),
    /// rather than mock motors. Unreachable or unreadable counts as no.
    pub fn holds_live_motors(&self) -> bool {
        self.get("/api/daemon/status", Some(PROBE_TIMEOUT))
            .ok()
            .and_then(|status| status["motors"].as_str().map(str::to_owned))
            .is_some_and(|motors| motors.starts_with("live motors"))
    }

    pub fn state(&self) -> Result<SomaState> {
        parse_state(self.get("/state", None)?)
    }

    /// The state, refused unless torque is on.
    fn awake(&self) -> Result<SomaState> {
        let state = self.state()?;
        if !state.torque {
            bail!(LIMP);
        }
        Ok(state)
    }

    /// One goto; returns when Soma says the motion ended. With a basis, Soma
    /// refuses it if the frame is not newer than the last admitted one or is
    /// older than [`BASIS_MAX_AGE`] when the control loop takes it.
    pub fn goto(&self, target: &Target, duration_s: f64, basis: Option<GotoBasis>) -> Result<()> {
        let mut request = json!({ "target": target, "duration_s": duration_s });
        if let Some(basis) = basis {
            request["basis"] = json!(basis);
            request["max_age_ms"] = json!(BASIS_MAX_AGE.as_millis() as u64);
        }
        let wait = Duration::try_from_secs_f64(duration_s.max(0.0))
            .context("duration must be finite")?
            + Duration::from_secs(10);
        self.post("/motion/goto", Some(&request), wait)
    }

    /// Read one mic-array direction-of-arrival snapshot from Soma (`GET /audio/direction`).
    /// `Ok(None)` means audio direction is disabled or the board is absent; HTTP/transport
    /// failures stay `Err`.
    pub fn audio_direction(&self) -> Result<Option<soma_client::audio_direction::Reading>> {
        soma_client::audio_direction::read(&self.client, &self.base)
    }

    pub fn pose(&self) -> Result<PoseObservation> {
        let state = self.state()?;
        let touch = self
            .audio_direction()
            .ok()
            .flatten()
            .map(|reading| {
                json!({"angle": reading.angle_radians, "speech_detected": reading.speech_detected})
            });
        Ok(PoseObservation {
            state: state.view(),
            status: self.status().ok(),
            touch,
        })
    }

    /// Torque on, pinned to the present pose, then 2 s to INIT (Soma's wake).
    pub fn wake(&self) -> Result<()> {
        self.post("/motion/wake", None, Duration::from_secs(15))
    }

    /// Pollen's sleep, through Soma: lift to INIT first when far from it,
    /// ease into the sleep pose, then torque off, so it ends limp as Pollen's
    /// does. A limp head already at the sleep pose is left as it is; a limp
    /// head anywhere else is not energized to be put to sleep.
    pub fn sleep(&self) -> Result<Slept> {
        let state = self.state()?;
        let asleep = magic(&state.head, &SLEEP_HEAD) <= ASLEEP_WITHIN;
        if !state.torque {
            if asleep {
                return Ok(Slept::Already);
            }
            bail!(
                "the head is limp (torque off) away from the sleep pose, and is not \
                 energized to be moved there; wake first (`body wake`), then sleep"
            );
        }
        if !asleep {
            if magic(&state.head, &IDENTITY) > LIFT_OVER {
                let init = Target {
                    head: IDENTITY,
                    body_yaw: 0.0,
                    antennas: INIT_ANTENNAS,
                };
                self.goto(&init, LIFT, None)?;
                std::thread::sleep(LIFT_PAUSE);
            }
            self.post("/motion/sleep", None, Duration::from_secs(15))?;
        }
        self.post(
            "/motors/torque",
            Some(&json!({"on": false})),
            Duration::from_secs(10),
        )?;
        Ok(Slept::Now)
    }

    pub fn act(&self, action: &Action) -> Result<ActionReceipt> {
        action.validate()?;
        self.awake()?;
        let target = |p: &[f64; 9]| Target {
            head: pose_from_xyz_rpy([p[0], p[1], p[2], p[3], p[4], p[5]]),
            body_yaw: p[6],
            antennas: [p[7], p[8]],
        };
        match action {
            Action::Pose {
                pose,
                duration,
                immediate,
            } => {
                if *immediate {
                    // A goto of no duration writes the goal on the next tick:
                    // the daemon's set_target.
                    self.goto(&target(pose), 0.0, None)?;
                    Ok(ActionReceipt::Snapped)
                } else {
                    self.goto(&target(pose), duration.as_secs_f64(), None)?;
                    Ok(ActionReceipt::Moved {
                        duration: *duration,
                    })
                }
            }
            // Soma's motor stream is loopback-only; over the network a chunk
            // is a run of short gotos, each over one interval. Soma carries
            // the velocity of one into the next only when they overlap, and
            // these do not, so each waypoint starts from rest.
            Action::Chunk { poses, interval } => {
                for pose in poses {
                    self.goto(&target(pose), interval.as_secs_f64(), None)?;
                }
                Ok(ActionReceipt::Streamed {
                    waypoints: poses.len(),
                    interval: *interval,
                })
            }
        }
    }

    /// A gesture's steps, each channel a step leaves alone held where the
    /// state read before the gesture had it.
    pub fn gesture(&self, steps: &[GestureStep]) -> Result<()> {
        let start = self.awake()?.target();
        for step in steps {
            let target = Target {
                head: step.head.map(pose_from_xyz_rpy).unwrap_or(start.head),
                body_yaw: step.body_yaw.unwrap_or(start.body_yaw),
                antennas: step.antennas.unwrap_or(start.antennas),
            };
            self.goto(&target, step.duration, None)?;
        }
        Ok(())
    }

    /// The 9 reals of the state, for `body observe`.
    pub fn reals(&self) -> Result<[f64; 9]> {
        Ok(self.state()?.reals())
    }
}

/// The gaze reads Soma's state and turns the head through `/motion/goto`
/// with the basis of the frame the move was aimed from, so Soma refuses a
/// move derived from an older or too-old frame. Antennas and body yaw are
/// sent as read just before (Soma needs every channel): the gaze does not
/// change them, though the measured body yaw may differ from the last one
/// commanded by the servo's own error.
impl super::gaze::Head for SomaHead {
    fn pose(&self) -> Result<HeadReading> {
        let state = self.state()?;
        Ok(HeadReading {
            pose: state.head,
            body_yaw: Some(state.body_yaw),
            state: state.raw.to_string(),
        })
    }

    fn turn(&self, pose: &Pose, duration_s: f64, basis: Option<GotoBasis>) -> Result<()> {
        if !pose.iter().flatten().all(|v| v.is_finite()) {
            bail!("head pose values must be finite");
        }
        let state = self.awake()?;
        self.goto(
            &Target {
                head: *pose,
                body_yaw: state.body_yaw,
                antennas: state.antennas,
            },
            duration_s,
            basis,
        )?;
        std::thread::sleep(super::device::GAZE_SETTLE);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A whole gaze through a running Soma on MOCK motors: its held camera,
    /// its calibration and its `/motion/goto` admission of each move's basis.
    /// Wakes and moves the head it is pointed at, so it is ignored unless run
    /// by name with `BODY_TEST_SOMA_MOCK` naming such a Soma; it refuses one
    /// that reports live motors.
    #[test]
    #[ignore]
    fn a_gaze_through_a_mock_soma() {
        let base = std::env::var("BODY_TEST_SOMA_MOCK").expect("BODY_TEST_SOMA_MOCK");
        let head = SomaHead::new(&base).unwrap();
        let motors = head.status().unwrap()["motors"].clone();
        assert_eq!(motors, "mock motors", "refusing to move {base}");
        head.wake().unwrap();
        let eye = super::super::gaze::SomaEye::new(&base).unwrap();
        let settings = super::super::gaze::GazeSettings::default();
        let calibration = super::super::gaze::Eye::calibration(&eye).unwrap();
        let pixel = [
            calibration.width as f64 * 0.7,
            calibration.height as f64 * 0.4,
        ];
        let run = super::super::gaze::run(&eye, &head, pixel, settings).unwrap();
        eprintln!(
            "outcome {:?}, {} moves, stopped {:?}",
            run.outcome,
            run.moves.len(),
            run.stopped
        );
        assert!(run.stopped.is_none(), "{:?}", run.stopped);
        assert!(!run.moves.is_empty());
        // Soma's admission, on its own route: a basis newer than the last
        // admitted passes, the same one again is refused as stale_order,
        // and the refusal reaches the caller as Soma wrote it.
        use super::super::gaze::{Eye, Head};
        let basis = |frame: &super::super::gaze::EyeFrame| {
            let s = frame.stamp.unwrap();
            Some(GotoBasis {
                epoch: s.epoch,
                capture_mono_ns: s.capture_mono_ns,
            })
        };
        let pose = Head::pose(&head).unwrap().pose;
        let first = eye.fresh_frame().unwrap().frame;
        head.turn(&pose, 0.2, basis(&first)).unwrap();
        let refused = format!("{:#}", head.turn(&pose, 0.2, basis(&first)).unwrap_err());
        eprintln!("{refused}");
        assert!(
            refused.contains("409") && refused.contains("stale_order"),
            "{refused}"
        );
        let second = eye.fresh_frame().unwrap().frame;
        head.turn(&pose, 0.2, basis(&second)).unwrap();
    }

    #[test]
    fn magic_matches_pollens_distance() {
        assert!(magic(&IDENTITY, &IDENTITY).abs() < 1e-9);
        // 20 mm up and 0.3 rad of pitch: 20 + 17.19.
        let lifted = pose_from_xyz_rpy([0.0, 0.0, 0.02, 0.0, 0.3, 0.0]);
        assert!((magic(&lifted, &IDENTITY) - (20.0 + 0.3f64.to_degrees())).abs() < 1e-9);
        // The sleep pose is about 49 mm and 24.4 degrees from INIT.
        assert!((magic(&SLEEP_HEAD, &IDENTITY) - 73.2).abs() < 0.5);
    }
}
