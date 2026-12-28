//! Explicit host-local `erlkonig body` CLI: hardware disabled until configured,
//! zero `Motion::Auto` fallback, zero hardcoded controller defaults, and zero
//! pile re-opening (stored captures route through the running owner's workspace).

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use clap::{CommandFactory, Parser, Subcommand, ValueEnum};

use super::device::{Action, Device, Gesture, Motion, Slept};
use super::gaze::{self, GazeSettings, SomaEye};
use super::gaze_wire::{write_private_file, write_unique_private_file, GazeRunWire};
use super::presentation;
use crate::out::Out;

/// Explicit controller selection per invocation. There is deliberately no
/// `Auto` variant: a Soma refusal never falls back to Pollen, and no route
/// auto-enables Pollen.
#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub enum HostMotion {
    Soma,
    Daemon,
}

#[derive(Parser, Debug)]
#[command(
    version = crate::GIT_VERSION,
    name = "erlkonig body",
    about = "Host-local Reachy Mini body control (hardware disabled until explicitly configured)"
)]
pub struct HostCli {
    /// Explicit motion controller (`soma` or `daemon`; required for hardware
    /// commands, never `auto`). Also read from `REACHY_MOTION` via [`Self::with_env`].
    #[arg(long, global = true, value_enum)]
    pub motion: Option<HostMotion>,
    /// Explicit Soma base URL (required for `--motion soma`, and for
    /// frame-taking commands `observe` without `--no-frame`, `look`, `gaze`).
    /// Also read from `SOMA_URL` via [`Self::with_env`].
    #[arg(long, global = true)]
    pub soma: Option<String>,
    /// Explicit Pollen daemon base URL (required for `--motion daemon`).
    /// Also read from `REACHY_DAEMON` via [`Self::with_env`].
    #[arg(long, global = true)]
    pub daemon: Option<String>,
    /// Running Erlkonig owner HTTP URL (required only by `look`, `gaze`, and `feel --keep`).
    /// Also read from `ERLKONIG_URL` via [`Self::with_env`].
    #[arg(long, global = true)]
    pub url: Option<String>,
    /// Running Erlkonig owner data directory holding `mcp.token` (for `look`, `gaze`, `feel --keep`).
    /// Also read from `ERLKONIG_DATA_DIR` via [`Self::with_env`].
    #[arg(long, global = true)]
    pub data_dir: Option<PathBuf>,
    /// Target workspace label or 32-hex revision on the running owner (for `look`, `gaze`, `feel --keep`).
    /// Also read from `ERLKONIG_WORKSPACE` via [`Self::with_env`].
    #[arg(long, global = true)]
    pub workspace: Option<String>,
    #[command(subcommand)]
    pub command: Option<HostCommand>,
}

#[derive(Subcommand, Debug)]
pub enum HostCommand {
    /// Read the body's current proprioceptive state and daemon status. Read-only;
    /// touches neither pile nor camera.
    Pose,
    /// Gentle wake-up motion. Propagates controller refusal with zero fallback.
    Wake,
    /// Gentle go-to-sleep motion; ends limp.
    Sleep,
    /// Make a gentle gesture: nod, shake, wiggle, perk, look-left, look-right, center.
    Gesture { name: String },
    /// Execute an absolute 9-real pose target or `@file` / `@-` chunk.
    Act {
        #[arg(allow_hyphen_values = true)]
        pose: String,
        #[arg(long, default_value_t = 0.5)]
        duration: f64,
        #[arg(long, default_value_t = 0.04)]
        dt: f64,
        #[arg(long)]
        now: bool,
    },
    /// Emit a raw observation JSON: state + touch + optional private frame file.
    Observe {
        /// Where to write the private (0600) camera frame (default: private temp file).
        #[arg(long)]
        frame: Option<PathBuf>,
        /// Skip the camera frame (state + touch only).
        #[arg(long)]
        no_frame: bool,
    },
    /// Feel for a touch; `--respond` is motion (failures propagate and stop);
    /// `--keep` records touch captures (pose/note only) through the running owner.
    Feel {
        #[arg(long)]
        secs: Option<f64>,
        #[arg(long = "loop")]
        loop_: bool,
        #[arg(long)]
        keep: bool,
        #[arg(long)]
        respond: bool,
        #[arg(long)]
        note: Option<String>,
    },
    /// Capture one frame of Soma's held camera and save it to the owner's workspace
    /// via `body_capture` (after a real Body WRITE preflight).
    Look {
        #[arg(long)]
        note: Option<String>,
    },
    /// Closed-loop gaze toward pixel (u, v), saving the complete run (including
    /// stopped runs) to the owner's workspace after a real Body WRITE preflight.
    Gaze {
        u: f64,
        v: f64,
        #[arg(long, default_value_t = 0.3f64.to_degrees())]
        max_step_deg: f64,
        #[arg(long, default_value_t = 1.5)]
        tolerance_deg: f64,
        #[arg(long, default_value_t = 3)]
        iterations: usize,
        #[arg(long, default_value_t = 0.6)]
        duration: f64,
        #[arg(long)]
        note: Option<String>,
    },
}

