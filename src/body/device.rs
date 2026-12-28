//! Explicit host/device operations. Construction never contacts hardware.
//!
//! Two heads serve the same verbs: Pollen's daemon (REST on :8000) and Soma
//! ([`super::soma`], when Soma holds the motor bus). Which one is chosen once
//! per process, at the first verb that needs it, by [`Motion`]: `auto` reads
//! Soma's status and takes Soma only when it reports live motors, so the
//! daemon path stays the default and the rollback. Frames for `look` and
//! `observe` come from Soma's held camera whichever head moves: Soma took the
//! camera from the daemon (its media release) and keeps it in both. `feel`
//! reads the daemon's audio direction and head, so it answers only with the
//! daemon's head. These operations are not registered with MCP.

use super::soma::SomaHead;
use super::{Body, CaptureInput, CaptureReceipt, Signal};
use anybytes::Bytes;
use anyhow::{bail, Context, Result};
use std::time::{Duration, Instant};

pub const DEFAULT_DAEMON: &str = "http://localhost:8000";

/// Which head moves.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, clap::ValueEnum)]
pub enum Motion {
    /// Soma when its status says it holds live motors, the daemon otherwise.
    Auto,
    /// Soma, whatever its status says.
    Soma,
    /// Pollen's daemon.
    #[default]
    Daemon,
}

#[derive(Clone, Debug)]
pub struct Device {
    daemon: String,
    soma: String,
    motion: Motion,
    chosen: std::cell::OnceCell<Option<SomaHead>>,
}

/// How a sleep ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Slept {
    /// The head was put to sleep and ends limp.
    Now,
    /// The head was already limp at the sleep pose; nothing was sent.
    Already,
}

/// One step of a gesture: the channels it moves (`None` holds a channel
/// where it is) and over how long. Head as x, y, z, roll, pitch, yaw;
/// antennas as `[right, left]`.
#[derive(Clone, Copy, Debug)]
pub struct GestureStep {
    pub head: Option<[f64; 6]>,
    pub antennas: Option<[f64; 2]>,
    pub body_yaw: Option<f64>,
    pub duration: f64,
}
#[derive(Clone, Debug)]
pub struct PoseObservation {
    pub state: serde_json::Value,
    pub status: Option<serde_json::Value>,
    pub touch: Option<serde_json::Value>,
}
#[derive(Clone, Debug)]
pub struct Frame {
    pub bytes: Bytes,
    /// As the camera encoded it (Soma's held camera serves JPEG).
    pub mime: String,
    pub width: u64,
    pub height: u64,
}
#[derive(Clone, Debug)]
pub struct Observation {
    pub tai_ns: i128,
    pub state: [f64; 9],
    pub touch: Option<serde_json::Value>,
    pub frame: Option<Frame>,
}
#[derive(Clone, Copy, Debug)]
pub enum Gesture {
    Nod,
    Shake,
    Wiggle,
    Perk,
    LookLeft,
    LookRight,
    Center,
}
impl Gesture {
    /// The moves, the same for both heads.
    pub fn steps(self) -> Vec<GestureStep> {
        let head = |pitch: f64, yaw: f64, duration: f64| GestureStep {
            head: Some([0.0, 0.0, 0.0, 0.0, pitch, yaw]),
            antennas: None,
            body_yaw: None,
            duration,
        };
        let antennas = |right: f64, left: f64, duration: f64| GestureStep {
            head: None,
            antennas: Some([right, left]),
            body_yaw: None,
            duration,
        };
        match self {
            Self::Nod => vec![
                head(0.18, 0.0, 0.4),
                head(-0.05, 0.0, 0.4),
                head(0.0, 0.0, 0.4),
            ],
            Self::Shake => vec![
                head(0.0, 0.3, 0.4),
                head(0.0, -0.3, 0.5),
                head(0.0, 0.0, 0.4),
            ],
            // A small happy antenna-wiggle: the body's way of answering a touch.
            Self::Wiggle => vec![
                antennas(0.5, -0.5, 0.22),
                antennas(-0.5, 0.5, 0.22),
                antennas(0.5, -0.5, 0.22),
                antennas(-0.5, 0.5, 0.22),
                antennas(0.0, 0.0, 0.22),
            ],
            Self::Perk => vec![antennas(0.7, 0.7, 0.4)],
            Self::LookLeft => vec![head(0.0, 0.4, 0.6)],
            Self::LookRight => vec![head(0.0, -0.4, 0.6)],
            Self::Center => vec![GestureStep {
                head: Some([0.0; 6]),
                antennas: Some([0.0, 0.0]),
                body_yaw: Some(0.0),
                duration: 0.6,
            }],
        }
    }
    pub fn parse(name: &str) -> Result<Self> {
        Ok(match name.to_ascii_lowercase().as_str() {
            "nod" | "yes" => Self::Nod, "shake" | "no" => Self::Shake,
            "wiggle" | "happy" => Self::Wiggle, "perk" => Self::Perk,
            "look-left" => Self::LookLeft, "look-right" => Self::LookRight,
            "center" | "rest" => Self::Center,
            _ => bail!("unknown gesture '{name}' — try: nod, shake, wiggle, perk, look-left, look-right, center"),
        })
    }
    pub fn name(self) -> &'static str {
        match self {
            Self::Nod => "nod",
            Self::Shake => "shake",
            Self::Wiggle => "wiggle",
            Self::Perk => "perk",
            Self::LookLeft => "look-left",
            Self::LookRight => "look-right",
            Self::Center => "center",
        }
    }
}
#[derive(Clone, Debug)]
pub enum Action {
    Pose {
        pose: [f64; 9],
        duration: Duration,
        immediate: bool,
    },
    Chunk {
        poses: Vec<[f64; 9]>,
        interval: Duration,
    },
}
impl Action {
    /// Validate the complete chunk before the first physical movement.
    pub fn validate(&self) -> Result<()> {
        let finite = |pose: &[f64; 9]| -> Result<()> {
            if !pose.iter().all(|value| value.is_finite()) {
                bail!("pose values must be finite");
            }
            Ok(())
        };
        match self {
            Self::Pose { pose, .. } => finite(pose),
            Self::Chunk { poses, .. } => {
                for (index, pose) in poses.iter().enumerate() {
                    finite(pose).with_context(|| format!("chunk waypoint {index}"))?;
                }
                Ok(())
            }
        }
    }
}
#[derive(Clone, Debug)]
pub enum ActionReceipt {
    Snapped,
    Moved {
        duration: Duration,
    },
    Streamed {
        waypoints: usize,
        interval: Duration,
    },
}

