//! Host CLI: device configuration, @ action chunks and filesystem exports.
use super::device::{Action, Device, Gesture, Motion, Slept, DEFAULT_DAEMON};
use super::{presentation, Body};
use crate::out::Out;
use anyhow::{Context, Result};
use clap::{CommandFactory, Parser, Subcommand};
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, Instant};

#[derive(Parser)]
#[command(
    version = crate::GIT_VERSION,
    name = "body",
    about = "The Reachy Mini body: perception in, action out, deliberate captures to the pile"
)]
pub struct Cli {
    #[command(flatten)]
    workspace: crate::cli_workspace::WorkspaceArgs,
    /// Path to the pile file. Required only by commands that keep or read data.
    #[arg(long, env = "PILE")]
    pile: Option<PathBuf>,
    /// Existing durable signing-key file. Reads and writes never create it.
    #[arg(long, env = "TRIBLESPACE_KEY")]
    key: Option<PathBuf>,
    /// Daemon base URL
    #[arg(long, env = "REACHY_DAEMON", default_value = DEFAULT_DAEMON)]
    daemon: String,
    /// Soma base URL: the camera and its calibration, and the motors when
    /// Soma holds them.
    #[arg(long, global = true, env = "SOMA_URL", default_value = soma_client::DEFAULT_BASE)]
    soma: String,
    /// Which head moves: auto takes Soma when its /api/daemon/status says
    /// "live motors", and the daemon otherwise; soma or daemon force one.
    #[arg(long, env = "REACHY_MOTION", value_enum, default_value_t = Motion::Auto)]
    motion: Motion,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Read the body's current proprioceptive state (head pose, body yaw,
    /// antennas, audio direction) and daemon status. Read-only.
    Pose,
    /// Feel for a touch: a hand sweeping the head registers as the audio
    /// direction-of-arrival sweeping across the mic array. Reports what was
    /// felt; `--keep` remembers it as a touch capture in the pile.
    Feel {
        /// Seconds to feel for — one window, or the whole session under --loop
        /// (default 12; loop default 300).
        #[arg(long)]
        secs: Option<f64>,
        /// Keep feeling in short windows and answer each touch — a petting
        /// session. Ctrl-C to stop.
        #[arg(long = "loop")]
        loop_: bool,
        /// Remember a felt touch as a capture in the pile.
        #[arg(long)]
        keep: bool,
        /// Answer a felt touch with a gentle antenna-wiggle.
        #[arg(long)]
        respond: bool,
        /// A note for the kept touch ("a gentle pet from JP").
        #[arg(long)]
        note: Option<String>,
    },
    /// Make a gentle gesture: nod, shake, wiggle, perk, look-left,
    /// look-right, center.
    Gesture {
        /// Gesture name.
        name: String,
    },
    /// Set or read the current INTENT — gemma's reasoned instruction that
    /// conditions the VLA (the perceive→reason→act seam). With text: writes a
    /// timestamped intent in the Body collection. Without: prints the LATEST
    /// intent text to stdout (what the control loop reads each cycle), time to
    /// stderr.
    Intent {
        /// The instruction to set ("lean into the touch, perk the antennas").
        /// Omit to read the latest intent instead.
        text: Option<String>,
    },
    /// Capture one frame of Soma's held camera into the pile and return a handle. Stores the
    /// proprioceptive pose alongside the frame so it can be grounded later.
    Look {
        /// Why you chose to remember this moment (the deliberate note).
        #[arg(long)]
        note: Option<String>,
    },
    /// Turn the head toward pixel (U, V) of Soma's current frame, then check
    /// in fresh frames that the patch there sits in the frame centre; correct
    /// up to --iterations times. Each move changes yaw and pitch by at most
    /// --max-step-deg. Ends out_of_reach, naming the axis, when the head does
    /// not follow a move (less than a third of a change of 0.05 rad or more)
    /// or the target lies past the neck (checked against the body yaw read
    /// before every move, the first included). A frame counts as fresh only
    /// when Soma's stamp shows its exposure began after the move returned.
    /// Ends stopped, recorded and with a non-zero exit, when a turn, readback,
    /// frame or decode fails partway. Keeps every frame, the state around
    /// each move (with the legs and the daemon's targets), each move's
    /// prediction error and how far off centre the target was seen. Never
    /// sends a body yaw (`body act` does).
    Gaze {
        /// Column of the pixel, OpenCV convention (centre of pixel 0 at 0).
        u: f64,
        /// Row of the pixel.
        v: f64,
        /// Largest change of yaw and of pitch in one move, degrees (at most 34).
        #[arg(long, default_value_t = 0.3f64.to_degrees())]
        max_step_deg: f64,
        /// Centred when the target is within this of the optical axis, degrees.
        #[arg(long, default_value_t = 1.5)]
        tolerance_deg: f64,
        /// Most moves (1 to 5).
        #[arg(long, default_value_t = 3)]
        iterations: usize,
        /// Duration of each move, seconds.
        #[arg(long, default_value_t = 0.6)]
        duration: f64,
        /// A note for the frame aimed in.
        #[arg(long)]
        note: Option<String>,
    },
    /// List deliberate captures kept in the pile.
    List,
    /// Extract a capture's payload. Use @- for stdout, or omit for a default name.
    Get {
        /// Capture entity id (or prefix).
        id: String,
        /// Output path. Omit for a default name, @- for stdout.
        output: Option<String>,
    },
    /// Gentle wake-up motion (the head's own, bounded). Under Soma: torque
    /// on, then 2 s to the neutral pose.
    Wake,
    /// Gentle go-to-sleep motion (the head's own, bounded); ends limp. Under
    /// Soma a limp head already at the sleep pose is left as it is.
    Sleep,
    /// Emit a RAW observation for a VLA loop as JSON: a native-resolution
    /// frame + the 9-real state vector + the touch channel. No resize, no
    /// normalize — the body stays dumb, the VLA owns preprocessing.
    Observe {
        /// Where to write the frame, as Soma's camera encoded it (JPEG;
        /// default a temp path).
        #[arg(long)]
        frame: Option<PathBuf>,
        /// Skip the camera frame (state + touch only — fast).
        #[arg(long)]
        no_frame: bool,
    },
    /// Execute an ABSOLUTE pose target in raw SDK units — 9 reals
    /// `x,y,z,roll,pitch,yaw,body_yaw,ant_right,ant_left` — as a single pose, or a
    /// chunk (JSON array of 9-real arrays via @file / @-) streamed as waypoints.
    Act {
        /// "x,y,z,roll,pitch,yaw,body_yaw,ant_right,ant_left", or @file / @- for a chunk.
        /// `allow_hyphen_values` so a negative-leading pose (e.g. "-0.01,...")
        /// isn't mis-parsed as a flag — the VLA emits negative values constantly.
        #[arg(allow_hyphen_values = true)]
        pose: String,
        /// Seconds for a single smooth move (goto). Ignored when streaming a chunk.
        #[arg(long, default_value_t = 0.5)]
        duration: f64,
        /// Seconds between chunk waypoints (set_target streaming).
        #[arg(long, default_value_t = 0.04)]
        dt: f64,
        /// Single pose: snap immediately (set_target) instead of a smooth goto.
        #[arg(long)]
        now: bool,
    },
}

