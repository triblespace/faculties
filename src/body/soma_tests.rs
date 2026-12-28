//! The Soma head behind Body's verbs, driven through the CLI against fake
//! Pollen and Soma servers. Nothing here reaches a robot.

use super::device::{Device, Motion};
use super::host::{execute_with_store, HostCli};
use crate::out::{Out, Part};
use clap::Parser;
use serde_json::{json, Value};
use soma_client::gaze::{pose_from_xyz_rpy, Pose};
use std::io::{BufRead, BufReader, Read, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Clone, Debug)]
struct Seen {
    method: String,
    path: String,
    body: String,
}

struct Fake {
    base: String,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Fake {
    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
    fn posts(&self) -> Vec<Seen> {
        self.seen()
            .into_iter()
            .filter(|s| s.method == "POST")
            .collect()
    }
}

/// A one-request-per-connection HTTP server answering every request with
/// `route(method, path, body) -> (status, body)` and recording it.
fn fake(route: impl Fn(&str, &str, &str) -> (u16, String) + Send + 'static) -> Fake {
    fake_raw(move |method, path, body| {
        let (status, answer) = route(method, path, body);
        (
            status,
            vec![("content-type".to_owned(), "application/json".to_owned())],
            answer.into_bytes(),
        )
    })
}

/// [`fake`] with headers and a binary body.
fn fake_raw(
    route: impl Fn(&str, &str, &str) -> (u16, Vec<(String, String)>, Vec<u8>) + Send + 'static,
) -> Fake {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request = String::new();
            if reader.read_line(&mut request).is_err() {
                continue;
            }
            let mut length = 0usize;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() || line == "\r\n" || line.is_empty() {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    if name.eq_ignore_ascii_case("content-length") {
                        length = value.trim().parse().unwrap_or(0);
                    }
                }
            }
            let mut body = vec![0u8; length];
            let _ = reader.read_exact(&mut body);
            let body = String::from_utf8_lossy(&body).into_owned();
            let mut parts = request.split_whitespace();
            let method = parts.next().unwrap_or_default().to_owned();
            let path = parts.next().unwrap_or_default().to_owned();
            let (status, headers, answer) = route(&method, &path, &body);
            log.lock().unwrap().push(Seen { method, path, body });
            let mut stream = stream;
            let mut head = format!("HTTP/1.1 {status} X\r\n");
            for (name, value) in headers {
                head.push_str(&format!("{name}: {value}\r\n"));
            }
            head.push_str(&format!(
                "content-length: {}\r\nconnection: close\r\n\r\n",
                answer.len()
            ));
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&answer);
        }
    });
    Fake { base, seen }
}

fn run(args: &[&str]) -> (anyhow::Result<()>, String) {
    let mut argv: Vec<&str> = Vec::with_capacity(args.len() + 2);
    argv.push(args[0]);
    if !args.contains(&"--motion") {
        argv.push("--motion");
        argv.push("soma");
    }
    argv.extend_from_slice(&args[1..]);
    let cli = match HostCli::try_parse_from(&argv).map_err(|error| anyhow::anyhow!("{error}")) {
        Ok(cli) => match cli.with_env(|_| None) {
            Ok(cli) => cli,
            Err(error) => return (Err(error), String::new()),
        },
        Err(error) => return (Err(error), String::new()),
    };
    let mut text = String::new();
    let result = {
        let mut emit = |part: Part| {
            if let Part::Text { text: t } = part {
                text.push_str(&t);
            }
            Ok(())
        };
        execute_with_store(cli, None, &mut std::io::empty(), &mut Out::new(&mut emit))
    };
    (result, text)
}

const LIVE: &str = r#"{"status":"running","backend":"soma","motors":"live motors on /dev/ttyAMA3","audio":"x","camera":"y"}"#;
const MOCK: &str =
    r#"{"status":"running","backend":"soma","motors":"mock motors","audio":"x","camera":"y"}"#;

