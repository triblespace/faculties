//! Loopback-mock tests for explicit host-local `erlkonig body` (`Phase 1.4`).
//! Zero live hardware, zero external network, zero pile re-opening.

use std::io::{Cursor, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{bail, Result};
use clap::Parser;

use super::*;
use crate::body::gaze_wire::GazeRunWire;
use crate::out::{Out, Part};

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

fn fake_raw(
    respond: impl Fn(&str, &str, &str) -> (u16, Vec<(String, String)>, Vec<u8>) + Send + Sync + 'static,
) -> Fake {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    let respond = Arc::new(respond);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let log = Arc::clone(&log);
            let respond = Arc::clone(&respond);
            std::thread::spawn(move || serve_one(stream, &log, &*respond));
        }
    });
    Fake { base, seen }
}

fn serve_one(
    mut stream: std::net::TcpStream,
    log: &Mutex<Vec<Seen>>,
    respond: &dyn Fn(&str, &str, &str) -> (u16, Vec<(String, String)>, Vec<u8>),
) {
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let header_end;
    loop {
        let n = match stream.read(&mut buf) {
            Ok(0) | Err(_) => return,
            Ok(n) => n,
        };
        raw.extend_from_slice(&buf[..n]);
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = pos + 4;
            break;
        }
    }
    let head = String::from_utf8_lossy(&raw[..header_end]).into_owned();
    let mut lines = head.lines();
    let first = lines.next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("").to_owned();
    let path = parts.next().unwrap_or("").to_owned();
    let content_len: usize = lines
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse().ok())
                .flatten()
        })
        .unwrap_or(0);
    while raw.len() < header_end + content_len {
        let n = match stream.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        raw.extend_from_slice(&buf[..n]);
    }
    let body = String::from_utf8_lossy(&raw[header_end..header_end + content_len]).into_owned();
    log.lock().unwrap().push(Seen {
        method: method.clone(),
        path: path.clone(),
        body: body.clone(),
    });
    let (status, headers, payload) = respond(&method, &path, &body);
    let reason = match status {
        200 => "OK",
        307 => "Temporary Redirect",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Error",
    };
    let mut response = format!("HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\n", payload.len());
    for (k, v) in headers {
        response.push_str(&format!("{k}: {v}\r\n"));
    }
    response.push_str("Connection: close\r\n\r\n");
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.write_all(&payload);
}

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

const LIVE: &str = r#"{"status":"running","backend":"soma","motors":"live motors on /dev/ttyAMA3","audio":"x","camera":"y"}"#;

fn state_json(ant_r: f64, ant_l: f64, torque: bool) -> String {
    let head = soma_client::gaze::pose_from_xyz_rpy([0.0, 0.0, 0.0, 0.0, 0.05, -0.12]);
    serde_json::json!({
        "joints": {"body_yaw": 0.1, "stewart": [0.0, 0.0, 0.0, 0.0, 0.0, 0.0], "antennas": [ant_r, ant_l], "t": 0.0},
        "head_pose": head,
        "current_ma": null,
        "torque": torque,
        "servo_limits": null,
        "audio_active": false,
        "motor_stream": {"held": false, "targets": {}},
    })
    .to_string()
}

fn calibration_json() -> String {
    serde_json::json!({
        "width": 4,
        "height": 2,
        "fx": 10.0,
        "fy": 10.0,
        "cx": 2.0,
        "cy": 1.0,
        "distortion": [0.0, 0.0, 0.0, 0.0, 0.0],
        "source": "mock"
    })
    .to_string()
}

fn run_host(
    args: &[&str],
    store: Option<&mut dyn BodyStore>,
    stdin_bytes: &[u8],
) -> (Result<()>, String) {
    let cli = HostCli::try_parse_from(args).unwrap();
    let mut text = String::new();
    let mut cursor = Cursor::new(stdin_bytes);
    let result = execute_with_store(
        cli,
        store,
        &mut cursor,
        &mut Out::new(&mut |part| {
            if let Part::Text { text: t } = part {
                text.push_str(&t);
            }
            Ok(())
        }),
    );
    (result, text)
}

