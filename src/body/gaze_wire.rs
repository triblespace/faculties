//! Lossless host-path wire representation of a completed or stopped [`GazeRun`].
//!
//! Frame bytes travel as private host file paths read through [`InputBudget`],
//! never as inline base64. No camera, microphone, or robot is contacted here.

use std::path::Path;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use soma_client::camera::FrameStamp;
use soma_client::camera_model::CameraCalibration;
use soma_client::gaze::{self as geometry, Pose};
use triblespace::prelude::Inline;

use super::gaze::{
    Axis, Delivery, EyeFrame, GazeMove, GazeRun, GazeSettings, HeadReading, Outcome,
};
use super::IntervalValue;
use crate::files::operations::Files;
use crate::mcp::input::InputBudget;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FrameStampWire {
    pub epoch: u64,
    pub seq: u64,
    pub capture_unix_ns: i64,
    pub capture_mono_ns: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EyeFrameWire {
    pub path: String,
    pub mime: String,
    #[serde(default)]
    pub stamp: Option<FrameStampWire>,
    #[serde(default)]
    pub served_mono_ns: Option<u64>,
    #[serde(default)]
    pub capture_lower_bound: bool,
    /// Exact 64-hex raw `NsTAIInterval` bytes.
    pub taken_at_hex: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HeadReadingWire {
    pub pose: Pose,
    #[serde(default)]
    pub body_yaw: Option<f64>,
    pub state: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepWire {
    pub from: [f64; 2],
    pub toward: [f64; 2],
    pub step: [f64; 2],
    pub clamped: bool,
    pub pose: Pose,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FoundWire {
    pub at: [f64; 2],
    pub score: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SearchWire {
    pub best: f64,
    #[serde(default)]
    pub found: Option<FoundWire>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GazeMoveWire {
    pub before: HeadReadingWire,
    pub step: StepWire,
    pub delivery: String,
    #[serde(default)]
    pub settled: Option<HeadReadingWire>,
    #[serde(default)]
    pub boundary_mono_ns: Option<u64>,
    #[serde(default)]
    pub fresh: Option<EyeFrameWire>,
    #[serde(default)]
    pub predicted: Option<[f64; 2]>,
    #[serde(default)]
    pub search: Option<SearchWire>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GazeSettingsWire {
    pub max_step: f64,
    pub tolerance: f64,
    pub iterations: usize,
    pub duration_s: f64,
    pub patch_half: usize,
    pub search_radius: usize,
    pub min_score: f64,
    pub min_motion: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GazeRunWire {
    pub pixel: [f64; 2],
    pub calibration: CameraCalibration,
    pub settings: GazeSettingsWire,
    /// Exact 64-hex raw `NsTAIInterval` bytes.
    pub started_at_hex: String,
    pub aimed_in: EyeFrameWire,
    pub before: Pose,
    pub before_state: String,
    #[serde(default)]
    pub body_yaw: Option<f64>,
    #[serde(default)]
    pub moves: Vec<GazeMoveWire>,
    pub outcome: String,
    #[serde(default)]
    pub out_of_reach_axis: Option<String>,
    #[serde(default)]
    pub stopped: Option<String>,
}

/// Atomically create a brand-new file at `path` with owner-only `0600`
/// permissions on Unix (`O_CREAT | O_EXCL`). Refuses existing files or
/// symlinks so an existing capture is never overwritten and no pre-existing
/// open reader can inherit access.
pub fn write_private_file(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(path)
        .with_context(|| format!("create new private file {}", path.display()))?;
    file.write_all(bytes)
        .with_context(|| format!("write private file {}", path.display()))?;
    Ok(())
}

/// Create a unique private `0600` temporary file in the system temp directory,
/// write `bytes`, persist it, and return its path.
pub fn write_unique_private_file(
    prefix: &str,
    extension: &str,
    bytes: &[u8],
) -> Result<std::path::PathBuf> {
    use std::io::Write;
    let mut named = tempfile::Builder::new()
        .prefix(prefix)
        .suffix(&format!(".{extension}"))
        .tempfile()
        .context("create unique private temporary file")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        named
            .as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))
            .context("restrict permissions on unique temporary file")?;
    }
    named
        .as_file_mut()
        .write_all(bytes)
        .context("write unique private temporary file")?;
    let (_, path) = named
        .keep()
        .context("persist unique private temporary file")?;
    Ok(path)
}

fn encode_interval(value: IntervalValue) -> String {
    hex::encode(value.raw)
}

fn decode_interval(raw: &str, field: &str) -> Result<IntervalValue> {
    let bytes: [u8; 32] = hex::decode(raw.trim())
        .with_context(|| format!("{field} must be 64-hex raw interval bytes"))?
        .try_into()
        .map_err(|_| anyhow::anyhow!("{field} must be exactly 32 bytes (64 hex chars)"))?;
    Ok(Inline::new(bytes))
}

fn frame_extension(mime: &str) -> &'static str {
    if mime == "image/png" {
        "png"
    } else {
        "jpg"
    }
}

fn write_eye_frame(dir: &Path, stem: &str, frame: &EyeFrame) -> Result<EyeFrameWire> {
    let path = dir.join(format!("{stem}.{}", frame_extension(&frame.mime)));
    write_private_file(&path, frame.bytes.as_ref())?;
    Ok(EyeFrameWire {
        path: path.display().to_string(),
        mime: frame.mime.clone(),
        stamp: frame.stamp.map(|s| FrameStampWire {
            epoch: s.epoch,
            seq: s.seq,
            capture_unix_ns: s.capture_unix_ns,
            capture_mono_ns: s.capture_mono_ns,
        }),
        served_mono_ns: frame.served_mono_ns,
        capture_lower_bound: frame.capture_lower_bound,
        taken_at_hex: encode_interval(frame.taken_at),
    })
}

fn read_eye_frame(
    wire: EyeFrameWire,
    budget: &mut InputBudget,
    files: &Files,
) -> Result<EyeFrame> {
    let bytes = budget.reference(files, None, Some(&wire.path))?;
    Ok(EyeFrame {
        bytes,
        mime: wire.mime,
        stamp: wire.stamp.map(|s| FrameStamp {
            epoch: s.epoch,
            seq: s.seq,
            capture_unix_ns: s.capture_unix_ns,
            capture_mono_ns: s.capture_mono_ns,
        }),
        served_mono_ns: wire.served_mono_ns,
        capture_lower_bound: wire.capture_lower_bound,
        taken_at: decode_interval(&wire.taken_at_hex, "taken_at_hex")?,
    })
}

impl From<&HeadReading> for HeadReadingWire {
    fn from(r: &HeadReading) -> Self {
        Self {
            pose: r.pose,
            body_yaw: r.body_yaw,
            state: r.state.clone(),
        }
    }
}

impl From<HeadReadingWire> for HeadReading {
    fn from(w: HeadReadingWire) -> Self {
        Self {
            pose: w.pose,
            body_yaw: w.body_yaw,
            state: w.state,
        }
    }
}

impl GazeRun {
    /// Stage all captured frames into private `0600` files inside `dir` and
    /// return the lossless wire representation for `body_gaze_record`.
    pub fn write_wire(&self, dir: &Path) -> Result<GazeRunWire> {
        let aimed_in = write_eye_frame(dir, "aimed_in", &self.aimed_in)?;
        let mut moves = Vec::with_capacity(self.moves.len());
        for (i, m) in self.moves.iter().enumerate() {
            let fresh = m
                .fresh
                .as_ref()
                .map(|frame| write_eye_frame(dir, &format!("move_{i}"), frame))
                .transpose()?;
            moves.push(GazeMoveWire {
                before: HeadReadingWire::from(&m.before),
                step: StepWire {
                    from: m.step.from,
                    toward: m.step.toward,
                    step: m.step.step,
                    clamped: m.step.clamped,
                    pose: m.step.pose,
                },
                delivery: m.delivery.word().to_owned(),
                settled: m.settled.as_ref().map(HeadReadingWire::from),
                boundary_mono_ns: m.boundary_mono_ns,
                fresh,
                predicted: m.predicted,
                search: m.search.map(|s| SearchWire {
                    best: s.best,
                    found: s.found.map(|f| FoundWire {
                        at: f.at,
                        score: f.score,
                    }),
                }),
            });
        }
        let out_of_reach_axis = match self.outcome {
            Outcome::OutOfReach(axis) => Some(axis.word().to_owned()),
            _ => None,
        };
        Ok(GazeRunWire {
            pixel: self.pixel,
            calibration: self.calibration.clone(),
            settings: GazeSettingsWire {
                max_step: self.settings.max_step,
                tolerance: self.settings.tolerance,
                iterations: self.settings.iterations,
                duration_s: self.settings.duration_s,
                patch_half: self.settings.patch_half,
                search_radius: self.settings.search_radius,
                min_score: self.settings.min_score,
                min_motion: self.settings.min_motion,
            },
            started_at_hex: encode_interval(self.started_at),
            aimed_in,
            before: self.before,
            before_state: self.before_state.clone(),
            body_yaw: self.body_yaw,
            moves,
            outcome: self.outcome.word().to_owned(),
            out_of_reach_axis,
            stopped: self.stopped.clone(),
        })
    }
}

impl GazeRunWire {
    /// Load referenced host frames under `budget` and reconstruct [`GazeRun`].
    pub fn into_run(self, budget: &mut InputBudget, files: &Files) -> Result<GazeRun> {
        let settings = GazeSettings {
            max_step: self.settings.max_step,
            tolerance: self.settings.tolerance,
            iterations: self.settings.iterations,
            duration_s: self.settings.duration_s,
            patch_half: self.settings.patch_half,
            search_radius: self.settings.search_radius,
            min_score: self.settings.min_score,
            min_motion: self.settings.min_motion,
        };
        settings.validate()?;
        let outcome = match self.outcome.as_str() {
            "centred" => Outcome::Centred,
            "lost" => Outcome::Lost,
            "stuck" => Outcome::Stuck,
            "cap" => Outcome::Cap,
            "untextured" => Outcome::Untextured,
            "stopped" => Outcome::Stopped,
            "out_of_reach" => {
                let axis = match self.out_of_reach_axis.as_deref() {
                    Some("yaw") => Axis::Yaw,
                    Some("pitch") => Axis::Pitch,
                    Some("both") => Axis::Both,
                    other => bail!("invalid out_of_reach_axis {other:?}"),
                };
                Outcome::OutOfReach(axis)
            }
            other => bail!("invalid gaze outcome {other:?}"),
        };
        let aimed_in = read_eye_frame(self.aimed_in, budget, files)?;
        let mut moves = Vec::with_capacity(self.moves.len());
        for m in self.moves {
            let delivery = match m.delivery.as_str() {
                "accepted" => Delivery::Accepted,
                "unknown" => Delivery::Unknown,
                other => bail!("invalid gaze delivery {other:?}"),
            };
            let fresh = m
                .fresh
                .map(|frame| read_eye_frame(frame, budget, files))
                .transpose()?;
            moves.push(GazeMove {
                before: m.before.into(),
                step: geometry::Step {
                    from: m.step.from,
                    toward: m.step.toward,
                    step: m.step.step,
                    clamped: m.step.clamped,
                    pose: m.step.pose,
                },
                delivery,
                settled: m.settled.map(Into::into),
                boundary_mono_ns: m.boundary_mono_ns,
                fresh,
                predicted: m.predicted,
                search: m.search.map(|s| geometry::Search {
                    best: s.best,
                    found: s.found.map(|f| geometry::Found {
                        at: f.at,
                        score: f.score,
                    }),
                }),
            });
        }
        Ok(GazeRun {
            pixel: self.pixel,
            calibration: self.calibration,
            settings,
            started_at: decode_interval(&self.started_at_hex, "started_at_hex")?,
            aimed_in,
            before: self.before,
            before_state: self.before_state,
            body_yaw: self.body_yaw,
            moves,
            outcome,
            stopped: self.stopped,
        })
    }
}