/// Owner-backed storage boundary for `look`, `feel --keep`, and `gaze`.
/// Implemented by `erlkonig-core` over the running owner's authenticated HTTP
/// client, pinned to one exact workspace revision (never reopening `self.pile`).
pub trait BodyStore {
    /// Verify Body WRITE admission on the pinned workspace BEFORE any hardware I/O.
    fn preflight_write(&mut self) -> Result<()>;

    /// Persist a vision capture from a private host file `path` via `body_capture`.
    fn capture_vision(
        &mut self,
        path: &Path,
        mime: &str,
        width: u64,
        height: u64,
        pose: &str,
        note: Option<&str>,
    ) -> Result<String>;

    /// Persist a touch capture (pose and note only; no frame) via `body_capture`.
    fn capture_touch(&mut self, pose: &str, note: Option<&str>) -> Result<String>;

    /// Persist a completed or stopped gaze run (frames already staged in private
    /// `0600` host files) onto the same pinned workspace revision via
    /// `body_gaze_record` and return the rendered summary (including the
    /// recorded gaze ID).
    fn record_gaze(&mut self, wire: &GazeRunWire, note: Option<&str>) -> Result<String>;
}

impl HostCli {
    /// Parse `erlkonig body ...` arguments without reading process environment
    /// variables implicitly. Call [`Self::with_env`] to resolve `REACHY_MOTION`,
    /// `SOMA_URL`, `REACHY_DAEMON`, and `ERLKONIG_*` from an explicit lookup.
    pub fn parse_args<I, T>(args: I) -> Self
    where
        I: IntoIterator<Item = T>,
        T: Into<std::ffi::OsString> + Clone,
    {
        Self::parse_from(args)
    }

    /// Fill unset flags from an explicit environment lookup (`|k| std::env::var(k).ok()`
    /// in production; `|_| None` in isolated tests so ambient shell env can never
    /// point a test at a real controller).
    pub fn with_env(mut self, lookup: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let get = |key: &str| {
            lookup(key)
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        };
        if self.motion.is_none() {
            if let Some(raw) = get("REACHY_MOTION") {
                self.motion = Some(match raw.to_ascii_lowercase().as_str() {
                    "soma" => HostMotion::Soma,
                    "daemon" => HostMotion::Daemon,
                    other => bail!(
                        "invalid REACHY_MOTION={other:?}: must be \"soma\" or \"daemon\" (never \"auto\")"
                    ),
                });
            }
        }
        if self.soma.is_none() {
            self.soma = get("SOMA_URL");
        }
        if self.daemon.is_none() {
            self.daemon = get("REACHY_DAEMON");
        }
        if self.url.is_none() {
            self.url = get("ERLKONIG_URL");
        }
        if self.data_dir.is_none() {
            self.data_dir = get("ERLKONIG_DATA_DIR").map(PathBuf::from);
        }
        if self.workspace.is_none() {
            self.workspace = get("ERLKONIG_WORKSPACE");
        }
        Ok(self)
    }

    /// Whether this command needs the running owner's workspace storage.
    pub fn needs_owner_store(&self) -> bool {
        matches!(
            self.command,
            Some(
                HostCommand::Look { .. }
                    | HostCommand::Gaze { .. }
                    | HostCommand::Feel { keep: true, .. }
            )
        )
    }