#[derive(Default)]
struct FakeStore {
    deny_preflight: bool,
    fail_record: bool,
    preflights: usize,
    vision_calls: Vec<(String, u64, u64, String)>,
    touch_calls: Vec<(String, Option<String>)>,
    gaze_calls: Vec<Option<String>>,
}

impl BodyStore for FakeStore {
    fn preflight_write(&mut self) -> Result<()> {
        self.preflights += 1;
        if self.deny_preflight {
            bail!("Body WRITE denied on selected workspace");
        }
        Ok(())
    }

    fn capture_vision(
        &mut self,
        path: &Path,
        mime: &str,
        width: u64,
        height: u64,
        pose: &str,
        _note: Option<&str>,
    ) -> Result<String> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "temp frame must be 0600");
        }
        assert!(path.is_file(), "temp frame must exist during owner call");
        self.vision_calls
            .push((mime.to_owned(), width, height, pose.to_owned()));
        if self.fail_record {
            bail!("local owner connection lost after response");
        }
        Ok("captured body:deadbeef\n".to_owned())
    }

    fn capture_touch(&mut self, pose: &str, note: Option<&str>) -> Result<String> {
        self.touch_calls
            .push((pose.to_owned(), note.map(str::to_owned)));
        if self.fail_record {
            bail!("local owner connection lost");
        }
        Ok("captured body:cafebabe\n".to_owned())
    }

    fn record_gaze(&mut self, wire: &GazeRunWire, _note: Option<&str>) -> Result<String> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&wire.aimed_in.path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "staged gaze frame must be 0600");
        }
        self.gaze_calls.push(wire.stopped.clone());
        if self.fail_record {
            bail!("local owner connection lost after gaze");
        }
        Ok("gaze 0123456789abcdef0123456789abcdef  outcome=stopped\n".to_owned())
    }
}

#[test]
fn hardware_is_disabled_until_explicitly_configured_and_auto_is_rejected() {
    // Omitted --motion fails before any I/O.
    let (res, _) = run_host(&["erlkonig body", "pose"], None, b"");
    assert!(format!("{:#}", res.unwrap_err()).contains("disabled until configured"));

    // `--motion auto` is rejected at parse time (no Auto variant exists).
    assert!(HostCli::try_parse_from([
        "erlkonig body",
        "--motion",
        "auto",
        "--soma",
        "http://127.0.0.1:1",
        "pose",
    ])
    .is_err());

    // `--motion soma` without `--soma` fails before any I/O.
    let (res, _) = run_host(&["erlkonig body", "--motion", "soma", "pose"], None, b"");
    assert!(format!("{:#}", res.unwrap_err()).contains("explicit --soma"));

    // `--motion daemon` without `--daemon` fails before any I/O.
    let (res, _) = run_host(&["erlkonig body", "--motion", "daemon", "pose"], None, b"");
    assert!(format!("{:#}", res.unwrap_err()).contains("explicit --daemon"));

    // Frame-taking commands under `--motion daemon` require explicit `--soma`.
    let (res, _) = run_host(
        &[
            "erlkonig body",
            "--motion",
            "daemon",
            "--daemon",
            "http://127.0.0.1:1",
            "observe",
        ],
        None,
        b"",
    );
    assert!(format!("{:#}", res.unwrap_err()).contains("explicit --soma"));

    // Hardware-only command rejects owner workspace flags.
    let (res, _) = run_host(
        &[
            "erlkonig body",
            "--motion",
            "soma",
            "--soma",
            "http://127.0.0.1:1",
            "--workspace",
            "private",
            "pose",
        ],
        None,
        b"",
    );
    assert!(format!("{:#}", res.unwrap_err()).contains("owner storage flags"));
}

#[test]
fn failed_soma_wake_propagates_refusal_with_zero_daemon_calls_and_zero_retry() {
    let soma = fake_raw(|method, path, _| match (method, path) {
        ("POST", "/motion/wake") => (
            503,
            vec![],
            br#"{"error":"motor 11 refused wake (d13e75bd)"}"#.to_vec(),
        ),
        _ => (404, vec![], vec![]),
    });
    let daemon = fake_raw(|_, _, _| (200, vec![], b"{}".to_vec()));

    let (res, _) = run_host(
        &[
            "erlkonig body",
            "--motion",
            "soma",
            "--soma",
            &soma.base,
            "--daemon",
            &daemon.base,
            "wake",
        ],
        None,
        b"",
    );
    let err = format!("{:#}", res.unwrap_err());
    assert!(err.contains("motor 11 refused wake"), "{err}");
    assert_eq!(soma.posts().len(), 1, "must not retry wake");
    assert!(
        daemon.seen().is_empty(),
        "must make ZERO daemon calls: {:?}",
        daemon.seen()
    );
}