impl Device {
    /// The daemon's head only; see [`Device::with_soma`].
    pub fn new(daemon: String) -> Self {
        Self {
            daemon,
            soma: soma_client::DEFAULT_BASE.to_owned(),
            motion: Motion::Daemon,
            chosen: std::cell::OnceCell::new(),
        }
    }
    /// Reach Soma at `soma` and choose the head by `motion`.
    pub fn with_soma(mut self, soma: String, motion: Motion) -> Self {
        self.soma = soma;
        self.motion = motion;
        self
    }
    /// The Soma head when it is the one chosen; `None` for the daemon.
    /// Chosen once, at the first call.
    pub fn soma_head(&self) -> Result<Option<&SomaHead>> {
        if let Some(chosen) = self.chosen.get() {
            return Ok(chosen.as_ref());
        }
        let chosen = match self.motion {
            Motion::Daemon => None,
            Motion::Soma => Some(SomaHead::new(&self.soma)?),
            Motion::Auto => {
                let head = SomaHead::new(&self.soma)?;
                head.holds_live_motors().then_some(head)
            }
        };
        Ok(self.chosen.get_or_init(|| chosen).as_ref())
    }
    pub fn pose(&self) -> Result<PoseObservation> {
        if let Some(soma) = self.soma_head()? {
            return soma.pose();
        }
        Ok(PoseObservation {
            state: daemon_get(&self.daemon, "/api/state/full")?,
            status: daemon_get(&self.daemon, "/api/daemon/status").ok(),
            touch: daemon_get(&self.daemon, "/api/state/doa").ok(),
        })
    }
    pub fn wake(&self) -> Result<()> {
        if let Some(soma) = self.soma_head()? {
            return soma.wake();
        }
        daemon_post(&self.daemon, "/api/move/play/wake_up")
    }
    pub fn sleep(&self) -> Result<Slept> {
        if let Some(soma) = self.soma_head()? {
            return soma.sleep();
        }
        daemon_post(&self.daemon, "/api/move/play/goto_sleep")?;
        Ok(Slept::Now)
    }
    pub fn gesture(&self, gesture: Gesture) -> Result<()> {
        let steps = gesture.steps();
        if let Some(soma) = self.soma_head()? {
            return soma.gesture(&steps);
        }
        for step in steps {
            goto(
                &self.daemon,
                step.head
                    .map(|[x, y, z, roll, pitch, yaw]| (x, y, z, roll, pitch, yaw)),
                step.antennas,
                step.body_yaw,
                step.duration,
            )?;
        }
        Ok(())
    }
    pub fn feel(&self, duration: Duration) -> Result<Felt> {
        if let Some(soma) = self.soma_head()? {
            let felt = feel_window_with(
                duration,
                || match soma.audio_direction() {
                    Ok(Some(reading)) => DoaSample::Reading {
                        angle_deg: f64::from(reading.angle_radians).to_degrees(),
                        speech_detected: reading.speech_detected,
                    },
                    Ok(None) => DoaSample::Absent,
                    Err(_) => DoaSample::Error,
                },
                || {
                    soma.state().ok().map(|s| {
                        let [_, _, _, r, p, y, _, _, _] = s.reals();
                        [r, p, y]
                    })
                },
            );
            if felt.head_samples < 2 {
                bail!(
                    "felt too few head pose samples from Soma ({} head sample{}, {} DOA sample{}) — need at least 2 head samples to measure deflection",
                    felt.head_samples,
                    if felt.head_samples == 1 { "" } else { "s" },
                    felt.doa_samples,
                    if felt.doa_samples == 1 { "" } else { "s" }
                );
            }
            return Ok(felt);
        }
        let felt = feel_window(&self.daemon, duration);
        if felt.head_samples < 2 {
            bail!(
                "felt too few head pose samples from the daemon ({} head sample{}) — is the Reachy Mini running?",
                felt.head_samples,
                if felt.head_samples == 1 { "" } else { "s" }
            );
        }
        Ok(felt)
    }
    /// The latest frame of Soma's held camera.
    pub fn frame(&self) -> Result<Frame> {
        use super::gaze::Eye;
        let frame = super::gaze::SomaEye::new(&self.soma)?.frame()?;
        let (width, height) = image::ImageReader::new(std::io::Cursor::new(frame.bytes.as_ref()))
            .with_guessed_format()
            .context("read the frame's format")?
            .into_dimensions()
            .with_context(|| format!("read the size of the {} frame from Soma", frame.mime))?;
        Ok(Frame {
            bytes: frame.bytes,
            mime: frame.mime,
            width: width.into(),
            height: height.into(),
        })
    }
    /// Acquire one frame from Soma's held camera together with the current raw
    /// pose string from the chosen head, without touching any pile.
    pub fn capture_look(&self) -> Result<(Frame, String)> {
        let frame = self.frame()?;
        let pose = match self.soma_head()? {
            Some(soma) => soma.state().map(|state| state.raw.to_string()),
            None => daemon_get(&self.daemon, "/api/state/full").map(|value| value.to_string()),
        }
        .unwrap_or_default();
        Ok((frame, pose))
    }
    pub fn look(&self, body: &Body, note: Option<&str>) -> Result<CaptureReceipt> {
        let (frame, pose) = self.capture_look()?;
        body.capture(&CaptureInput {
            signal: Signal::Vision {
                bytes: frame.bytes,
                mime: frame.mime,
                width: frame.width,
                height: frame.height,
            },
            pose,
            note: note.map(str::to_owned),
        })
    }
    pub fn observe(&self, include_frame: bool) -> Result<Observation> {
        let (state, touch) = match self.soma_head()? {
            Some(soma) => (soma.reals()?, soma.pose().ok().and_then(|p| p.touch)),
            None => (
                read_state(&self.daemon)?,
                daemon_get(&self.daemon, "/api/state/doa").ok(),
            ),
        };
        let frame = include_frame.then(|| self.frame()).transpose()?;
        Ok(Observation {
            tai_ns: super::operations::interval_key(crate::clock::point_now()?),
            state,
            touch,
            frame,
        })
    }
    pub fn act(&self, action: &Action) -> Result<ActionReceipt> {
        if let Some(soma) = self.soma_head()? {
            return soma.act(action);
        }
        action.validate()?;
        let target = |p: &[f64; 9]| {
            set_target(
                &self.daemon,
                Some((p[0], p[1], p[2], p[3], p[4], p[5])),
                Some([p[7], p[8]]),
                Some(p[6]),
            )
        };
        match action {
            Action::Pose {
                pose: p,
                duration,
                immediate,
            } => {
                if *immediate {
                    target(p)?;
                    Ok(ActionReceipt::Snapped)
                } else {
                    goto(
                        &self.daemon,
                        Some((p[0], p[1], p[2], p[3], p[4], p[5])),
                        Some([p[7], p[8]]),
                        Some(p[6]),
                        duration.as_secs_f64(),
                    )?;
                    Ok(ActionReceipt::Moved {
                        duration: *duration,
                    })
                }
            }
            Action::Chunk { poses, interval } => {
                for pose in poses {
                    target(pose)?;
                    std::thread::sleep(*interval);
                }
                Ok(ActionReceipt::Streamed {
                    waypoints: poses.len(),
                    interval: *interval,
                })
            }
        }
    }
}
impl Felt {
    pub fn capture_input(&self, note: Option<&str>) -> CaptureInput {
        CaptureInput {
            signal: Signal::Touch,
            pose: self.signature_json.clone(),
            note: Some(note.unwrap_or("a touch on the head").to_owned()),
        }
    }
}