    /// Whether this command contacts Soma's held camera (`/camera/frame` or calibration).
    pub fn needs_soma_camera(&self) -> bool {
        matches!(
            self.command,
            Some(
                HostCommand::Look { .. }
                    | HostCommand::Gaze { .. }
                    | HostCommand::Observe {
                        no_frame: false,
                        ..
                    }
            )
        )
    }

    pub fn help_text() -> String {
        Self::command().render_help().to_string()
    }

    /// Validate that explicit hardware controller flags are present and valid
    /// before touching any owner or device.
    pub fn validate_controller(&self) -> Result<()> {
        build_device(self).map(|_| ())
    }
}

fn non_empty(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn build_device(cli: &HostCli) -> Result<(Device, Option<String>)> {
    let Some(motion) = cli.motion else {
        bail!(
            "body hardware is disabled until configured: specify --motion soma --soma <URL> \
             (or --motion daemon --daemon <URL>)"
        );
    };
    let soma = non_empty(cli.soma.as_deref());
    let daemon = non_empty(cli.daemon.as_deref());

    match motion {
        HostMotion::Soma => {
            let soma_url = soma.context(
                "body hardware with --motion soma requires explicit --soma <URL> (or SOMA_URL)",
            )?;
            // Empty daemon URL guarantees no fallback to Pollen is even representable.
            let device = Device::new(String::new()).with_soma(soma_url.clone(), Motion::Soma);
            Ok((device, Some(soma_url)))
        }
        HostMotion::Daemon => {
            let daemon_url = daemon.context(
                "body hardware with --motion daemon requires explicit --daemon <URL> \
                 (or REACHY_DAEMON)",
            )?;
            if cli.needs_soma_camera() && soma.is_none() {
                bail!(
                    "this frame-taking command reads Soma's camera even under --motion daemon: \
                     specify explicit --soma <URL> (or SOMA_URL)"
                );
            }
            let device =
                Device::new(daemon_url).with_soma(soma.clone().unwrap_or_default(), Motion::Daemon);
            Ok((device, soma))
        }
    }
}

fn seconds(value: f64) -> Result<Duration> {
    Duration::try_from_secs_f64(value).context("seconds must be finite and nonnegative")
}

fn parse_pose(text: &str) -> Result<[f64; 9]> {
    let values = text
        .split(',')
        .map(|v| v.trim().parse::<f64>())
        .collect::<std::result::Result<Vec<_>, _>>()
        .context("bad pose number")?;
    let len = values.len();
    values.try_into().map_err(|_| {
        anyhow::anyhow!(
            "pose needs 9 reals (x,y,z,roll,pitch,yaw,body_yaw,ant_right,ant_left), got {len}"
        )
    })
}

fn private_temp_dir(prefix: &str) -> Result<tempfile::TempDir> {
    let dir = tempfile::Builder::new()
        .prefix(prefix)
        .tempdir()
        .context("create private temporary directory")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
            .context("restrict temporary directory permissions to 0700")?;
    }
    Ok(dir)
}

/// Execute an explicit host-local `erlkonig body` invocation.
pub fn execute_with_store(
    cli: HostCli,
    store: Option<&mut dyn BodyStore>,
    stdin: &mut dyn Read,
    out: &mut Out<'_>,
) -> Result<()> {
    execute_with_store_and_stop(cli, store, stdin, None, out)
}