#[test]
fn pose_is_read_only_with_zero_camera_and_zero_daemon_calls() {
    let soma = fake_raw(|method, path, _| match (method, path) {
        ("GET", "/state") => (200, vec![], state_json(-0.31, 0.47, false).into_bytes()),
        ("GET", "/api/daemon/status") => (200, vec![], LIVE.as_bytes().to_vec()),
        ("GET", "/camera/frame") => panic!("pose must never call /camera/frame"),
        _ => (404, vec![], vec![]),
    });
    let daemon = fake_raw(|_, _, _| panic!("pose with --motion soma must never call daemon"));

    let (res, out) = run_host(
        &[
            "erlkonig body",
            "--motion",
            "soma",
            "--soma",
            &soma.base,
            "--daemon",
            &daemon.base,
            "pose",
        ],
        None,
        b"",
    );
    res.unwrap();
    assert!(out.contains("torque:      off"), "{out}");
    assert!(
        !soma.seen().iter().any(|s| s.path.contains("camera")),
        "{:?}",
        soma.seen()
    );
    assert!(daemon.seen().is_empty());
}

#[test]
fn redirect_307_never_forwards_to_second_controller() {
    let second = fake_raw(|_, _, _| (200, vec![], b"{}".to_vec()));
    let target_wake = format!("{}/motion/wake", second.base);
    let target_state = format!("{}/state", second.base);
    let soma = fake_raw(move |method, path, _| match (method, path) {
        ("POST", "/motion/wake") => (307, vec![("Location".into(), target_wake.clone())], vec![]),
        ("GET", "/state") => (307, vec![("Location".into(), target_state.clone())], vec![]),
        _ => (404, vec![], vec![]),
    });

    let (wake_res, _) = run_host(
        &["erlkonig body", "--motion", "soma", "--soma", &soma.base, "wake"],
        None,
        b"",
    );
    assert!(wake_res.is_err(), "307 redirect on POST wake must fail");

    let (pose_res, _) = run_host(
        &["erlkonig body", "--motion", "soma", "--soma", &soma.base, "pose"],
        None,
        b"",
    );
    assert!(pose_res.is_err(), "307 redirect on GET state must fail");
    assert!(
        second.seen().is_empty(),
        "second loopback mock must receive ZERO hits on 307 redirect: {:?}",
        second.seen()
    );
}

#[test]
fn unequal_antennas_preserve_exact_numeric_positions_across_observe_and_act_stdin() {
    let soma = fake_raw(|method, path, _| match (method, path) {
        ("GET", "/state") => (200, vec![], state_json(-0.31, 0.47, true).into_bytes()),
        ("GET", "/api/daemon/status") => (200, vec![], LIVE.as_bytes().to_vec()),
        ("POST", "/motion/goto") | ("POST", "/motion/target") => (200, vec![], b"{}".to_vec()),
        _ => (404, vec![], vec![]),
    });

    // Observe with --no-frame preserves state[7] = -0.31 (right), state[8] = +0.47 (left)
    // and labels them antenna_r_rad, antenna_l_rad matching Soma ID17/ID18 & Pollen.
    let (res, out) = run_host(
        &[
            "erlkonig body",
            "--motion",
            "soma",
            "--soma",
            &soma.base,
            "observe",
            "--no-frame",
        ],
        None,
        b"",
    );
    res.unwrap();
    let obs: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(obs["state_layout"][7], "antenna_r_rad");
    assert_eq!(obs["state_layout"][8], "antenna_l_rad");
    assert!((obs["state"][7].as_f64().unwrap() - (-0.31)).abs() < 1e-6);
    assert!((obs["state"][8].as_f64().unwrap() - 0.47).abs() < 1e-6);
    assert!(obs["frame"].is_null());

    // Act with @- stdin chunk sends antennas in exact [-0.31, 0.47] order.
    let chunk = br#"[[0.0,0.0,0.0,0.0,0.05,-0.12,0.1,-0.31,0.47]]"#;
    let (res, _) = run_host(
        &[
            "erlkonig body",
            "--motion",
            "soma",
            "--soma",
            &soma.base,
            "act",
            "@-",
            "--dt",
            "0.0",
        ],
        None,
        chunk,
    );
    res.unwrap();
    let posts = soma.posts();
    assert_eq!(posts.len(), 1, "{posts:?}");
    let body: serde_json::Value = serde_json::from_str(&posts[0].body).unwrap();
    let ants = body["target"]["antennas"].as_array().unwrap();
    assert!((ants[0].as_f64().unwrap() - (-0.31)).abs() < 1e-6);
    assert!((ants[1].as_f64().unwrap() - 0.47).abs() < 1e-6);
}