fn http() -> reqwest::blocking::Client {
    reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("build http client")
}

fn daemon_get(daemon: &str, path: &str) -> Result<serde_json::Value> {
    let url = format!("{daemon}{path}");
    let resp = http()
        .get(&url)
        .send()
        .with_context(|| format!("GET {url} — is the Reachy Mini daemon running?"))?;
    let status = resp.status();
    let body = resp.text().unwrap_or_default();
    if !status.is_success() {
        bail!("GET {url} → {status}: {body}");
    }
    serde_json::from_str(&body).with_context(|| format!("parse JSON from {url}"))
}

fn daemon_post(daemon: &str, path: &str) -> Result<()> {
    let url = format!("{daemon}{path}");
    let resp = http()
        .post(&url)
        .send()
        .with_context(|| format!("POST {url} — is the Reachy Mini daemon running?"))?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().unwrap_or_default();
        bail!("POST {url} → {status}: {body}");
    }
    Ok(())
}

fn daemon_post_json(daemon: &str, path: &str, body: &serde_json::Value) -> Result<()> {
    let url = format!("{daemon}{path}");
    let resp = http()
        .post(&url)
        .json(body)
        .send()
        .with_context(|| format!("POST {url} — is the Reachy Mini daemon running?"))?;
    let status = resp.status();
    if !status.is_success() {
        let b = resp.text().unwrap_or_default();
        bail!("POST {url} → {status}: {b}");
    }
    Ok(())
}