/// Execute with an optional caller-supplied cancellation flag for `feel --loop`
/// (when `None`, `feel --loop` installs a real Ctrl-C handler and propagates
/// installation errors).
pub fn execute_with_store_and_stop(
    cli: HostCli,
    store: Option<&mut dyn BodyStore>,
    stdin: &mut dyn Read,
    stop_flag: Option<Arc<AtomicBool>>,
    out: &mut Out<'_>,
) -> Result<()> {
    if cli.command.is_none() {
        return out.text(HostCli::help_text());
    }

    if !cli.needs_owner_store()
        && (cli.workspace.is_some() || cli.url.is_some() || cli.data_dir.is_some())
    {
        bail!(
            "owner storage flags (--url, --data-dir, --workspace) apply only to `look`, `gaze`, \
             and `feel --keep`, not hardware-only commands; omit them and unset \
             ERLKONIG_URL/ERLKONIG_DATA_DIR/ERLKONIG_WORKSPACE for hardware-only commands"
        );
    }

    let (device, soma_url) = build_device(&cli)?;

    match cli.command.expect("checked above") {
        HostCommand::Pose => presentation::pose(&device.pose()?, out),
        HostCommand::Wake => {
            device.wake()?;
            out.line("waking up")
        }
        HostCommand::Sleep => match device.sleep()? {
            Slept::Now => out.line("going to sleep"),
            Slept::Already => out.line("already asleep: limp at the sleep pose"),
        },
        HostCommand::Gesture { name } => {
            device.gesture(Gesture::parse(&name)?)?;
            out.line(name.to_lowercase())
        }
        HostCommand::Act {
            pose,
            duration,
            dt,
            now,
        } => {
            let action = if let Some(spec) = pose.strip_prefix('@') {
                let text = if spec == "-" {
                    let mut text = String::new();
                    stdin.read_to_string(&mut text)?;
                    text
                } else {
                    std::fs::read_to_string(spec).with_context(|| format!("read chunk {spec}"))?
                };
                let rows: Vec<Vec<f64>> = serde_json::from_str(&text)
                    .context("parse chunk JSON (array of 9-real arrays)")?;
                let poses = rows
                    .into_iter()
                    .enumerate()
                    .map(|(i, row)| {
                        let len = row.len();
                        row.try_into().map_err(|_| {
                            anyhow::anyhow!("chunk waypoint {i} needs 9 reals, got {len}")
                        })
                    })
                    .collect::<Result<Vec<[f64; 9]>>>()?;
                Action::Chunk {
                    poses,
                    interval: seconds(dt)?,
                }
            } else {
                Action::Pose {
                    pose: parse_pose(&pose)?,
                    duration: seconds(duration)?,
                    immediate: now,
                }
            };
            presentation::action(&device.act(&action)?, out)
        }
        HostCommand::Observe { frame, no_frame } => {
            let observation = device.observe(!no_frame)?;
            let (frame_path, dimensions, mime) = if let Some(captured) = observation.frame {
                let extension = if captured.mime == "image/png" {
                    "png"
                } else {
                    "jpg"
                };
                let path = match frame {
                    Some(explicit) => {
                        write_private_file(&explicit, captured.bytes.as_ref())?;
                        explicit
                    }
                    None => write_unique_private_file(
                        "erlkonig-body-observe-",
                        extension,
                        captured.bytes.as_ref(),
                    )?,
                };
                (
                    Some(path),
                    [captured.width, captured.height],
                    Some(captured.mime),
                )
            } else {
                (None, [0, 0], None)
            };
            // Slots 7 and 8 are right then left antenna in both Soma (ID17/ID18,
            // soma.rs:78-91) and Pollen (device.rs:551), matching `act`.
            let value = serde_json::json!({
                "t": presentation::format_time(observation.tai_ns),
                "frame": frame_path.map(|p| p.display().to_string()),
                "frame_size": dimensions,
                "frame_mime": mime,
                "state": observation.state,
                "state_layout": [
                    "head_x_m",
                    "head_y_m",
                    "head_z_m",
                    "head_roll_rad",
                    "head_pitch_rad",
                    "head_yaw_rad",
                    "body_yaw_rad",
                    "antenna_r_rad",
                    "antenna_l_rad"
                ],
                "touch": observation.touch.map(|d| serde_json::json!({
                    "doa_angle_rad": d["angle"].as_f64(),
                    "doa_speech": d["speech_detected"].as_bool()
                })),
                "raw": true,
                "note": "no resize/normalize — VLA owns preprocessing"
            });
            out.line(serde_json::to_string_pretty(&value)?)
        }
        HostCommand::Feel {
            secs,
            loop_,
            keep,
            respond,
            note,
        } => {
            let mut store = if keep {
                let s = store.context("feel --keep requires the running owner's workspace store")?;
                s.preflight_write()
                    .context("Body WRITE preflight failed before feel --keep")?;
                Some(s)
            } else {
                None
            };
            let duration = seconds(secs.unwrap_or(if loop_ { 300.0 } else { 12.0 }))?;
            let stop = match stop_flag {
                Some(flag) => flag,
                None => {
                    let flag = Arc::new(AtomicBool::new(false));
                    if loop_ {
                        let requested = Arc::clone(&flag);
                        ctrlc::set_handler(move || requested.store(true, Ordering::SeqCst))
                            .context("install Ctrl-C handler")?;
                    }
                    flag
                }
            };
            if loop_ {
                out.line(format!(
                    "feeling continuously for {:.0}s — pet the top of my head whenever; Ctrl-C to stop.",
                    duration.as_secs_f64()
                ))?;
            } else {
                out.line(format!(
                    "feeling for {:.0}s — touch the top of my head…",
                    duration.as_secs_f64()
                ))?;
            }
            let start = Instant::now();
            let mut count = 0;
            loop {
                if loop_ && (start.elapsed() >= duration || stop.load(Ordering::SeqCst)) {
                    break;
                }
                let felt = device.feel(if loop_ {
                    Duration::from_secs(3)
                } else {
                    duration
                })?;
                if loop_ && stop.load(Ordering::SeqCst) {
                    break;
                }
                if felt.touched() {
                    count += 1;
                    presentation::felt(&felt, out)?;
                    if respond {
                        if loop_ && stop.load(Ordering::SeqCst) {
                            break;
                        }
                        device
                            .gesture(Gesture::Wiggle)
                            .context("respond to touch with wiggle")?;
                    }
                    if let Some(store) = store.as_deref_mut() {
                        if loop_ && stop.load(Ordering::SeqCst) {
                            break;
                        }
                        let input = felt.capture_input(note.as_deref());
                        let receipt = store.capture_touch(&input.pose, input.note.as_deref())?;
                        out.line(format!("  kept it — {}", receipt.trim()))?;
                    }
                } else if !loop_ {
                    out.line(format!(
                        "quiet — I didn't feel a touch. (head still to {:.0} mrad over {} head samples.)",
                        felt.head_deflect * 1000.0,
                        felt.head_samples
                    ))?;
                }
                if !loop_ {
                    break;
                }
            }
            if loop_ {
                out.line(format!(
                    "(stopped{} — felt {count} touch{} this session)",
                    if stop.load(Ordering::SeqCst) {
                        " by request"
                    } else {
                        ""
                    },
                    if count == 1 { "" } else { "es" }
                ))?;
            }
            Ok(())
        }
        HostCommand::Look { note } => {
            let store = store.context("look requires the running owner's workspace store")?;
            store
                .preflight_write()
                .context("Body WRITE preflight failed before look")?;
            let (frame, pose) = device.capture_look()?;
            let dir = private_temp_dir("erlkonig-body-look-")?;
            let ext = if frame.mime == "image/png" {
                "png"
            } else {
                "jpg"
            };
            let path = dir.path().join(format!("frame.{ext}"));
            write_private_file(&path, frame.bytes.as_ref())?;
            let receipt = store.capture_vision(
                &path,
                &frame.mime,
                frame.width,
                frame.height,
                &pose,
                note.as_deref(),
            )?;
            out.text(receipt)
        }
        HostCommand::Gaze {
            u,
            v,
            max_step_deg,
            tolerance_deg,
            iterations,
            duration,
            note,
        } => {
            let settings = GazeSettings {
                max_step: max_step_deg.to_radians(),
                tolerance: tolerance_deg.to_radians(),
                iterations,
                duration_s: duration,
                ..Default::default()
            };
            settings.validate()?;
            let soma_url = soma_url
                .context("gaze requires explicit --soma <URL> (or SOMA_URL) for Soma's camera")?;
            let store = store.context("gaze requires the running owner's workspace store")?;
            store
                .preflight_write()
                .context("Body WRITE preflight failed before gaze")?;
            let eye = SomaEye::new(&soma_url)?;
            let run = gaze::run(&eye, &device, [u, v], settings)?;
            let dir = private_temp_dir("erlkonig-body-gaze-")?;
            let wire = run.write_wire(dir.path())?;
            let rendered = store.record_gaze(&wire, note.as_deref())?;
            drop(dir);
            ensure!(
                !rendered.trim().is_empty(),
                "owner returned an empty gaze recording receipt"
            );
            out.text(rendered)?;
            match &run.stopped {
                Some(why) => bail!("gaze stopped: {why}"),
                None => Ok(()),
            }
        }
    }
}

#[cfg(test)]
#[path = "host_tests.rs"]
mod host_tests;