fn state(head: Pose, body_yaw: f64, antennas: [f64; 2], torque: bool) -> String {
    json!({
        "joints": {"body_yaw": body_yaw, "stewart": [0.0, 0.0, 0.0, 0.0, 0.0, 0.0], "antennas": antennas, "t": 0.0},
        "head_pose": head,
        "current_ma": null,
        "torque": torque,
        "servo_limits": null,
        "audio_active": false,
        "motor_stream": {"held": false, "targets": {}},
    })
    .to_string()
}

/// A Soma reporting `status`, serving `state`, and answering every motion
/// POST with `motion`.
fn soma(status: &'static str, state: String, motion: (u16, &'static str)) -> Fake {
    fake(move |method, path, _| match (method, path) {
        ("GET", "/api/daemon/status") => (200, status.to_owned()),
        ("GET", "/state") => (200, state.clone()),
        ("POST", _) => (motion.0, motion.1.to_owned()),
        _ => (404, r#"{"error":"no route"}"#.to_owned()),
    })
}

/// A Pollen daemon whose backend answers nothing (stopped) unless `alive`.
fn pollen(alive: bool) -> Fake {
    fake(move |_, _, _| {
        if alive {
            (200, "{}".to_owned())
        } else {
            (503, r#"{"detail":"backend not running"}"#.to_owned())
        }
    })
}

fn body(seen: &Seen) -> Value {
    serde_json::from_str(&seen.body).unwrap()
}

fn close(a: &Value, b: &[f64]) -> bool {
    let a: Vec<f64> = a
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_f64().unwrap())
        .collect();
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-9)
}

fn close_pose(a: &Value, b: &Pose) -> bool {
    (0..4).all(|r| close(&a[r], &b[r]))
}