/// Move the head / antennas / body over `duration` seconds, then wait for it
/// to land. Angles in radians, translations in metres; `None` leaves a channel
/// at the daemon's discretion. Bounded, gentle — the lite can't hurt itself.
#[allow(clippy::too_many_arguments)]
fn goto(
    daemon: &str,
    head: Option<(f64, f64, f64, f64, f64, f64)>, // x,y,z,roll,pitch,yaw
    antennas: Option<[f64; 2]>,
    body_yaw: Option<f64>,
    duration: f64,
) -> Result<()> {
    let mut req = serde_json::Map::new();
    if let Some((x, y, z, roll, pitch, yaw)) = head {
        req.insert(
            "head_pose".into(),
            serde_json::json!({"x":x,"y":y,"z":z,"roll":roll,"pitch":pitch,"yaw":yaw}),
        );
    }
    if let Some(a) = antennas {
        req.insert("antennas".into(), serde_json::json!(a));
    }
    if let Some(by) = body_yaw {
        req.insert("body_yaw".into(), serde_json::json!(by));
    }
    req.insert("duration".into(), serde_json::json!(duration));
    daemon_post_json(daemon, "/api/move/goto", &serde_json::Value::Object(req))?;
    std::thread::sleep(Duration::from_secs_f64(duration + 0.05));
    Ok(())
}

/// What the head may be left to settle after the daemon's goto returned
/// (goto already waits the move's duration and 50 ms).
pub(crate) const GAZE_SETTLE: Duration = Duration::from_millis(150);