#[test]
fn observe_writes_private_0600_frame() {
    let img = jpeg();
    let soma = fake_raw(move |method, path, _| match (method, path) {
        ("GET", "/state") => (200, vec![], state_json(0.0, 0.0, true).into_bytes()),
        ("GET", "/api/daemon/status") => (200, vec![], LIVE.as_bytes().to_vec()),
        ("GET", "/camera/frame") => (
            200,
            vec![
                ("content-type".into(), "image/jpeg".into()),
                (
                    "x-soma-camera-frame".into(),
                    "1,10,1765600000000000000,9000000000".into(),
                ),
                ("x-soma-served-mono-ns".into(), "9020000000".into()),
                ("x-soma-capture-bound".into(), "lower-bound".into()),
            ],
            img.clone(),
        ),
        _ => (404, vec![], vec![]),
    });
    let dir = tempfile::tempdir().unwrap();
    let frame_path = dir.path().join("private.jpg");
    let (res, _) = run_host(
        &[
            "erlkonig body",
            "--motion",
            "soma",
            "--soma",
            &soma.base,
            "observe",
            "--frame",
            frame_path.to_str().unwrap(),
        ],
        None,
        b"",
    );
    res.unwrap();
    assert!(frame_path.is_file());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&frame_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    // Explicit --frame refuses to overwrite an existing file (create_new).
    std::fs::write(&frame_path, b"sentinel").unwrap();
    let (res_dup, _) = run_host(
        &[
            "erlkonig body",
            "--motion",
            "soma",
            "--soma",
            &soma.base,
            "observe",
            "--frame",
            frame_path.to_str().unwrap(),
        ],
        None,
        b"",
    );
    assert!(res_dup.is_err(), "existing --frame path must be refused");
    assert_eq!(std::fs::read(&frame_path).unwrap(), b"sentinel");

    // Default observe frame uses a unique private 0600 temp file (never predictable body_observe.jpg).
    let (res_a, out_a) = run_host(
        &["erlkonig body", "--motion", "soma", "--soma", &soma.base, "observe"],
        None,
        b"",
    );
    res_a.unwrap();
    let (res_b, out_b) = run_host(
        &["erlkonig body", "--motion", "soma", "--soma", &soma.base, "observe"],
        None,
        b"",
    );
    res_b.unwrap();
    let path_a = PathBuf::from(
        serde_json::from_str::<serde_json::Value>(&out_a).unwrap()["frame"]
            .as_str()
            .unwrap(),
    );
    let path_b = PathBuf::from(
        serde_json::from_str::<serde_json::Value>(&out_b).unwrap()["frame"]
            .as_str()
            .unwrap(),
    );
    assert_ne!(path_a, path_b);
    assert!(!path_a.ends_with("body_observe.jpg"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path_a).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    let _ = std::fs::remove_file(&path_a);
    let _ = std::fs::remove_file(&path_b);
}

#[test]
fn env_lookup_stays_isolated_and_rejects_reachy_motion_auto() {
    let bare = HostCli::try_parse_from(["erlkonig body", "pose"]).unwrap();
    let isolated = bare.with_env(|_| None).unwrap();
    assert!(isolated.motion.is_none());
    assert!(isolated.soma.is_none());
    assert!(isolated.daemon.is_none());

    let auto_env = HostCli::try_parse_from(["erlkonig body", "pose"])
        .unwrap()
        .with_env(|k| (k == "REACHY_MOTION").then(|| "auto".to_owned()));
    assert!(
        format!("{:#}", auto_env.unwrap_err()).contains("never \"auto\""),
        "REACHY_MOTION=auto must be rejected"
    );
}

#[test]
fn feel_respond_loop_checks_cancellation_before_wiggle() {
    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let polls_srv = Arc::clone(&polls);
    let daemon = fake_raw(move |method, path, _| match (method, path) {
        ("GET", "/api/state/full") => {
            let n = polls_srv.fetch_add(1, Ordering::SeqCst);
            let pitch = if n % 2 == 0 { 0.0 } else { 0.15 };
            if n >= 1 {
                // Simulate Ctrl-C arriving mid-window before feel returns.
                stop_srv.store(true, Ordering::SeqCst);
            }
            let s = serde_json::json!({
                "head_pose": {"x": 0.0, "y": 0.0, "z": 0.0, "roll": 0.0, "pitch": pitch, "yaw": 0.0},
                "body_yaw": 0.0,
                "antennas_position": [0.0, 0.0],
                "torque_enabled": true
            });
            (200, vec![], s.to_string().into_bytes())
        }
        ("GET", "/api/state/doa") => (200, vec![], br#"{"angle":1.2,"speech_detected":false}"#.to_vec()),
        ("POST", "/api/move/goto") => panic!("cancelled feel --loop must NOT send a wiggle POST"),
        _ => (404, vec![], vec![]),
    });

    let cli = HostCli::try_parse_from([
        "erlkonig body",
        "--motion",
        "daemon",
        "--daemon",
        &daemon.base,
        "feel",
        "--secs",
        "5.0",
        "--loop",
        "--respond",
    ])
    .unwrap();
    let mut cursor = Cursor::new(b"");
    execute_with_store_and_stop(
        cli,
        None,
        &mut cursor,
        Some(Arc::clone(&stop)),
        &mut Out::new(&mut |_| Ok(())),
    )
    .unwrap();
    assert!(daemon.posts().is_empty());
}

#[test]
fn feel_respond_propagates_failed_wiggle_and_stops_loop() {
    let polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let polls_srv = Arc::clone(&polls);
    let daemon = fake_raw(move |method, path, _| match (method, path) {
        ("GET", "/api/state/full") => {
            // Vary pitch across polls so touch detection triggers immediately.
            let n = polls_srv.fetch_add(1, Ordering::SeqCst);
            let pitch = if n % 2 == 0 { 0.0 } else { 0.15 };
            let s = serde_json::json!({
                "head_pose": {"x": 0.0, "y": 0.0, "z": 0.0, "roll": 0.0, "pitch": pitch, "yaw": 0.0},
                "body_yaw": 0.0,
                "antennas_position": [0.0, 0.0],
                "torque_enabled": true
            });
            (200, vec![], s.to_string().into_bytes())
        }
        ("GET", "/api/state/doa") => (200, vec![], br#"{"angle":1.2,"speech_detected":false}"#.to_vec()),
        ("POST", "/api/move/goto") => (500, vec![], br#"{"error":"wiggle refused"}"#.to_vec()),
        _ => (404, vec![], vec![]),
    });

    let cli = HostCli::try_parse_from([
        "erlkonig body",
        "--motion",
        "daemon",
        "--daemon",
        &daemon.base,
        "feel",
        "--secs",
        "0.2",
        "--loop",
        "--respond",
    ])
    .unwrap();
    let mut cursor = Cursor::new(b"");
    let res = execute_with_store_and_stop(
        cli,
        None,
        &mut cursor,
        Some(Arc::new(AtomicBool::new(false))),
        &mut Out::new(&mut |_| Ok(())),
    );
    let err = format!("{:#}", res.unwrap_err());
    assert!(err.contains("respond to touch with wiggle"), "{err}");
    assert_eq!(
        daemon.posts().len(),
        1,
        "failed wiggle must stop immediately and never loop"
    );
}

#[test]
fn denied_write_preflight_makes_zero_hardware_requests_for_look_feel_keep_and_gaze() {
    let soma = fake_raw(|_, _, _| panic!("denied WRITE preflight must make ZERO Soma calls"));
    let daemon = fake_raw(|_, _, _| panic!("denied WRITE preflight must make ZERO daemon calls"));

    // look
    let mut store = FakeStore {
        deny_preflight: true,
        ..Default::default()
    };
    let (res, _) = run_host(
        &["erlkonig body", "--motion", "soma", "--soma", &soma.base, "look"],
        Some(&mut store),
        b"",
    );
    assert!(res.is_err());
    assert_eq!(store.preflights, 1);
    assert!(soma.seen().is_empty());

    // feel --keep
    let mut store = FakeStore {
        deny_preflight: true,
        ..Default::default()
    };
    let (res, _) = run_host(
        &[
            "erlkonig body",
            "--motion",
            "daemon",
            "--daemon",
            &daemon.base,
            "feel",
            "--secs",
            "0.1",
            "--keep",
        ],
        Some(&mut store),
        b"",
    );
    assert!(res.is_err());
    assert_eq!(store.preflights, 1);
    assert!(daemon.seen().is_empty());

    // gaze
    let mut store = FakeStore {
        deny_preflight: true,
        ..Default::default()
    };
    let (res, _) = run_host(
        &[
            "erlkonig body",
            "--motion",
            "soma",
            "--soma",
            &soma.base,
            "gaze",
            "2.0",
            "1.0",
        ],
        Some(&mut store),
        b"",
    );
    assert!(res.is_err());
    assert_eq!(store.preflights, 1);
    assert!(soma.seen().is_empty());
}

#[test]
fn gaze_stopped_run_records_id_then_exits_nonzero_and_lost_response_never_replays_motion() {
    let img = jpeg();
    let cal = calibration_json();
    let soma = fake_raw(move |method, path, _| match (method, path) {
        ("GET", "/camera/calibration") => (200, vec![], cal.as_bytes().to_vec()),
        ("GET", "/camera/frame") => (
            200,
            vec![
                ("content-type".into(), "image/jpeg".into()),
                (
                    "x-soma-camera-frame".into(),
                    "1,10,1765600000000000000,9000000000".into(),
                ),
                ("x-soma-served-mono-ns".into(), "9020000000".into()),
                ("x-soma-capture-bound".into(), "lower-bound".into()),
            ],
            img.clone(),
        ),
        ("GET", "/state") => (200, vec![], state_json(0.0, 0.0, true).into_bytes()),
        ("GET", "/api/daemon/status") => (200, vec![], LIVE.as_bytes().to_vec()),
        ("POST", "/motion/goto") => (503, vec![], br#"{"error":"motor fault"}"#.to_vec()),
        _ => (404, vec![], vec![]),
    });

    // 1. Stopped gaze run records its ID, prints it, then exits non-zero.
    let mut store = FakeStore::default();
    let (res, out) = run_host(
        &[
            "erlkonig body",
            "--motion",
            "soma",
            "--soma",
            &soma.base,
            "gaze",
            "3.0",
            "1.0",
        ],
        Some(&mut store),
        b"",
    );
    assert!(res.is_err(), "stopped gaze must exit non-zero");
    assert!(
        out.contains("0123456789abcdef0123456789abcdef"),
        "must print recorded gaze ID before failing: out={out:?} err={res:?}"
    );
    assert_eq!(store.preflights, 1);
    assert_eq!(store.gaze_calls.len(), 1);
    assert!(store.gaze_calls[0].is_some());
    let posts_after_first = soma.posts().len();
    assert_eq!(posts_after_first, 1);

    // 2. Lost owner response on record_gaze fails cleanly with ZERO motion replay.
    let mut store_lost = FakeStore {
        fail_record: true,
        ..Default::default()
    };
    let (res, _) = run_host(
        &[
            "erlkonig body",
            "--motion",
            "soma",
            "--soma",
            &soma.base,
            "gaze",
            "3.0",
            "1.0",
        ],
        Some(&mut store_lost),
        b"",
    );
    assert!(format!("{:#}", res.unwrap_err()).contains("connection lost"));
    assert_eq!(
        soma.posts().len(),
        posts_after_first + 1,
        "lost owner response must NEVER replay motion"
    );
}