pub fn main() -> Result<()> {
    let cli = Cli::parse();
    if cli.command.is_none() {
        Cli::command().print_help()?;
        println!();
        return Ok(());
    }
    crate::cli::with_output("body", |out| execute(cli, out))
}
fn storage(
    workspace: &crate::cli_workspace::WorkspaceArgs,
    pile: Option<PathBuf>,
    key: Option<PathBuf>,
) -> Result<Body> {
    Ok(Body::with_storage(workspace.storage(
        pile.context("this command requires --pile (or PILE); hardware-only commands do not")?,
        key,
    )?))
}
fn seconds(value: f64) -> Result<Duration> {
    Duration::try_from_secs_f64(value).context("seconds must be finite and nonnegative")
}

pub fn execute(cli: Cli, out: &mut Out<'_>) -> Result<()> {
    if cli.workspace.workspace.is_some() && cli.command.is_some() {
        anyhow::ensure!(
            matches!(&cli.command, Some(Command::Intent { .. } | Command::Look { .. }
                | Command::Gaze { .. } | Command::List | Command::Get { .. } | Command::Feel { keep: true, .. })),
            "workspace selection applies only to stored Body captures and intents, not hardware-only commands; omit --workspace and unset FACULTIES_WORKSPACE for this command"
        );
    }
    let soma = cli.soma.clone();
    let device = Device::new(cli.daemon).with_soma(cli.soma, cli.motion);
    match cli.command {
        None => out.text(Cli::command().render_help().to_string()),
        Some(Command::Pose) => presentation::pose(&device.pose()?, out),
        Some(Command::Wake) => {
            device.wake()?;
            out.line("waking up")
        }
        Some(Command::Sleep) => match device.sleep()? {
            Slept::Now => out.line("going to sleep"),
            Slept::Already => out.line("already asleep: limp at the sleep pose"),
        },
        Some(Command::Gesture { name }) => {
            device.gesture(Gesture::parse(&name)?)?;
            out.line(name.to_lowercase())
        }
        Some(Command::Intent { text }) => {
            let body = storage(&cli.workspace, cli.pile, cli.key)?;
            if let Some(text) = text {
                presentation::intent_set(&body.set_intent(&text)?, out)
            } else {
                let intent = body.intent()?;
                // Intent stdout is the VLA's plain instruction, not a report.
                if let Some(value) = &intent {
                    eprintln!("  ({})", presentation::format_time(value.tai_ns));
                }
                presentation::intent(intent.as_ref(), out)
            }
        }
        Some(Command::Look { note }) => presentation::captured(
            &device.look(
                &storage(&cli.workspace, cli.pile, cli.key)?,
                note.as_deref(),
            )?,
            out,
        ),
        Some(Command::Gaze {
            u,
            v,
            max_step_deg,
            tolerance_deg,
            iterations,
            duration,
            note,
        }) => {
            let pile = cli
                .pile
                .context("this command requires --pile (or PILE); hardware-only commands do not")?;
            let settings = super::gaze::GazeSettings {
                max_step: max_step_deg.to_radians(),
                tolerance: tolerance_deg.to_radians(),
                iterations,
                duration_s: duration,
                ..Default::default()
            };
            let eye = super::gaze::SomaEye::new(&soma)?;
            // Recorded whatever happened, then a stopped gaze is an error.
            let (id, run) = super::gaze::gaze_with_workspace(
                &cli.workspace,
                pile,
                cli.key,
                &eye,
                &device,
                [u, v],
                settings,
                note.as_deref(),
            )?;
            presentation::gazed(&run, id, out)?;
            match &run.stopped {
                Some(why) => anyhow::bail!("gaze {id:x} stopped: {why}"),
                None => Ok(()),
            }
        }
        Some(Command::List) => {
            let list = storage(&cli.workspace, cli.pile, cli.key)?.list()?;
            out.notes(&list.notes)?;
            presentation::list(&list, out)
        }
        Some(Command::Get { id, output }) => {
            let crate::storage::Noted {
                value: export,
                notes,
            } = storage(&cli.workspace, cli.pile, cli.key)?.get(&id)?;
            out.notes(&notes)?;
            if output.as_deref() == Some("@-") {
                let uri = export.uri();
                out.blob(export.bytes, "application/octet-stream", uri)
            } else {
                let path = output.map(PathBuf::from).unwrap_or_else(|| {
                    PathBuf::from(format!("{}.png", &format!("{:x}", export.id)[..12]))
                });
                std::fs::write(&path, export.bytes.as_ref())
                    .with_context(|| format!("write {}", path.display()))?;
                out.line(format!(
                    "Wrote {} ({} KiB)",
                    path.display(),
                    export.bytes.len() / 1024
                ))
            }
        }
        Some(Command::Act {
            pose,
            duration,
            dt,
            now,
        }) => {
            let action = if let Some(spec) = pose.strip_prefix('@') {
                let text = if spec == "-" {
                    use std::io::Read;
                    let mut text = String::new();
                    std::io::stdin().read_to_string(&mut text)?;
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
        Some(Command::Observe { frame, no_frame }) => {
            let observation = device.observe(!no_frame)?;
            let (frame_path, dimensions, mime) = if let Some(captured) = observation.frame {
                let extension = if captured.mime == "image/png" {
                    "png"
                } else {
                    "jpg"
                };
                let path = frame.unwrap_or_else(|| {
                    std::env::temp_dir().join(format!("body_observe.{extension}"))
                });
                std::fs::write(&path, captured.bytes.as_ref())
                    .with_context(|| format!("write {}", path.display()))?;
                (
                    Some(path),
                    [captured.width, captured.height],
                    Some(captured.mime),
                )
            } else {
                (None, [0, 0], None)
            };
            // The 8th and 9th reals are the right and the left antenna (the
            // controller's order). The layout names below say l, r: they are
            // kept as they are because readers key on them (Mary's
            // mini_frankenmodel_realdesk), and renaming them is its own change.
            let value = serde_json::json!({
                "t": presentation::format_time(observation.tai_ns), "frame": frame_path.map(|p|p.display().to_string()),
                "frame_size": dimensions, "frame_mime": mime, "state": observation.state,
                "state_layout": ["head_x_m","head_y_m","head_z_m","head_roll_rad","head_pitch_rad","head_yaw_rad","body_yaw_rad","antenna_l_rad","antenna_r_rad"],
                "touch": observation.touch.map(|d|serde_json::json!({"doa_angle_rad":d["angle"].as_f64(),"doa_speech":d["speech_detected"].as_bool()})),
                "raw":true,"note":"no resize/normalize — VLA owns preprocessing"
            });
            out.line(serde_json::to_string_pretty(&value)?)
        }
        Some(Command::Feel {
            secs,
            loop_,
            keep,
            respond,
            note,
        }) => {
            let body = if keep {
                Some(storage(&cli.workspace, cli.pile, cli.key)?)
            } else {
                None
            };
            feel(
                &device,
                body.as_ref(),
                secs,
                loop_,
                respond,
                note.as_deref(),
                out,
            )
        }
    }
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
fn feel(
    device: &Device,
    body: Option<&Body>,
    secs: Option<f64>,
    loop_: bool,
    respond: bool,
    note: Option<&str>,
    out: &mut Out<'_>,
) -> Result<()> {
    let duration = seconds(secs.unwrap_or(if loop_ { 300.0 } else { 12.0 }))?;
    let stop = Arc::new(AtomicBool::new(false));
    if loop_ {
        let requested = Arc::clone(&stop);
        ctrlc::set_handler(move || requested.store(true, Ordering::SeqCst))
            .context("install Ctrl-C handler")?;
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
        if felt.touched() {
            count += 1;
            presentation::felt(&felt, out)?;
            if respond {
                if let Err(error) = device.gesture(Gesture::Wiggle) {
                    out.line(format!("  (couldn't wiggle back: {error})"))?;
                }
            }
            if let Some(body) = body {
                let receipt = body.capture(&felt.capture_input(note))?;
                out.line(format!(
                    "  kept it — {}",
                    &format!("{:x}", receipt.id)[..12]
                ))?;
            }
        } else if !loop_ {
            out.line(format!(
                "quiet — I didn't feel a touch. (head still to {:.0} mrad over {} samples.)",
                felt.head_deflect * 1000.0,
                felt.samples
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

#[cfg(test)]
mod workspace_tests {
    use super::*;

    #[test]
    fn selected_hardware_only_commands_fail_before_device_or_stdin_access() {
        let revision = format!("{:X}", triblespace::prelude::genid().id);
        for command in [
            vec!["pose"],
            vec!["wake"],
            vec!["sleep"],
            vec!["gesture", "nod"],
            vec!["feel"],
            vec!["observe"],
            vec!["act", "@-"],
        ] {
            let mut args = vec!["body", "--workspace", revision.as_str()];
            args.extend(command);
            let cli = Cli::try_parse_from(args).unwrap();
            let error = execute(cli, &mut Out::new(&mut |_| Ok(()))).unwrap_err();
            assert!(error.to_string().contains("hardware-only commands"));
        }
    }

    #[test]
    fn selected_help_does_not_open_a_destination() {
        let revision = format!("{:X}", triblespace::prelude::genid().id);
        let cli = Cli::try_parse_from(["body", "--workspace", &revision]).unwrap();
        execute(cli, &mut Out::new(&mut |_| Ok(()))).unwrap();
    }

    #[test]
    fn selected_capture_requires_bootstrap_before_device_access() {
        let revision = format!("{:X}", triblespace::prelude::genid().id);
        let directory = tempfile::tempdir().unwrap();
        let pile = directory.path().join("absent.pile");
        let key = directory.path().join("absent.key");
        let cli = Cli::try_parse_from([
            "body",
            "--workspace",
            &revision,
            "--pile",
            pile.to_str().unwrap(),
            "--key",
            key.to_str().unwrap(),
            "look",
        ])
        .unwrap();
        assert!(execute(cli, &mut Out::new(&mut |_| Ok(()))).is_err());
        assert!(!pile.exists());
        assert!(!key.exists());
    }
}