/// The state the gaze reads and records around every move: the head pose and
/// body yaw it steers by, and beside them the six leg angles the head sits
/// on, the leg angles and head pose last commanded, and the body yaw last
/// commanded. Commanded legs that the measured legs do not reach say the
/// legs were stopped (by the head meeting the body, or a servo limit); a
/// commanded pose that is not the one the gaze sent says the daemon refused
/// it (IK without a solution keeps the last target). The daemon serves the
/// extra fields only when asked (reachy_mini 1.15.1, `/api/state/full`).
pub(crate) const GAZE_STATE: &str = "/api/state/full?with_head_joints=true\
&with_target_head_joints=true&with_target_head_pose=true&with_target_body_yaw=true";

/// The gaze's seam to the head: the chosen head's. The daemon's state and
/// goto here; Soma's `/state` and `/motion/goto` with the frame's basis in
/// [`SomaHead`]. The daemon cannot order gotos by frame, so it ignores the
/// basis.
impl super::gaze::Head for Device {
    fn pose(&self) -> Result<super::gaze::HeadReading> {
        if let Some(soma) = self.soma_head()? {
            return super::gaze::Head::pose(soma);
        }
        let state = daemon_get(&self.daemon, GAZE_STATE)?;
        let head = &state["head_pose"];
        let mut p = [0.0; 6];
        for (slot, key) in p.iter_mut().zip(["x", "y", "z", "roll", "pitch", "yaw"]) {
            *slot = head[key]
                .as_f64()
                .with_context(|| format!("daemon state has no head_pose.{key}: {state}"))?;
        }
        Ok(super::gaze::HeadReading {
            pose: soma_client::gaze::pose_from_xyz_rpy(p),
            body_yaw: state["body_yaw"].as_f64(),
            state: state.to_string(),
        })
    }

    fn turn(
        &self,
        pose: &soma_client::gaze::Pose,
        duration_s: f64,
        basis: Option<soma_client::motion::GotoBasis>,
    ) -> Result<()> {
        if let Some(soma) = self.soma_head()? {
            return super::gaze::Head::turn(soma, pose, duration_s, basis);
        }
        let [x, y, z, roll, pitch, yaw] = soma_client::gaze::xyz_rpy(pose);
        if ![x, y, z, roll, pitch, yaw].iter().all(|v| v.is_finite()) {
            bail!("head pose values must be finite");
        }
        // Head only: antennas and body yaw stay where they are. No body_yaw
        // is sent, so the daemon's goto keeps the body yaw it has (`body act`
        // is the verb that sends one).
        goto(
            &self.daemon,
            Some((x, y, z, roll, pitch, yaw)),
            None,
            None,
            duration_s,
        )?;
        std::thread::sleep(GAZE_SETTLE);
        Ok(())
    }
}

/// Set an immediate absolute target (no interpolation) — the streaming
/// primitive for a VLA action chunk. Head pose (x,y,z,roll,pitch,yaw),
/// body yaw, antennas [right, left] (the controller's order, `ANTENNAS_IDS =
/// [17, 18]`), all in raw SDK units. `None` leaves a channel.
fn set_target(
    daemon: &str,
    head: Option<(f64, f64, f64, f64, f64, f64)>,
    antennas: Option<[f64; 2]>,
    body_yaw: Option<f64>,
) -> Result<()> {
    let mut req = serde_json::Map::new();
    if let Some((x, y, z, roll, pitch, yaw)) = head {
        req.insert(
            "target_head_pose".into(),
            serde_json::json!({"x":x,"y":y,"z":z,"roll":roll,"pitch":pitch,"yaw":yaw}),
        );
    }
    if let Some(a) = antennas {
        req.insert("target_antennas".into(), serde_json::json!(a));
    }
    if let Some(by) = body_yaw {
        req.insert("target_body_yaw".into(), serde_json::json!(by));
    }
    daemon_post_json(
        daemon,
        "/api/move/set_target",
        &serde_json::Value::Object(req),
    )
}