#[test]
fn auto_wakes_through_soma_when_soma_holds_live_motors() {
    let soma = soma(
        LIVE,
        state(pose_from_xyz_rpy([0.0; 6]), 0.0, [0.0; 2], false),
        (200, r#"{"status":"awake"}"#),
    );
    let daemon = pollen(false);
    Device::new(daemon.base.clone())
        .with_soma(soma.base.clone(), Motion::Auto)
        .wake()
        .unwrap();
    let posts = soma.posts();
    assert_eq!(posts.len(), 1, "{posts:?}");
    assert_eq!(posts[0].path, "/motion/wake");
    assert!(daemon.seen().is_empty(), "{:?}", daemon.seen());
}

#[test]
fn auto_stays_with_pollen_when_soma_has_mock_motors() {
    let soma = soma(
        MOCK,
        state(pose_from_xyz_rpy([0.0; 6]), 0.0, [0.0; 2], false),
        (200, "{}"),
    );
    let daemon = pollen(true);
    Device::new(daemon.base.clone())
        .with_soma(soma.base.clone(), Motion::Auto)
        .wake()
        .unwrap();
    assert!(soma.posts().is_empty(), "{:?}", soma.posts());
    let paths: Vec<String> = daemon.posts().into_iter().map(|s| s.path).collect();
    assert_eq!(paths, ["/api/move/play/wake_up"]);
}

#[test]
fn an_explicit_motion_flag_forces_the_head() {
    let soma = soma(
        LIVE,
        state(pose_from_xyz_rpy([0.0; 6]), 0.0, [0.0; 2], false),
        (200, "{}"),
    );
    let daemon = pollen(true);
    let (result, _) = run(&[
        "body",
        "--daemon",
        &daemon.base,
        "--soma",
        &soma.base,
        "--motion",
        "daemon",
        "wake",
    ]);
    result.unwrap();
    assert!(soma.seen().is_empty(), "{:?}", soma.seen());
    assert_eq!(daemon.posts().len(), 1);
}

#[test]
fn sleep_far_from_init_lifts_to_init_then_sleeps_then_goes_limp() {
    // 20 mm up and 0.3 rad of pitch: about 37 magic from INIT, over 30.
    let head = pose_from_xyz_rpy([0.0, 0.0, 0.02, 0.0, 0.3, 0.0]);
    let soma = soma(
        LIVE,
        state(head, 0.1, [0.2, -0.2], true),
        (200, r#"{"status":"done"}"#),
    );
    let daemon = pollen(false);
    let (result, _) = run(&[
        "body",
        "--daemon",
        &daemon.base,
        "--soma",
        &soma.base,
        "sleep",
    ]);
    result.unwrap();
    let posts = soma.posts();
    let paths: Vec<&str> = posts.iter().map(|s| s.path.as_str()).collect();
    assert_eq!(paths, ["/motion/goto", "/motion/sleep", "/motors/torque"]);
    let lift = body(&posts[0]);
    assert!(
        close_pose(&lift["target"]["head"], &pose_from_xyz_rpy([0.0; 6])),
        "{lift}"
    );
    assert!(
        close(&lift["target"]["antennas"], &[-0.1745, 0.1745]),
        "{lift}"
    );
    assert_eq!(lift["target"]["body_yaw"], 0.0);
    assert_eq!(lift["duration_s"], 1.0);
    assert_eq!(body(&posts[2]), json!({"on": false}));
}

#[test]
fn sleep_near_init_goes_straight_to_sleep() {
    let soma = soma(
        LIVE,
        state(pose_from_xyz_rpy([0.0; 6]), 0.0, [0.0; 2], true),
        (200, "{}"),
    );
    let daemon = pollen(false);
    let (result, _) = run(&[
        "body",
        "--daemon",
        &daemon.base,
        "--soma",
        &soma.base,
        "sleep",
    ]);
    result.unwrap();
    let paths: Vec<String> = soma.posts().into_iter().map(|s| s.path).collect();
    assert_eq!(paths, ["/motion/sleep", "/motors/torque"]);
}

#[test]
fn a_limp_head_at_the_sleep_pose_is_already_asleep() {
    let sleeping = [
        [0.911, 0.004, 0.413, -0.021],
        [-0.004, 1.0, -0.001, 0.001],
        [-0.413, -0.001, 0.911, -0.044],
        [0.0, 0.0, 0.0, 1.0],
    ];
    let soma = soma(
        LIVE,
        state(sleeping, 0.0, [-3.05, 3.05], false),
        (200, "{}"),
    );
    let daemon = pollen(false);
    let (result, text) = run(&[
        "body",
        "--daemon",
        &daemon.base,
        "--soma",
        &soma.base,
        "sleep",
    ]);
    result.unwrap();
    assert!(soma.posts().is_empty(), "{:?}", soma.posts());
    assert!(text.contains("already asleep"), "{text}");
}

#[test]
fn a_limp_head_away_from_the_sleep_pose_is_not_moved() {
    let soma = soma(
        LIVE,
        state(pose_from_xyz_rpy([0.0; 6]), 0.0, [0.0; 2], false),
        (200, "{}"),
    );
    let daemon = pollen(false);
    let (result, _) = run(&[
        "body",
        "--daemon",
        &daemon.base,
        "--soma",
        &soma.base,
        "sleep",
    ]);
    let error = format!("{:#}", result.unwrap_err());
    assert!(error.contains("wake first"), "{error}");
    assert!(soma.posts().is_empty(), "{:?}", soma.posts());
}

#[test]
fn act_refuses_a_limp_body() {
    let soma = soma(
        LIVE,
        state(pose_from_xyz_rpy([0.0; 6]), 0.0, [0.0; 2], false),
        (200, r#"{"status":"done"}"#),
    );
    let daemon = pollen(false);
    let (result, _) = run(&[
        "body",
        "--daemon",
        &daemon.base,
        "--soma",
        &soma.base,
        "act",
        "0,0,0,0,0.1,0,0,0,0",
    ]);
    let error = format!("{:#}", result.unwrap_err());
    assert!(error.contains("wake first"), "{error}");
    assert!(soma.posts().is_empty(), "{:?}", soma.posts());
}

#[test]
fn act_sends_the_whole_target_in_soma_units() {
    let soma = soma(
        LIVE,
        state(pose_from_xyz_rpy([0.0; 6]), 0.0, [0.0; 2], true),
        (200, r#"{"status":"done"}"#),
    );
    let daemon = pollen(false);
    let (result, _) = run(&[
        "body",
        "--daemon",
        &daemon.base,
        "--soma",
        &soma.base,
        "act",
        "0.001,-0.002,0.003,0.04,0.05,0.06,0.07,0.3,-0.4",
        "--duration",
        "0.8",
    ]);
    result.unwrap();
    let posts = soma.posts();
    assert_eq!(posts.len(), 1, "{posts:?}");
    assert_eq!(posts[0].path, "/motion/goto");
    let goto = body(&posts[0]);
    let head = pose_from_xyz_rpy([0.001, -0.002, 0.003, 0.04, 0.05, 0.06]);
    assert!(close_pose(&goto["target"]["head"], &head), "{goto}");
    assert_eq!(goto["target"]["body_yaw"], 0.07);
    // Body's 8th and 9th reals pass through in order: [right, left] in both stacks.
    assert!(close(&goto["target"]["antennas"], &[0.3, -0.4]), "{goto}");
    assert_eq!(goto["duration_s"], 0.8);
    assert!(goto.get("basis").is_none_or(Value::is_null), "{goto}");
}

#[test]
fn act_now_is_a_goto_of_no_duration() {
    let soma = soma(
        LIVE,
        state(pose_from_xyz_rpy([0.0; 6]), 0.0, [0.0; 2], true),
        (200, r#"{"status":"done"}"#),
    );
    let daemon = pollen(false);
    let (result, _) = run(&[
        "body",
        "--daemon",
        &daemon.base,
        "--soma",
        &soma.base,
        "act",
        "0,0,0,0,0,0.1,0,0,0",
        "--now",
    ]);
    result.unwrap();
    let posts = soma.posts();
    assert_eq!(posts.len(), 1);
    assert_eq!(body(&posts[0])["duration_s"], 0.0);
}

#[test]
fn soma_refusals_are_shown_as_soma_said_them() {
    let refusal = r#"{"error":"safety: relative yaw 1.30 rad exceeds 1.13 rad"}"#;
    let soma = soma(
        LIVE,
        state(pose_from_xyz_rpy([0.0; 6]), 0.0, [0.0; 2], true),
        (422, refusal),
    );
    let daemon = pollen(false);
    let (result, _) = run(&[
        "body",
        "--daemon",
        &daemon.base,
        "--soma",
        &soma.base,
        "act",
        "0,0,0,0,0,1.3,0,0,0",
    ]);
    let error = format!("{:#}", result.unwrap_err());
    assert!(error.contains("422"), "{error}");
    assert!(error.contains(refusal), "{error}");
}

#[test]
fn a_gesture_fills_the_channels_it_does_not_move_from_the_state() {
    let head = pose_from_xyz_rpy([0.0, 0.001, -0.004, 0.01, 0.02, 0.15]);
    let soma = soma(
        LIVE,
        state(head, 0.2, [0.1, -0.1], true),
        (200, r#"{"status":"done"}"#),
    );
    let daemon = pollen(false);
    let (result, _) = run(&[
        "body",
        "--daemon",
        &daemon.base,
        "--soma",
        &soma.base,
        "gesture",
        "perk",
    ]);
    result.unwrap();
    let posts = soma.posts();
    assert_eq!(posts.len(), 1, "{posts:?}");
    let goto = body(&posts[0]);
    assert!(close_pose(&goto["target"]["head"], &head), "{goto}");
    assert_eq!(goto["target"]["body_yaw"], 0.2);
    assert!(close(&goto["target"]["antennas"], &[0.7, 0.7]), "{goto}");
}

#[test]
fn a_gesture_refuses_a_limp_body() {
    let soma = soma(
        LIVE,
        state(pose_from_xyz_rpy([0.0; 6]), 0.0, [0.0; 2], false),
        (200, "{}"),
    );
    let daemon = pollen(false);
    let (result, _) = run(&[
        "body",
        "--daemon",
        &daemon.base,
        "--soma",
        &soma.base,
        "gesture",
        "nod",
    ]);
    let error = format!("{:#}", result.unwrap_err());
    assert!(error.contains("wake first"), "{error}");
    assert!(soma.posts().is_empty());
}

#[test]
fn pose_reads_soma_state_and_says_which_head() {
    let head = pose_from_xyz_rpy([0.0, 0.0, -0.006, 0.0, 0.09, 0.25]);
    let soma = soma(LIVE, state(head, 0.1, [-0.17, 0.17], true), (200, "{}"));
    let daemon = pollen(false);
    let (result, text) = run(&[
        "body",
        "--daemon",
        &daemon.base,
        "--soma",
        &soma.base,
        "pose",
    ]);
    result.unwrap();
    assert!(text.contains("yaw=+0.2500"), "{text}");
    assert!(text.contains("pitch=+0.0900"), "{text}");
    assert!(text.contains("body yaw:    +0.1000"), "{text}");
    assert!(text.contains("torque:      on"), "{text}");
    assert!(text.contains("live motors on /dev/ttyAMA3"), "{text}");
}

/// A 4x2 JPEG, as Soma's held camera serves it.
fn jpeg() -> Vec<u8> {
    let image = image::RgbImage::from_pixel(4, 2, image::Rgb([200, 120, 40]));
    let mut bytes = Vec::new();
    image::DynamicImage::ImageRgb8(image)
        .write_to(
            &mut std::io::Cursor::new(&mut bytes),
            image::ImageFormat::Jpeg,
        )
        .unwrap();
    bytes
}

/// A Soma serving one frame on /camera/frame, and nothing else.
fn soma_camera(frame: Vec<u8>) -> Fake {
    fake_raw(move |method, path, _| match (method, path) {
        ("GET", "/camera/frame") => (
            200,
            vec![
                ("content-type".to_owned(), "image/jpeg".to_owned()),
                (
                    "x-soma-camera-frame".to_owned(),
                    "3,41,1765600000000000000,9000000000".to_owned(),
                ),
                ("x-soma-served-mono-ns".to_owned(), "9020000000".to_owned()),
                ("x-soma-capture-bound".to_owned(), "lower-bound".to_owned()),
            ],
            frame.clone(),
        ),
        ("GET", "/api/daemon/status") => (200, vec![], MOCK.as_bytes().to_vec()),
        _ => (404, vec![], b"{}".to_vec()),
    })
}

/// The camera has been Soma's since it took it from the daemon, whichever
/// head moves: `observe` takes its frame there even with the daemon's head.
#[test]
fn observe_takes_its_frame_from_somas_camera() {
    let frame = jpeg();
    let soma = soma_camera(frame.clone());
    let daemon = pollen(true);
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("seen.jpg");
    let (result, text) = run(&[
        "body",
        "--daemon",
        &daemon.base,
        "--soma",
        &soma.base,
        "--motion",
        "daemon",
        "observe",
        "--frame",
        path.to_str().unwrap(),
    ]);
    result.unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), frame);
    let printed: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(printed["frame_size"], json!([4, 2]), "{text}");
    assert_eq!(printed["frame_mime"], "image/jpeg", "{text}");
    let gets: Vec<String> = soma.seen().into_iter().map(|s| s.path).collect();
    assert!(gets.contains(&"/camera/frame".to_owned()), "{gets:?}");
}

/// `feel` under Soma samples Soma's own `/state` and `/audio/direction`
/// without calling Pollen, detecting both head deflection and DOA sweeps.
#[test]
fn feel_under_soma_reads_state_and_audio_direction() {
    let state_polls = Arc::new(AtomicUsize::new(0));
    let state_polls_srv = Arc::clone(&state_polls);
    let doa_polls = Arc::new(AtomicUsize::new(0));
    let doa_polls_srv = Arc::clone(&doa_polls);
    let soma = fake(move |method, path, _| match (method, path) {
        ("GET", "/api/daemon/status") => (200, LIVE.to_owned()),
        ("GET", "/state") => {
            let n = state_polls_srv.fetch_add(1, Ordering::SeqCst);
            let roll = if n % 2 == 0 { 0.0 } else { 0.14 };
            (
                200,
                state(pose_from_xyz_rpy([0.0, 0.0, 0.0, roll, 0.0, 0.0]), 0.0, [0.0; 2], true),
            )
        }
        ("GET", "/audio/direction") => {
            let n = doa_polls_srv.fetch_add(1, Ordering::SeqCst);
            let angle = if n % 2 == 0 { 0.5_f32 } else { 1.4_f32 };
            (
                200,
                json!({
                    "angle_radians": angle,
                    "speech_detected": n % 2 == 1,
                    "read_unix_s": 1700000000.0 + n as f64 * 0.05,
                })
                .to_string(),
            )
        }
        _ => (404, r#"{"error":"no route"}"#.to_owned()),
    });
    let daemon = pollen(false);
    let device = super::device::Device::new(daemon.base.clone())
        .with_soma(soma.base.clone(), super::device::Motion::Soma);
    let felt = device.feel(std::time::Duration::from_millis(220)).unwrap();
    assert!(felt.touched(), "head deflection must register as touched: {felt:?}");
    assert!(felt.head_deflect > 0.10, "expected ~0.14 rad deflect: {felt:?}");
    assert!(felt.sweeps >= 1, "expected DOA sweep >= 1: {felt:?}");
    assert!(felt.speech_ticks >= 1, "expected speech_ticks >= 1: {felt:?}");
    let sig: Value = serde_json::from_str(&felt.signature_json).unwrap();
    assert!(sig["head_samples"].as_u64().unwrap() >= 2, "{sig}");
    assert!(sig["doa_samples"].as_u64().unwrap() >= 2, "{sig}");
    assert_eq!(sig["doa_absent"], 0, "{sig}");
    assert_eq!(sig["doa_errors"], 0, "{sig}");
    assert!(daemon.seen().is_empty(), "{:?}", daemon.seen());
}

/// When Soma serves `/audio/direction` as `null` (disabled or board absent),
/// `feel` still measures head deflection from `/state` and reports `doa_samples=0`
/// and `doa_absent>0` honestly without touching Pollen.
#[test]
fn feel_under_soma_handles_null_audio_direction_with_head_deflection() {
    let state_polls = Arc::new(AtomicUsize::new(0));
    let state_polls_srv = Arc::clone(&state_polls);
    let soma = fake(move |method, path, _| match (method, path) {
        ("GET", "/api/daemon/status") => (200, LIVE.to_owned()),
        ("GET", "/state") => {
            let n = state_polls_srv.fetch_add(1, Ordering::SeqCst);
            let pitch = if n % 2 == 0 { 0.0 } else { 0.09 };
            (
                200,
                state(pose_from_xyz_rpy([0.0, 0.0, 0.0, 0.0, pitch, 0.0]), 0.0, [0.0; 2], true),
            )
        }
        ("GET", "/audio/direction") => (200, "null".to_owned()),
        _ => (404, r#"{"error":"no route"}"#.to_owned()),
    });
    let daemon = pollen(false);
    let device = super::device::Device::new(daemon.base.clone())
        .with_soma(soma.base.clone(), super::device::Motion::Soma);
    let felt = device.feel(std::time::Duration::from_millis(180)).unwrap();
    assert!(felt.touched(), "head deflection must trigger even with null DOA: {felt:?}");
    assert_eq!(felt.sweeps, 0);
    assert_eq!(felt.speech_ticks, 0);
    let sig: Value = serde_json::from_str(&felt.signature_json).unwrap();
    assert!(sig["head_samples"].as_u64().unwrap() >= 2, "{sig}");
    assert_eq!(sig["doa_samples"], 0, "{sig}");
    assert!(sig["doa_absent"].as_u64().unwrap() >= 2, "{sig}");
    assert_eq!(sig["doa_errors"], 0, "{sig}");
    assert!(daemon.seen().is_empty(), "{:?}", daemon.seen());
}

/// An HTTP 503 from Soma `/audio/direction` is counted in `doa_errors` rather
/// than silently collapsed into `doa_absent`.
#[test]
fn feel_under_soma_records_audio_direction_http_error_honestly() {
    let soma = fake(move |method, path, _| match (method, path) {
        ("GET", "/api/daemon/status") => (200, LIVE.to_owned()),
        ("GET", "/state") => (
            200,
            state(pose_from_xyz_rpy([0.0; 6]), 0.0, [0.0; 2], true),
        ),
        ("GET", "/audio/direction") => (503, r#"{"error":"usb busy"}"#.to_owned()),
        _ => (404, r#"{"error":"no route"}"#.to_owned()),
    });
    let daemon = pollen(false);
    let device = super::device::Device::new(daemon.base.clone())
        .with_soma(soma.base.clone(), super::device::Motion::Soma);
    let felt = device.feel(std::time::Duration::from_millis(160)).unwrap();
    assert!(!felt.touched());
    let sig: Value = serde_json::from_str(&felt.signature_json).unwrap();
    assert!(sig["head_samples"].as_u64().unwrap() >= 1, "{sig}");
    assert_eq!(sig["doa_samples"], 0, "{sig}");
    assert_eq!(sig["doa_absent"], 0, "{sig}");
    assert!(sig["doa_errors"].as_u64().unwrap() >= 1, "{sig}");
    assert!(daemon.seen().is_empty(), "{:?}", daemon.seen());
}

/// If Soma answers neither `/state` nor `/audio/direction`, `feel` fails
/// cleanly naming Soma without falling back to Pollen.
#[test]
fn feel_under_soma_errors_when_soma_returns_no_samples() {
    let soma = fake(move |method, path, _| match (method, path) {
        ("GET", "/api/daemon/status") => (200, LIVE.to_owned()),
        _ => (503, r#"{"error":"down"}"#.to_owned()),
    });
    let daemon = pollen(true);
    let device = super::device::Device::new(daemon.base.clone())
        .with_soma(soma.base.clone(), super::device::Motion::Soma);
    let error = format!("{:#}", device.feel(std::time::Duration::from_millis(150)).unwrap_err());
    assert!(error.contains("Soma"), "{error}");
    assert!(daemon.seen().is_empty(), "{:?}", daemon.seen());
}

/// When `/audio/direction` returns readings while
/// `/state` fails throughout, `feel` refuses instead of reporting 0 mrad head
/// stillness with zero head data.
#[test]
fn feel_under_soma_refuses_when_state_fails_even_if_audio_direction_answers() {
    let soma = fake(move |method, path, _| match (method, path) {
        ("GET", "/api/daemon/status") => (200, LIVE.to_owned()),
        ("GET", "/audio/direction") => (
            200,
            json!({
                "angle_radians": 1.1_f32,
                "speech_detected": false,
                "read_unix_s": 1700000000.0,
            })
            .to_string(),
        ),
        ("GET", "/state") => (503, r#"{"error":"motors unreadable"}"#.to_owned()),
        _ => (404, r#"{"error":"no route"}"#.to_owned()),
    });
    let daemon = pollen(false);
    let device = super::device::Device::new(daemon.base.clone())
        .with_soma(soma.base.clone(), super::device::Motion::Soma);
    let error = format!("{:#}", device.feel(std::time::Duration::from_millis(160)).unwrap_err());
    assert!(
        error.contains("Soma") && error.contains("0 head samples"),
        "{error}"
    );
    assert!(daemon.seen().is_empty(), "{:?}", daemon.seen());
}

/// A single `/state` reading cannot establish head
/// displacement, so `feel` refuses cleanly.
#[test]
fn feel_under_soma_refuses_single_head_sample() {
    let polls = Arc::new(AtomicUsize::new(0));
    let polls_srv = Arc::clone(&polls);
    let soma = fake(move |method, path, _| match (method, path) {
        ("GET", "/api/daemon/status") => (200, LIVE.to_owned()),
        ("GET", "/audio/direction") => (200, "null".to_owned()),
        ("GET", "/state") => {
            if polls_srv.fetch_add(1, Ordering::SeqCst) == 0 {
                (200, state(pose_from_xyz_rpy([0.0; 6]), 0.0, [0.0; 2], true))
            } else {
                (503, r#"{"error":"lost state"}"#.to_owned())
            }
        }
        _ => (404, r#"{"error":"no route"}"#.to_owned()),
    });
    let daemon = pollen(false);
    let device = super::device::Device::new(daemon.base.clone())
        .with_soma(soma.base.clone(), super::device::Motion::Soma);
    let error = format!("{:#}", device.feel(std::time::Duration::from_millis(160)).unwrap_err());
    assert!(
        error.contains("Soma") && error.contains("1 head sample,") && error.contains("0 DOA samples"),
        "{error}"
    );
    assert!(daemon.seen().is_empty(), "{:?}", daemon.seen());
}