/// Read the raw 9-real proprioceptive state vector
/// [x,y,z,roll,pitch,yaw, body_yaw, ant_right, ant_left] in raw SDK units
/// (REST gives head xyz in metres, angles in radians).
fn read_state(daemon: &str) -> Result<[f64; 9]> {
    let s = daemon_get(daemon, "/api/state/full")?;
    let h = &s["head_pose"];
    let g = |v: &serde_json::Value, k: &str| v[k].as_f64().unwrap_or(0.0);
    let ant = s["antennas_position"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    Ok([
        g(h, "x"),
        g(h, "y"),
        g(h, "z"),
        g(h, "roll"),
        g(h, "pitch"),
        g(h, "yaw"),
        s["body_yaw"].as_f64().unwrap_or(0.0),
        ant.first().and_then(|v| v.as_f64()).unwrap_or(0.0),
        ant.get(1).and_then(|v| v.as_f64()).unwrap_or(0.0),
    ])
}

/// What a touch looked like over the felt window.
#[derive(Clone, Debug)]
pub struct Felt {
    pub samples: usize,
    pub head_samples: usize,
    pub doa_samples: usize,
    pub sweeps: usize,  // count of >SWEEP_DEG moves within a ~SWEEP_WIN window
    pub angle_min: f64, // degrees
    pub angle_max: f64,
    pub max_speed: f64,    // deg/s
    pub head_deflect: f64, // rad, max yaw/roll/pitch range
    pub speech_ticks: usize,
    pub signature_json: String,
}

impl Felt {
    pub fn touched(&self) -> bool {
        // A real touch physically DISPLACES the head — the encoders move far
        // past the rest floor (calibrated: ambient ≤6 mrad, JP's real pet
        // swung roll ~177 mrad). Ambient sound only wanders the mic DOA and
        // can't move the head, so head displacement is the pet-specific gate.
        // (The mic sweep is reported as corroboration, never as the trigger —
        // it false-positives on room noise.)
        self.head_deflect > 0.02
    }
}

enum DoaSample {
    Reading {
        angle_deg: f64,
        speech_detected: bool,
    },
    Absent,
    Error,
}

/// Sample the mic-array DOA (and the head encoders) from Pollen for `duration`.
fn feel_window(daemon: &str, duration: Duration) -> Felt {
    let client = http();
    let get = |path: &str| -> Option<serde_json::Value> {
        client
            .get(format!("{daemon}{path}"))
            .send()
            .ok()
            .and_then(|r| r.text().ok())
            .and_then(|b| serde_json::from_str(&b).ok())
    };
    feel_window_with(
        duration,
        || match get("/api/state/doa") {
            Some(d) => match d["angle"].as_f64() {
                Some(a) => DoaSample::Reading {
                    angle_deg: a.to_degrees(),
                    speech_detected: d["speech_detected"].as_bool().unwrap_or(false),
                },
                None => DoaSample::Absent,
            },
            None => DoaSample::Error,
        },
        || {
            let s = get("/api/state/full")?;
            let h = &s["head_pose"];
            Some([h["roll"].as_f64()?, h["pitch"].as_f64()?, h["yaw"].as_f64()?])
        },
    )
}

/// Sample mic-array DOA and head orientation for `duration` and summarise the
/// touch signature, keeping DOA absence (`null`) distinct from HTTP errors.
fn feel_window_with<FDoa, FRpy>(
    duration: Duration,
    mut sample_doa: FDoa,
    mut sample_rpy: FRpy,
) -> Felt
where
    FDoa: FnMut() -> DoaSample,
    FRpy: FnMut() -> Option<[f64; 3]>,
{
    const SWEEP_DEG: f64 = 15.0; // a "sweep" = this much DOA travel…
    const SWEEP_WIN: f64 = 0.6; // …within this window (s)
    let start = Instant::now();
    let dur = duration;
    let secs = duration.as_secs_f64();

    let mut t_series: Vec<f64> = Vec::new();
    let mut a_series: Vec<f64> = Vec::new(); // degrees
    let mut speech_ticks = 0usize;
    let mut doa_absent = 0usize;
    let mut doa_errors = 0usize;
    let mut head_samples = 0usize;
    let (mut rmin, mut rmax) = (f64::INFINITY, f64::NEG_INFINITY);
    let (mut pmin, mut pmax) = (f64::INFINITY, f64::NEG_INFINITY);
    let (mut ymin, mut ymax) = (f64::INFINITY, f64::NEG_INFINITY);

    while start.elapsed() < dur {
        let t = start.elapsed().as_secs_f64();
        match sample_doa() {
            DoaSample::Reading {
                angle_deg,
                speech_detected,
            } => {
                t_series.push(t);
                a_series.push(angle_deg);
                if speech_detected {
                    speech_ticks += 1;
                }
            }
            DoaSample::Absent => {
                doa_absent += 1;
            }
            DoaSample::Error => {
                doa_errors += 1;
            }
        }
        if let Some([r, p, y]) = sample_rpy() {
            head_samples += 1;
            rmin = rmin.min(r);
            rmax = rmax.max(r);
            pmin = pmin.min(p);
            pmax = pmax.max(p);
            ymin = ymin.min(y);
            ymax = ymax.max(y);
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    // sweep count: non-overlapping windows whose DOA span exceeds SWEEP_DEG
    let mut sweeps = 0usize;
    let mut i = 0usize;
    while i < a_series.len() {
        let t0 = t_series[i];
        let mut j = i;
        let (mut lo, mut hi) = (a_series[i], a_series[i]);
        while j < a_series.len() && t_series[j] - t0 <= SWEEP_WIN {
            lo = lo.min(a_series[j]);
            hi = hi.max(a_series[j]);
            j += 1;
        }
        if hi - lo > SWEEP_DEG {
            sweeps += 1;
            i = j; // consume the window
        } else {
            i += 1;
        }
    }
    // peak angular speed
    let mut max_speed = 0.0f64;
    for k in 1..a_series.len() {
        let dt = t_series[k] - t_series[k - 1];
        if dt > 0.0 {
            max_speed = max_speed.max(((a_series[k] - a_series[k - 1]) / dt).abs());
        }
    }
    let angle_min = a_series.iter().cloned().fold(f64::INFINITY, f64::min);
    let angle_max = a_series.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
    let head_deflect = (rmax - rmin).max(pmax - pmin).max(ymax - ymin).max(0.0);
    let samples = head_samples.max(a_series.len());

    let signature_json = serde_json::json!({
        "modality": "touch",
        "sweeps": sweeps,
        "angle_deg": {
            "min": angle_min.is_finite().then_some(angle_min),
            "max": angle_max.is_finite().then_some(angle_max),
        },
        "max_speed_deg_s": max_speed,
        "head_deflect_rad": if head_deflect.is_finite() { head_deflect } else { 0.0 },
        "speech_ticks": speech_ticks,
        "samples": samples,
        "head_samples": head_samples,
        "doa_samples": a_series.len(),
        "doa_absent": doa_absent,
        "doa_errors": doa_errors,
        "secs": secs,
    })
    .to_string();

    Felt {
        samples,
        head_samples,
        doa_samples: a_series.len(),
        sweeps,
        angle_min: if angle_min.is_finite() {
            angle_min
        } else {
            0.0
        },
        angle_max: if angle_max.is_finite() {
            angle_max
        } else {
            0.0
        },
        max_speed,
        head_deflect: if head_deflect.is_finite() {
            head_deflect
        } else {
            0.0
        },
        speech_ticks,
        signature_json,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::Device;

    /// The pose the gaze reads asks the daemon for the legs and the targets,
    /// and keeps them in the recorded state.
    #[test]
    fn the_gaze_reads_the_legs_and_the_targets() {
        use super::super::gaze::Head;
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request = String::new();
            reader.read_line(&mut request).unwrap();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" || line.is_empty() {
                    break;
                }
            }
            let body = r#"{"head_pose":{"x":0.0,"y":0.0,"z":-0.006,"roll":0.0,"pitch":0.03,"yaw":0.1},"body_yaw":0.0,"head_joints":[0.0,0.5,-0.6,0.5,-0.6,0.5,-0.6],"target_head_joints":[0.0,0.4,-0.6,0.5,-0.6,0.5,-0.7],"target_head_pose":{"x":0.0,"y":0.0,"z":-0.006,"roll":0.0,"pitch":-0.15,"yaw":0.1},"target_body_yaw":0.0}"#;
            let mut stream = stream;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            request
        });
        let device = Device::new(format!("http://{address}"));
        let reading = Head::pose(&device).unwrap();
        let request = server.join().unwrap();
        let path = request.split_whitespace().nth(1).unwrap();
        let (route, query) = path.split_once('?').expect("a query");
        assert_eq!(route, "/api/state/full");
        let mut flags: Vec<&str> = query.split('&').collect();
        flags.sort();
        assert_eq!(
            flags,
            [
                "with_head_joints=true",
                "with_target_body_yaw=true",
                "with_target_head_joints=true",
                "with_target_head_pose=true",
            ]
        );
        let state: serde_json::Value = serde_json::from_str(&reading.state).unwrap();
        assert_eq!(state["target_head_pose"]["pitch"], -0.15);
        assert_eq!(state["head_joints"][1], 0.5);
        assert_eq!(reading.body_yaw, Some(0.0));
    }
}
