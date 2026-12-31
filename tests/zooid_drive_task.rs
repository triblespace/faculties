//! `zooid drive-task`, the local executor that launches a zooid into
//! `drive run --mind mini`, run as the real `zooid` binary against a fake
//! `drive` script. Nothing here starts Drive, a model or a provider.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use faculties::orient::WakeTint;
use faculties::relations::{ProfileInput, Relations};
use faculties::spawn::operations::{describe_end, ended_clean};
use faculties::spawn::{
    Exit, LaunchConfig, Launcher, Provider, Renderer, RunRequest, SettleRequest, Spawn, UnitSpec,
    WaiterSpec,
};
use faculties::storage::{initialize_signer, Storage};
use triblespace::prelude::Id;

const SPAWN: &str = env!("CARGO_BIN_EXE_zooid");
const DESCRIPTOR: &str = "blake3:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const MODEL_DESCRIPTOR: &str =
    "blake3:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

/// A fake `drive`: leaves its arguments one per line (`args`) and
/// NUL-terminated, byte for byte (`argv0`), the `TRIBLESPACE_*` environment
/// it inherited (`env`) and a copy of the brief file it was named, if any, in
/// `$FAKE_OUT`, then does what `$FAKE_MODE` says. `live` is a living loop that tears down on SIGINT, as Drive does.
const FAKE_DRIVE: &str = r#"#!/bin/sh
out="$FAKE_OUT"
: > "$out/args"
for word in "$@"; do printf '%s\n' "$word" >> "$out/args"; done
printf '%s\0' "$@" > "$out/argv0"
env | grep '^TRIBLESPACE_' | LC_ALL=C sort > "$out/env"
brief=""
while [ $# -gt 0 ]; do
  case "$1" in
    --brief-file) brief="$2"; shift ;;
  esac
  shift
done
rm -f "$out/brief-seen"
[ -n "$brief" ] && cp "$brief" "$out/brief-seen"
case "$FAKE_MODE" in
  fail) exit 3 ;;
  silent) exit 0 ;;
  live) trap 'echo torn-down > "$out/teardown"; exit 0' INT; sleep 60 & wait ;;
  cgroup)
    own=$(sed -n 's/^0:://p' /proc/self/cgroup)
    echo "$own" > "$out/own"
    cat "/sys/fs/cgroup${own%/supervisor}/cgroup.subtree_control" > "$out/subtree_control"
    exit 0 ;;
esac
"#;

/// A directory whose path has a space in it, with a fake drive, a binding,
/// a brief and an output directory.
struct Setup {
    _directory: tempfile::TempDir,
    root: PathBuf,
    drive: PathBuf,
    binding: PathBuf,
    brief: PathBuf,
    out: PathBuf,
    pile: PathBuf,
    key: PathBuf,
}

/// Bytes a brief carries through untouched: multi-byte characters, a tab,
/// a carriage return, trailing spaces and no final newline.
const BRIEF: &[u8] = "# Who you are\n\nGrüße, ✓ tab\there\r\nlast line   ".as_bytes();

fn binding_json(drive: &Path, home: &Path, max_brief: usize) -> String {
    serde_json::json!({
        "drive": drive,
        "tenant": "fake-tenant",
        "home": home.join("session.pile"),
        "home-key": home.join("session.key"),
        "model": "/fake/models/model.pile",
        "model-root": "FAKEROOT",
        "model-collection": MODEL_DESCRIPTOR,
        "context-window": 4096,
        "max-brief-bytes": max_brief,
        "telemetry": "off",
        "provider": {"playground": {"path": "/fake/playground", "backend": "fake-backend",
                     "backend-args": ["two words"]}}
    })
    .to_string()
}

fn executable(path: &Path, text: &str) {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn setup() -> Setup {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("a dir");
    for dir in ["bin", "drive home", "state dir", "out", "piles"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
    }
    let drive = root.join("bin").join("fake drive");
    executable(&drive, FAKE_DRIVE);
    let binding = root.join("fake binding.json");
    std::fs::write(
        &binding,
        binding_json(&drive, &root.join("drive home"), 4096),
    )
    .unwrap();
    let brief = root.join("state dir").join("z.brief");
    std::fs::write(&brief, BRIEF).unwrap();
    Setup {
        out: root.join("out"),
        pile: root.join("piles").join("colony pile.pile"),
        key: root.join("piles").join("colony.key"),
        drive,
        binding,
        brief,
        root,
        _directory: directory,
    }
}

fn route(role: &str) -> (String, String) {
    let variable = format!(
        "TRIBLESPACE_COLLECTION_{}",
        role.to_uppercase().replace('-', "_")
    );
    (variable, DESCRIPTOR.to_owned())
}

/// The adapter's arguments, as spawn's template substitutes them.
fn adapter_args(setup: &Setup, resume: &str) -> Vec<String> {
    vec![
        "drive-task".to_owned(),
        "--binding".to_owned(),
        setup.binding.display().to_string(),
        "--brief".to_owned(),
        setup.brief.display().to_string(),
        "--spawner".to_owned(),
        "tutor".to_owned(),
        "--name".to_owned(),
        "zooid-name".to_owned(),
        format!("--resume={resume}"),
    ]
}

/// Run `zooid drive-task` as a unit script would: a scrubbed environment,
/// the routes and the run's pile and key exported.
fn adapter(setup: &Setup, routes: &[(String, String)], resume: &str, mode: &str) -> Output {
    Command::new(SPAWN)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("PILE", &setup.pile)
        .env("TRIBLESPACE_KEY", &setup.key)
        .env("FAKE_OUT", &setup.out)
        .env("FAKE_MODE", mode)
        .envs(routes.iter().map(|(name, value)| (name, value)))
        .args(adapter_args(setup, resume))
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn drive_ran(setup: &Setup) -> bool {
    setup.out.join("args").exists()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn the_adapter_execs_drive_run_with_the_whole_argv_fresh_and_resumed() {
    let setup = setup();
    let routes = [route("archive"), route("compass"), route("message")];
    let output = adapter(&setup, &routes, "", "silent");
    assert!(output.status.success(), "{}", stderr(&output));
    let args = std::fs::read_to_string(setup.out.join("args")).unwrap();
    let home = setup.root.join("drive home");
    let path = |path: &Path| path.display().to_string();
    let collection = |role: &str| format!("{role}={DESCRIPTOR}");
    let fresh = [
        "run".to_owned(),
        "--mind".to_owned(),
        "mini".to_owned(),
        "--native-persona".to_owned(),
        "zooid-name".to_owned(),
        "--native-faculties-pile".to_owned(),
        path(&setup.pile),
        "--native-faculties-key".to_owned(),
        path(&setup.key),
        "--native-collection".to_owned(),
        collection("archive"),
        "--native-collection".to_owned(),
        collection("compass"),
        "--native-collection".to_owned(),
        collection("message"),
        "--native-archive".to_owned(),
        DESCRIPTOR.to_owned(),
        "--brief-file".to_owned(),
        path(&setup.brief),
        "--brief-from".to_owned(),
        "tutor".to_owned(),
        "--home".to_owned(),
        path(&home.join("session.pile")),
        "--home-key".to_owned(),
        path(&home.join("session.key")),
        "--tenant".to_owned(),
        "fake-tenant".to_owned(),
        "--model".to_owned(),
        "/fake/models/model.pile".to_owned(),
        "--model-root".to_owned(),
        "FAKEROOT".to_owned(),
        "--model-collection".to_owned(),
        MODEL_DESCRIPTOR.to_owned(),
        "--context-window".to_owned(),
        "4096".to_owned(),
        "--no-telemetry".to_owned(),
        "--playground".to_owned(),
        "/fake/playground".to_owned(),
        "--backend".to_owned(),
        "fake-backend".to_owned(),
        "--backend-arg".to_owned(),
        "two words".to_owned(),
    ];
    assert_eq!(args.lines().collect::<Vec<_>>(), fresh);
    // The brief Drive reads is the bytes spawn wrote.
    assert_eq!(std::fs::read(setup.out.join("brief-seen")).unwrap(), BRIEF);
    let log = stderr(&output);
    assert!(log.contains("brief 50 bytes from tutor; fresh"), "{log}");
    assert!(log.contains("zooid drive-task: exec "), "{log}");

    // Resumed: the same line plus where her history ends, and the same
    // brief file, which Drive uses for the tint and does not deliver again.
    let node = "0123456789abcdef0123456789abcdef";
    let output = adapter(&setup, &routes, node, "silent");
    assert!(output.status.success(), "{}", stderr(&output));
    let args = std::fs::read_to_string(setup.out.join("args")).unwrap();
    let at = fresh.iter().position(|arg| arg == "--brief-file").unwrap();
    let mut resumed = fresh.to_vec();
    resumed.splice(at..at, ["--native-resume".to_owned(), node.to_owned()]);
    assert_eq!(args.lines().collect::<Vec<_>>(), resumed);
    assert!(stderr(&output).contains(&format!("resuming at {node}")));
}

#[test]
fn an_explicit_memory_allowance_is_forwarded_independently_of_the_window() {
    let setup = setup();
    let routes = [route("archive")];
    let mut binding: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&setup.binding).unwrap()).unwrap();
    binding["context-window"] = 1_048_576.into();
    for chars in [1_800_000, 0] {
        binding["memory-chars"] = chars.into();
        std::fs::write(&setup.binding, binding.to_string()).unwrap();

        let output = adapter(&setup, &routes, "", "silent");
        assert!(output.status.success(), "{}", stderr(&output));
        let args = std::fs::read_to_string(setup.out.join("args")).unwrap();
        let args: Vec<_> = args.lines().collect();
        assert_eq!(
            args.windows(2)
                .filter(|pair| pair[0] == "--context-window")
                .collect::<Vec<_>>(),
            [["--context-window", "1048576"]]
        );
        assert_eq!(
            args.windows(2)
                .filter(|pair| pair[0] == "--memory-chars")
                .collect::<Vec<_>>(),
            [["--memory-chars", chars.to_string().as_str()]]
        );
    }
}

#[test]
fn drive_exit_codes_pass_through() {
    let setup = setup();
    let routes = [route("archive")];
    let failed = adapter(&setup, &routes, "", "fail");
    assert_eq!(failed.status.code(), Some(3), "{}", stderr(&failed));
    let silent = adapter(&setup, &routes, "", "silent");
    assert_eq!(silent.status.code(), Some(0), "{}", stderr(&silent));
}

/// Each refusal exits nonzero before Drive starts, and says why.
fn refused(setup: &Setup, output: &Output, why: &str) {
    assert!(!output.status.success(), "accepted; wanted: {why}");
    assert!(!drive_ran(setup), "drive ran; wanted: {why}");
    let log = stderr(output);
    assert!(log.contains(why), "{log}");
}

#[test]
fn route_refusals_happen_before_drive_starts() {
    let setup = setup();
    let unknown = [
        route("archive"),
        (
            "TRIBLESPACE_COLLECTION_NOT_A_FACULTY".to_owned(),
            DESCRIPTOR.to_owned(),
        ),
    ];
    let output = adapter(&setup, &unknown, "", "silent");
    refused(&setup, &output, "TRIBLESPACE_COLLECTION_NOT_A_FACULTY");
    let output = adapter(&setup, &[route("compass")], "", "silent");
    refused(&setup, &output, "--native-archive");
}

#[test]
fn a_missing_binding_or_binding_key_refuses() {
    let setup = setup();
    let routes = [route("archive")];
    let full: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&setup.binding).unwrap()).unwrap();
    let mut partial = full.clone();
    partial.as_object_mut().unwrap().remove("tenant");
    std::fs::write(&setup.binding, partial.to_string()).unwrap();
    let output = adapter(&setup, &routes, "", "silent");
    refused(&setup, &output, "missing field `tenant`");
    // A finite task's keys are gone, not kept alongside.
    let mut extra = full;
    extra["turns"] = 5.into();
    std::fs::write(&setup.binding, extra.to_string()).unwrap();
    let output = adapter(&setup, &routes, "", "silent");
    refused(&setup, &output, "unknown field `turns`");
    std::fs::remove_file(&setup.binding).unwrap();
    let output = adapter(&setup, &routes, "", "silent");
    refused(&setup, &output, "read the Drive binding");
}

#[test]
fn an_oversized_or_empty_brief_a_bad_resume_or_no_key_refuses() {
    let setup = setup();
    let routes = [route("archive")];
    let home = setup.root.join("drive home");
    std::fs::write(
        &setup.binding,
        binding_json(&setup.drive, &home, BRIEF.len() - 1),
    )
    .unwrap();
    let output = adapter(&setup, &routes, "", "silent");
    refused(&setup, &output, "nothing is truncated");
    assert_eq!(std::fs::read(&setup.brief).unwrap(), BRIEF);
    std::fs::write(
        &setup.binding,
        binding_json(&setup.drive, &home, BRIEF.len()),
    )
    .unwrap();

    std::fs::write(&setup.brief, b"").unwrap();
    let output = adapter(&setup, &routes, "", "silent");
    refused(&setup, &output, "the brief is empty");
    std::fs::write(&setup.brief, BRIEF).unwrap();

    let output = adapter(&setup, &routes, "0123", "silent");
    refused(&setup, &output, "32-hex");

    let output = Command::new(SPAWN)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("PILE", &setup.pile)
        .envs(routes.iter().map(|(name, value)| (name, value)))
        .args(adapter_args(&setup, ""))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    refused(&setup, &output, "TRIBLESPACE_KEY");
}

#[derive(Default)]
struct FakeLauncher {
    started: Mutex<Vec<UnitSpec>>,
    waiters: Mutex<Vec<WaiterSpec>>,
    /// Its units are gone, as after a life has ended.
    stopped: std::sync::atomic::AtomicBool,
}

impl Launcher for FakeLauncher {
    fn start(&self, unit: &UnitSpec) -> Result<()> {
        self.started.lock().unwrap().push(unit.clone());
        Ok(())
    }
    fn start_waiter(&self, waiter: &WaiterSpec) -> Result<()> {
        self.waiters.lock().unwrap().push(waiter.clone());
        Ok(())
    }
    fn state(&self, _unit: &str) -> Result<String> {
        Ok(if self.stopped.load(std::sync::atomic::Ordering::SeqCst) {
            "inactive"
        } else {
            "active"
        }
        .to_owned())
    }
    fn stop(&self, _unit: &str) -> Result<()> {
        self.stopped
            .store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
}

struct StubRenderer;

impl Renderer for StubRenderer {
    fn tint(&self, _storage: &Storage, about: &str) -> Result<WakeTint> {
        Ok(WakeTint {
            about: about.to_owned(),
            scores: None,
            ..Default::default()
        })
    }
    fn wake(
        &self,
        _storage: &Storage,
        _tint: Option<&WakeTint>,
        _memory_chars: usize,
        _preferred_author: Option<Id>,
    ) -> Result<String> {
        Ok("STUB-WAKE".to_owned())
    }
}

/// Through spawn itself: a run whose executor template names the adapter.
/// A fresh pile with no route overrides pins no routes, so the run has no
/// archive route for Drive's --native-archive: the adapter refuses before
/// Drive starts, and spawn settles the run as a failure, by its exit, with no message.
#[test]
fn spawn_settles_an_adapter_refusal_as_a_failed_run_without_a_message() {
    let setup = setup();
    let directory = tempfile::tempdir().unwrap();
    let base = directory.path();
    let pile = base.join("spawn.pile");
    let key = base.join("spawn.key");
    std::fs::File::create(&pile).unwrap();
    initialize_signer(&pile, Some(&key)).unwrap();
    let storage = Storage::new(pile, Some(key));
    std::fs::write(base.join("colony.env"), "export TRIBLESPACE_PEERS=none\n").unwrap();
    std::fs::create_dir(base.join("lane")).unwrap();
    std::fs::create_dir(base.join("bin")).unwrap();
    executable(&base.join("bin").join("faculties"), "#!/bin/sh\n");
    // The template is whitespace-separated, so its binding path has none.
    let binding = base.join("binding.json");
    std::fs::copy(&setup.binding, &binding).unwrap();
    let template = format!(
        "{SPAWN} drive-task --binding {} --brief {{brief}} --spawner {{spawner}} --name {{name}} \
         --resume={{resume}}",
        binding.display()
    );
    let launch = LaunchConfig {
        state_dir: base.join("state"),
        claude: PathBuf::from("/fake/claude"),
        model: "fake-model".to_owned(),
        codex: PathBuf::from("/fake/codex"),
        codex_model: None,
        codex_context_window: None,
        codex_auth: Vec::new(),
        vibe: PathBuf::from("/fake/vibe"),
        mistral_model: "fake-mistral".to_owned(),
        mistral_key_secret: "00000000000000000000000000000000".to_owned(),
        mistral_max_price: 1.0,
        agy: PathBuf::from("/fake/agy"),
        agy_model: None,
        agy_token: None,
        agy_window: faculties::spawn::agy::DEFAULT_WINDOW,
        claude_context_percent: faculties::spawn::claude_feed::DEFAULT_CONTEXT_PERCENT,
        claude_quota_account: None,
        real_home: base.to_path_buf(),
        secrets: "secrets".to_owned(),
        colony_env: Some(base.join("colony.env")),
        path: format!("/usr/bin:/bin:{}", base.join("bin").display()),
        own_build: None,
        memory_max: "1G".to_owned(),
        spawn: "zooid".to_owned(),
        spawn_args: Vec::new(),
        parent_owned: false,
        faculties: PathBuf::from("faculties"),
        local: Some(template.split_whitespace().map(str::to_owned).collect()),
        local_max_runtime: Some(600),
        local_memory_max: None,
        codex_models: None,
        claude_projects: None,
        hosted_mcp: None,
    };
    let launcher = Arc::new(FakeLauncher::default());
    let spawn = Spawn::new(storage.clone(), launch)
        .with_launcher(launcher.clone())
        .with_renderer(Arc::new(StubRenderer));
    Relations::with_storage(storage.clone())
        .add(
            ProfileInput {
                label: "agent-parent".to_owned(),
                affinities: vec!["zooid".to_owned()],
                ..Default::default()
            },
            None,
            &[],
        )
        .unwrap();
    let launched = spawn
        .run(&RunRequest {
            brief: "Report the doing goals.".to_owned(),
            workdir: base.join("lane"),
            effort: "high".to_owned(),
            spawner: "agent-parent".to_owned(),
            provider: Provider::Local,
            cover: Default::default(),
            zooid: Default::default(),
        })
        .unwrap();
    let started = launcher.started.lock().unwrap()[0].clone();
    assert_eq!(started.runtime_max, Some(600));
    assert!(started.interrupt);
    let output = Command::new("/bin/bash")
        .arg(launched.report.with_extension("sh"))
        .current_dir(base.join("lane"))
        .env_clear()
        .env("HOME", base)
        .env("FAKE_OUT", &setup.out)
        .env("FAKE_MODE", "silent")
        .output()
        .unwrap();
    let log = stderr(&output);
    assert!(!output.status.success(), "{log}");
    assert!(!drive_ran(&setup), "{log}");
    assert!(log.contains("TRIBLESPACE_COLLECTION_ARCHIVE"), "{log}");
    assert!(log.contains("--native-archive"), "{log}");
    let code = output.status.code().unwrap().to_string();
    spawn
        .settle(&SettleRequest {
            name: launched.name.clone(),
            run: launched.run,
            exit: Exit::from_systemd("exited", &code, "exit-code"),
            report: Some(launched.report.clone()),
            usage: None,
        })
        .unwrap();
    let run = spawn.show(&launched.name).unwrap().runs.remove(0);
    assert!(!ended_clean(&run, true), "{}", describe_end(&run));
    assert!(run.report_text.is_none());
}

/// A living zooid through real systemd, stopped as spawn stops a local
/// unit: its runtime limit interrupts the main process (SIGINT, mixed kill
/// mode), the fake Drive tears down and exits 0, and that is a clean end
/// noted as the limit. Skipped where no systemd user manager answers.
#[test]
fn a_living_drive_is_interrupted_by_the_runtime_limit_and_tears_down_cleanly() {
    let reachable = Command::new("systemctl")
        .args(["--user", "show-environment"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if !reachable {
        eprintln!("skipped: no systemd user manager here");
        return;
    }
    let setup = setup();
    let ended = setup.out.join("ended");
    let unit = format!(
        "spawn-drive-task-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    // systemd expands $VARIABLE in Exec lines itself, so the stop-post step
    // is a script that reads the variables systemd gives it.
    // Spawn's stop-post line names an unquoted, unit-safe path (spawn's
    // state files are checked for that), so this one has no space.
    let stop_post = setup.root.parent().unwrap().join("stop-post.sh");
    executable(
        &stop_post,
        &format!(
            "#!/bin/sh\necho \"$EXIT_CODE $EXIT_STATUS $SERVICE_RESULT\" > {}\n",
            faculties::spawn::shell_word(&ended.display().to_string())
        ),
    );
    let spec = UnitSpec {
        unit: unit.clone(),
        workdir: setup.root.clone(),
        script: stop_post.clone(),
        log: setup.out.join("log"),
        memory_max: "1G".to_owned(),
        runtime_max: Some(3),
        interrupt: true,
    };
    // spawn's own unit properties (its stop-post step runs this test's
    // script), with this test's main command.
    let properties: Vec<String> = spec
        .systemd_run_args()
        .into_iter()
        .take_while(|arg| arg != "--")
        .collect();
    let mut command = Command::new("systemd-run");
    command.args(&properties);
    // The user manager hands its own environment to the unit, routes
    // included: start from an empty one, as spawn's unit script unsets them.
    command.args(["--", "/usr/bin/env", "-i"]);
    for (name, value) in [
        ("PATH".to_owned(), "/usr/bin:/bin".to_owned()),
        ("PILE".to_owned(), setup.pile.display().to_string()),
        (
            "TRIBLESPACE_KEY".to_owned(),
            setup.key.display().to_string(),
        ),
        ("FAKE_OUT".to_owned(), setup.out.display().to_string()),
        ("FAKE_MODE".to_owned(), "live".to_owned()),
        route("archive"),
    ] {
        command.arg(format!("{name}={value}"));
    }
    command.arg(SPAWN).args(adapter_args(&setup, ""));
    assert!(command.status().unwrap().success());
    let deadline = Instant::now() + Duration::from_secs(60);
    while !ended.exists() {
        assert!(Instant::now() < deadline, "{unit} never ended");
        std::thread::sleep(Duration::from_millis(200));
    }
    std::thread::sleep(Duration::from_millis(200));
    let words = std::fs::read_to_string(&ended).unwrap();
    let words: Vec<&str> = words.split_whitespace().collect();
    let exit = Exit::from_systemd(words[0], words[1], words.get(2).copied().unwrap_or(""));
    assert_eq!(exit.result.as_deref(), Some("timeout"), "{words:?}");
    assert_eq!(exit.code, Some(0), "{words:?}");
    assert!(exit.clean(true), "{words:?}");
    assert!(!exit.clean(false));
    assert_eq!(
        std::fs::read_to_string(setup.out.join("teardown")).unwrap(),
        "torn-down\n"
    );
}

/// A binding whose playground backend-args name the tenant and the cgroup.
fn delegating(setup: &Setup) {
    let mut binding: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&setup.binding).unwrap()).unwrap();
    binding["tenant"] = "zooid-a".into();
    binding["provider"]["playground"]["backend-args"] = serde_json::json!([
        "--bubblewrap-tenant",
        "{tenant}",
        "--bubblewrap-cgroup-parent",
        "{cgroup}"
    ]);
    std::fs::write(&setup.binding, binding.to_string()).unwrap();
}

#[test]
fn a_cgroup_placeholder_refuses_outside_a_delegated_unit_before_drive_starts() {
    let setup = setup();
    delegating(&setup);
    let output = adapter(&setup, &[route("archive")], "", "silent");
    refused(&setup, &output, "supervisor subgroup");
}

#[test]
fn preflight_forwards_the_binding_without_requiring_cgroup_delegation() {
    let setup = setup();
    delegating(&setup);
    let output = Command::new(SPAWN)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("PILE", &setup.pile)
        .env("TRIBLESPACE_KEY", &setup.key)
        .env("FAKE_OUT", &setup.out)
        .env("FAKE_MODE", "silent")
        .envs([route("archive")])
        .args(adapter_args(&setup, ""))
        .arg("--preflight")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    let args = argv0(&setup.out);
    assert_eq!(args.iter().filter(|arg| *arg == "--preflight").count(), 1);
    assert!(args
        .windows(2)
        .any(|words| words == ["--backend-arg", "{cgroup}"]));
    assert!(args
        .windows(2)
        .any(|words| words == ["--backend-arg", "zooid-a"]));
    assert_eq!(std::fs::read(setup.out.join("brief-seen")).unwrap(), BRIEF);
    assert!(!setup.pile.exists());
    assert!(!setup.key.exists());
}

/// The delegation through real systemd: spawn's local unit properties
/// delegate cpu, memory and pids with a `supervisor` subgroup, and the
/// adapter, inside it, enables the controllers for the unit's children and
/// passes the unit's cgroup and the binding's tenant on. Skipped where no
/// systemd user manager answers.
#[test]
fn inside_a_local_unit_the_adapter_passes_its_delegated_cgroup_with_controllers() {
    let reachable = Command::new("systemctl")
        .args(["--user", "show-environment"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if !reachable {
        eprintln!("skipped: no systemd user manager here");
        return;
    }
    let setup = setup();
    delegating(&setup);
    let unit = format!(
        "spawn-drive-task-cgroup-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let stop_post = setup.root.parent().unwrap().join("stop-post.sh");
    executable(&stop_post, "#!/bin/sh\nexit 0\n");
    let spec = UnitSpec {
        unit: unit.clone(),
        workdir: setup.root.clone(),
        script: stop_post,
        log: setup.out.join("log"),
        memory_max: "1G".to_owned(),
        runtime_max: Some(60),
        interrupt: true,
    };
    let properties: Vec<String> = spec
        .systemd_run_args()
        .into_iter()
        .take_while(|arg| arg != "--")
        .collect();
    let mut command = Command::new("systemd-run");
    command.args(&properties).args(["--wait", "--"]);
    command.args(["/usr/bin/env", "-i"]);
    for (name, value) in [
        ("PATH".to_owned(), "/usr/bin:/bin".to_owned()),
        ("PILE".to_owned(), setup.pile.display().to_string()),
        (
            "TRIBLESPACE_KEY".to_owned(),
            setup.key.display().to_string(),
        ),
        ("FAKE_OUT".to_owned(), setup.out.display().to_string()),
        ("FAKE_MODE".to_owned(), "cgroup".to_owned()),
        route("archive"),
    ] {
        command.arg(format!("{name}={value}"));
    }
    command.arg(SPAWN).args(adapter_args(&setup, ""));
    let status = command.status().unwrap();
    let log = std::fs::read_to_string(setup.out.join("log")).unwrap_or_default();
    assert!(status.success(), "{unit}: {log}");
    let own = std::fs::read_to_string(setup.out.join("own")).unwrap();
    let own = own.trim();
    assert!(
        own.ends_with(&format!("/{unit}.service/supervisor")),
        "{own}"
    );
    let parent = format!("/sys/fs/cgroup{}", own.strip_suffix("/supervisor").unwrap());
    let args = std::fs::read_to_string(setup.out.join("args")).unwrap();
    let args: Vec<&str> = args.lines().collect();
    let backend: Vec<&str> = args
        .windows(2)
        .filter(|pair| pair[0] == "--backend-arg")
        .map(|pair| pair[1])
        .collect();
    assert_eq!(
        backend,
        [
            "--bubblewrap-tenant",
            "zooid-a",
            "--bubblewrap-cgroup-parent",
            parent.as_str()
        ]
    );
    let enabled = std::fs::read_to_string(setup.out.join("subtree_control")).unwrap();
    for controller in ["cpu", "memory", "pids"] {
        assert!(
            enabled.split_whitespace().any(|word| word == controller),
            "{controller}: {enabled:?}"
        );
    }
}

// --- Nemotron: drive run --mind nemotron (Drive f141a5e5) ----------------

const RESIDENT_BYTES: u64 = 64_000_000_000;
const CHUNK_BYTES: u64 = 2_000_000_000;

/// A cue as spawn's `about` can be: a leading dash, quotes, shell syntax,
/// a tab and characters beyond ASCII. It must reach Drive as one word.
const CUE: &str = "-leading \"quoted\" $(not run) 🐈\tafter a tab";

/// A Nemotron binding over the setup: the run's own pile and key as its
/// home, which this creates, and the Mini binding's other keys.
fn nemotron_binding(setup: &Setup, home: &Path, home_key: &Path) -> serde_json::Value {
    let mut binding: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&setup.binding).unwrap()).unwrap();
    binding["mind"] = serde_json::json!({"nemotron": {
        "resident-bytes": RESIDENT_BYTES, "chunk-bytes": CHUNK_BYTES}});
    binding["home"] = home.display().to_string().into();
    binding["home-key"] = home_key.display().to_string().into();
    binding["memory-chars"] = 1_800_000.into();
    binding
}

fn nemotron_setup() -> Setup {
    let setup = setup();
    std::fs::write(&setup.pile, b"").unwrap();
    std::fs::write(&setup.key, b"key").unwrap();
    let binding = nemotron_binding(&setup, &setup.pile, &setup.key);
    std::fs::write(&setup.binding, binding.to_string()).unwrap();
    setup
}

/// SPAWN_BRIEF_TOPIC as spawn writes it for `brief` holding `text`.
fn topic(brief: &Path, text: &[u8], cue: &str) -> String {
    let handle = faculties::spawn::handle_text(faculties::spawn::text_handle(
        std::str::from_utf8(text).unwrap(),
    ));
    serde_json::to_string(&(brief, handle, cue, None::<String>)).unwrap()
}

/// `zooid drive-task` as a unit script runs it, with `extra` environment.
fn adapter_with(
    setup: &Setup,
    routes: &[(String, String)],
    resume: &str,
    extra: &[(&str, String)],
) -> Output {
    Command::new(SPAWN)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("PILE", &setup.pile)
        .env("TRIBLESPACE_KEY", &setup.key)
        .env("FAKE_OUT", &setup.out)
        .env("FAKE_MODE", "silent")
        .envs(routes.iter().map(|(name, value)| (name, value)))
        .envs(extra.iter().map(|(name, value)| (name, value)))
        .args(adapter_args(setup, resume))
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

/// The argv the fake drive saw, byte for byte.
fn argv0(out: &Path) -> Vec<String> {
    let bytes = std::fs::read(out.join("argv0")).unwrap();
    let mut words: Vec<String> = bytes
        .split(|&b| b == 0)
        .map(|word| String::from_utf8(word.to_vec()).unwrap())
        .collect();
    assert_eq!(words.pop().as_deref(), Some(""), "NUL-terminated");
    words
}

/// What `zooid drive-task` must exec for a Nemotron life over the setup.
fn nemotron_argv(
    setup: &Setup,
    resume: Option<&str>,
    author: Option<&str>,
    memory_chars: usize,
) -> Vec<String> {
    let path = |path: &Path| path.display().to_string();
    let mut argv: Vec<String> = [
        "run",
        "--mind",
        "nemotron",
        "--native-persona",
        "zooid-name",
        "--native-faculties-pile",
    ]
    .map(str::to_owned)
    .to_vec();
    argv.push(path(&setup.pile));
    argv.push("--native-faculties-key".to_owned());
    argv.push(path(&setup.key));
    for role in ["archive", "compass", "message"] {
        argv.push("--native-collection".to_owned());
        argv.push(format!("{role}={DESCRIPTOR}"));
    }
    argv.push("--native-archive".to_owned());
    argv.push(DESCRIPTOR.to_owned());
    if let Some(node) = resume {
        argv.push("--native-resume".to_owned());
        argv.push(node.to_owned());
    }
    argv.push(format!("--about={CUE}"));
    if let Some(author) = author {
        argv.push(format!("--author={author}"));
    }
    if resume.is_none() {
        argv.extend([
            "--brief-file".to_owned(),
            path(&setup.brief),
            "--brief-from".to_owned(),
            "tutor".to_owned(),
        ]);
    }
    argv.extend([
        "--home".to_owned(),
        path(&setup.pile),
        "--home-key".to_owned(),
        path(&setup.key),
    ]);
    argv.extend(
        [
            "--tenant",
            "fake-tenant",
            "--model",
            "/fake/models/model.pile",
            "--model-root",
            "FAKEROOT",
            "--model-collection",
            MODEL_DESCRIPTOR,
            "--resident-bytes",
            &RESIDENT_BYTES.to_string(),
            "--chunk-bytes",
            &CHUNK_BYTES.to_string(),
            "--context-window",
            "4096",
            "--memory-chars",
            &memory_chars.to_string(),
            "--no-telemetry",
            "--playground",
            "/fake/playground",
            "--backend",
            "fake-backend",
            "--backend-arg",
            "two words",
        ]
        .map(str::to_owned),
    );
    argv
}

/// A first life, a next life and the same life resumed, each exactly as
/// Drive is given it: the cue on all three, the writer on the next life and
/// its resume, the brief only on a fresh start, the recorded budget before
/// the binding's, and the run's key and routes left in Drive's environment.
#[test]
fn a_nemotron_binding_execs_each_life_byte_for_byte() {
    let setup = nemotron_setup();
    let routes = [route("archive"), route("compass"), route("message")];
    let topic = topic(&setup.brief, BRIEF, CUE);
    let author = "0123456789abcdef0123456789abcdef";
    let node = "fedcba9876543210fedcba9876543210";
    let save = |name: &str| {
        if let Some(dir) = std::env::var_os("DRIVE_TASK_ARGV_RECEIPTS") {
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::copy(setup.out.join("argv0"), Path::new(&dir).join(name)).unwrap();
        }
    };

    // A first life: its cue and brief, no writer, the recorded budget.
    let output = adapter_with(
        &setup,
        &routes,
        "",
        &[
            ("SPAWN_BRIEF_TOPIC", topic.clone()),
            ("SPAWN_MEMORY_CHARS", "77777".to_owned()),
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(argv0(&setup.out), nemotron_argv(&setup, None, None, 77_777));
    assert_eq!(std::fs::read(setup.out.join("brief-seen")).unwrap(), BRIEF);
    save("first-life.argv0");
    let env = std::fs::read_to_string(setup.out.join("env")).unwrap();
    for line in [
        format!("TRIBLESPACE_KEY={}", setup.key.display()),
        format!("TRIBLESPACE_COLLECTION_ARCHIVE={DESCRIPTOR}"),
        format!("TRIBLESPACE_COLLECTION_COMPASS={DESCRIPTOR}"),
        format!("TRIBLESPACE_COLLECTION_MESSAGE={DESCRIPTOR}"),
    ] {
        assert!(env.lines().any(|l| l == line), "{line} not in {env}");
    }

    // A next life: its writer too. No cover was sized, so the binding's
    // default budget.
    let output = adapter_with(
        &setup,
        &routes,
        "",
        &[
            ("SPAWN_BRIEF_TOPIC", topic.clone()),
            ("SPAWN_PREFERRED_AUTHOR", author.to_owned()),
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(
        argv0(&setup.out),
        nemotron_argv(&setup, None, Some(author), 1_800_000)
    );
    assert!(stderr(&output).contains(&format!("a next life of {author}'s")));
    save("next-life.argv0");

    // The same next life resumed: where its history ends, its cue and
    // writer, and no brief, which Drive replays from that history.
    let output = adapter_with(
        &setup,
        &routes,
        node,
        &[
            ("SPAWN_BRIEF_TOPIC", topic),
            ("SPAWN_PREFERRED_AUTHOR", author.to_owned()),
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(
        argv0(&setup.out),
        nemotron_argv(&setup, Some(node), Some(author), 1_800_000)
    );
    assert!(!setup.out.join("brief-seen").exists());
    save("resumed.argv0");
}

/// A Mini keeps the host's model choice and takes the ordinary Spawn wake inputs.
#[test]
fn a_mini_binding_takes_the_recorded_cue_author_and_budget() {
    let setup = setup();
    let routes = [route("archive")];
    let output = adapter_with(
        &setup,
        &routes,
        "",
        &[
            ("SPAWN_BRIEF_TOPIC", topic(&setup.brief, BRIEF, CUE)),
            (
                "SPAWN_PREFERRED_AUTHOR",
                "0123456789abcdef0123456789abcdef".to_owned(),
            ),
            ("SPAWN_MEMORY_CHARS", "77777".to_owned()),
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let args = argv0(&setup.out);
    assert_eq!(&args[..3], ["run", "--mind", "mini"]);
    assert!(
        args.iter().any(|arg| arg == &format!("--about={CUE}")),
        "{args:?}"
    );
    assert!(
        args.iter()
            .any(|arg| arg == "--author=0123456789abcdef0123456789abcdef"),
        "{args:?}"
    );
    assert!(
        !args.iter().any(|arg| arg == "--resident-bytes"),
        "{args:?}"
    );
    let home = setup.root.join("drive home");
    assert!(
        args.windows(2).any(|pair| pair[0] == "--home"
            && pair[1] == home.join("session.pile").display().to_string()),
        "{args:?}"
    );
    assert_eq!(
        args.windows(2)
            .filter(|pair| pair[0] == "--memory-chars")
            .collect::<Vec<_>>(),
        [["--memory-chars", "77777"]]
    );
}

/// A Mini binding that names a shared host hands Drive its socket as
/// `--mini-host PATH`, one word each; omitted, Drive runs standalone.
#[test]
fn a_mini_host_reaches_drive_as_its_own_flag_and_omitted_adds_nothing() {
    let setup = setup();
    let routes = [route("archive")];
    let standalone = adapter(&setup, &routes, "", "silent");
    assert!(standalone.status.success(), "{}", stderr(&standalone));
    let plain = argv0(&setup.out);
    assert!(!plain.iter().any(|arg| arg == "--mini-host"), "{plain:?}");

    let socket = setup.root.join("run dir").join("mini host.sock");
    let mut binding: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&setup.binding).unwrap()).unwrap();
    binding["mini-host"] = serde_json::json!(socket);
    std::fs::write(&setup.binding, binding.to_string()).unwrap();
    // The socket need not exist here: connecting is Drive's, and so is its refusal.
    let shared = adapter(&setup, &routes, "", "silent");
    assert!(shared.status.success(), "{}", stderr(&shared));
    let args = argv0(&setup.out);
    let socket = socket.display().to_string();
    assert_eq!(
        args.windows(2)
            .filter(|pair| pair[0] == "--mini-host")
            .collect::<Vec<_>>(),
        [["--mini-host", socket.as_str()]]
    );
    let at = args.iter().position(|arg| arg == "--mini-host").unwrap();
    let mut without = args.clone();
    without.drain(at..at + 2);
    assert_eq!(without, plain);
}

/// An established resident attaching to a shared host (Makap's case): a
/// full Mini binding resumed with spawn's cue, writer and budget execs
/// exactly the argv it did without `mini-host`, plus only `--mini-host PATH`.
#[test]
fn a_mini_host_only_adds_its_flag_to_a_full_resumed_mini_life() {
    let setup = setup();
    let routes = [
        route("archive"),
        route("compass"),
        route("memory-journal"),
        route("message"),
    ];
    let node = "0123456789abcdef0123456789abcdef";
    let mut binding: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&setup.binding).unwrap()).unwrap();
    binding["context-window"] = 1_048_576.into();
    binding["memory-chars"] = 600_000.into();
    binding["mini-vision"] = true.into();
    binding["organ"] = serde_json::json!({
        "key": "/fixture/organ dir/organ.key", "peers": ["fixture-peer"], "port": 41000
    });
    let life = |binding: &serde_json::Value| {
        std::fs::write(&setup.binding, binding.to_string()).unwrap();
        let output = adapter_with(
            &setup,
            &routes,
            node,
            &[
                ("SPAWN_BRIEF_TOPIC", topic(&setup.brief, BRIEF, CUE)),
                (
                    "SPAWN_PREFERRED_AUTHOR",
                    "fedcba9876543210fedcba9876543210".to_owned(),
                ),
                ("SPAWN_MEMORY_CHARS", "77777".to_owned()),
            ],
        );
        assert!(output.status.success(), "{}", stderr(&output));
        argv0(&setup.out)
    };
    let standalone = life(&binding);
    // Every input the parity covers is in the standalone argv to begin with.
    let home = setup.root.join("drive home");
    for pair in [
        ["--native-resume", node],
        ["--native-persona", "zooid-name"],
        ["--brief-from", "tutor"],
        ["--home", &home.join("session.pile").display().to_string()],
        [
            "--home-key",
            &home.join("session.key").display().to_string(),
        ],
        ["--tenant", "fake-tenant"],
        ["--context-window", "1048576"],
        ["--memory-chars", "77777"],
        ["--organ-key", "/fixture/organ dir/organ.key"],
    ] {
        assert!(
            standalone.windows(2).any(|words| words == pair),
            "{pair:?}: {standalone:?}"
        );
    }
    for word in [
        format!("--about={CUE}"),
        "--author=fedcba9876543210fedcba9876543210".to_owned(),
        "--mini-vision".to_owned(),
    ] {
        assert!(standalone.contains(&word), "{word}: {standalone:?}");
    }
    assert_eq!(
        standalone
            .iter()
            .filter(|arg| *arg == "--native-collection")
            .count(),
        4
    );

    binding["mini-host"] = "/run/mini owner/mini.sock".into();
    let shared = life(&binding);
    let at = shared.iter().position(|arg| arg == "--mini-host").unwrap();
    assert_eq!(shared[at + 1], "/run/mini owner/mini.sock");
    assert_eq!(shared[at - 1], "--mini-vision");
    let mut without = shared.clone();
    without.drain(at..at + 2);
    assert_eq!(without, standalone);
}

/// A relative or empty host, or a host on a Nemotron binding, refuses
/// before Drive starts.
#[test]
fn a_mini_host_refuses_relative_empty_or_on_nemotron_before_drive_starts() {
    let setup = setup();
    let routes = [route("archive")];
    let full: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&setup.binding).unwrap()).unwrap();
    for (path, why) in [
        ("", "binding key mini-host is empty"),
        ("mini.sock", "must be an absolute socket path"),
        ("run dir/mini.sock", "must be an absolute socket path"),
    ] {
        let mut binding = full.clone();
        binding["mini-host"] = path.into();
        std::fs::write(&setup.binding, binding.to_string()).unwrap();
        let output = adapter(&setup, &routes, "", "silent");
        refused(&setup, &output, why);
    }

    let setup = nemotron_setup();
    let mut binding = nemotron_binding(&setup, &setup.pile, &setup.key);
    binding["mini-host"] = "/run/user/1000/mini.sock".into();
    std::fs::write(&setup.binding, binding.to_string()).unwrap();
    let output = adapter_with(
        &setup,
        &routes,
        "",
        &[("SPAWN_BRIEF_TOPIC", topic(&setup.brief, BRIEF, CUE))],
    );
    refused(&setup, &output, "require a Mini binding");
}

#[test]
fn named_mini_launches_and_resumes_through_the_spawn_unit() {
    use faculties::{archive_v3, schemas::archive_v3 as schema};
    use triblespace::{
        core::budget::{Budget, Progress},
        prelude::*,
    };

    let setup = setup();
    let local = LocalSpawn::new(|pile, key| {
        let mut binding: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&setup.binding).unwrap()).unwrap();
        binding["mind"] = "mini".into();
        binding["home"] = serde_json::json!(pile);
        binding["home-key"] = serde_json::json!(key);
        binding["mini-vision"] = true.into();
        binding["organ"] = serde_json::json!({
            "key": "/fixture/organ.key", "peers": ["fixture-peer"], "port": 41000
        });
        binding
    });
    let task = "Fixed input for a named Mini.";
    // A zooid given its name before names came only from briefs: its core
    // and its stored name, as the colony's named residents are.
    let (mut seeded, zooid, _) = faculties::spawn::spawn_core(task).unwrap();
    seeded += faculties::spawn::name_fragment(zooid, "named-mini", None);
    // This isolated fixture has no maintenance worker. Prepare each seed
    // through the same fact indexes that launch and resume read.
    let seed = |scope: Id, facts: Fragment| {
        let storage = local.spawn.storage();
        storage
            .with_authored(|writer, runtime| {
                let node = writer.key().id();
                let root =
                    storage.open_collection_write_as(writer.store(), scope, &node, runtime)?;
                writer.commit(root, facts)?;
                assert_eq!(
                    writer.prepare_fact_indexes(root, Budget::SourceBytes(16 * 1024 * 1024))?,
                    Progress::Complete
                );
                Ok(())
            })
            .unwrap();
    };
    seed(faculties::schemas::spawn::DEFAULT_SCOPE_ID, seeded);
    let launched = local
        .spawn
        .run(&local.request(
            task,
            Default::default(),
            faculties::spawn::ZooidWish {
                name: Some("named-mini".into()),
                ..Default::default()
            },
        ))
        .unwrap();
    assert_eq!(launched.name, "named-mini");
    let output = local.run_unit(&launched, &[("FAKE_OUT", &setup.out)]);
    assert!(output.status.success(), "{}", stderr(&output));
    let args = argv0(&setup.out);
    assert_eq!(&args[..3], ["run", "--mind", "mini"]);
    assert!(args.contains(&"--mini-vision".to_owned()));
    assert!(args.contains(&format!("--about={task}")));
    assert!(!args.iter().any(|arg| arg == "--native-resume"));
    for pair in [
        ["--native-persona", "named-mini"],
        ["--organ-key", "/fixture/organ.key"],
        ["--organ-peer", "fixture-peer"],
        ["--organ-port", "41000"],
    ] {
        assert!(args.windows(2).any(|words| words == pair), "{args:?}");
    }

    local.settle_clean(&launched);
    let node = archive_v3::node(None, archive_v3::sense("fixed archived input")).unwrap();
    let tail = node.root().unwrap();
    let witness = archive_v3::witness(*genid(), tail).unwrap();
    let occurrence = archive_v3::occurrence(witness.root().unwrap(), Default::default()).unwrap();
    let observed = occurrence.root().unwrap();
    let mut facts = node + witness + occurrence;
    let name = facts.put::<blobencodings::UTF8String, _>(launched.name.clone());
    let context = *genid();
    facts += entity! { ExclusiveId::force_ref(&context) @ schema::context::zooid: name };
    facts += entity! { ExclusiveId::force_ref(&observed) @ schema::context::in_context: context };
    seed(faculties::schemas::blockdag::DEFAULT_SCOPE_ID, facts);
    let resumed = local
        .spawn
        .run(&local.request(
            task,
            Default::default(),
            faculties::spawn::ZooidWish {
                name: Some(launched.name.clone()),
                ..Default::default()
            },
        ))
        .unwrap();
    assert_eq!(resumed.resumes, Some(tail));
    let output = local.run_unit(&resumed, &[("FAKE_OUT", &setup.out)]);
    assert!(output.status.success(), "{}", stderr(&output));
    let args = argv0(&setup.out);
    let tail = format!("{tail:x}");
    assert_eq!(&args[..3], ["run", "--mind", "mini"]);
    assert!(args
        .windows(2)
        .any(|words| words == ["--native-resume", &tail]));
    assert!(args
        .windows(2)
        .any(|words| words == ["--native-persona", "named-mini"]));
}

/// A Nemotron life refuses, before Drive starts, a home that is not the
/// run's own pile or key, a cue that is missing or not for this brief, and a
/// malformed writer or budget. A home that names the run's pile through a
/// symlink is the same file, and Drive is given the run's own path.
#[test]
fn a_nemotron_life_refuses_another_home_or_a_foreign_cue_before_drive_starts() {
    let setup = nemotron_setup();
    let routes = [route("archive")];
    let good = topic(&setup.brief, BRIEF, CUE);
    let with = |extra: &[(&str, String)]| adapter_with(&setup, &routes, "", extra);
    let write =
        |binding: &serde_json::Value| std::fs::write(&setup.binding, binding.to_string()).unwrap();

    let other = setup.root.join("piles").join("other.pile");
    std::fs::write(&other, b"").unwrap();
    write(&nemotron_binding(&setup, &other, &setup.key));
    let output = with(&[("SPAWN_BRIEF_TOPIC", good.clone())]);
    refused(&setup, &output, "home is the run's own pile");

    let link = setup.root.join("piles").join("link.pile");
    std::os::unix::fs::symlink(&setup.pile, &link).unwrap();
    write(&nemotron_binding(&setup, &link, &setup.key));
    let output = with(&[("SPAWN_BRIEF_TOPIC", good.clone())]);
    assert!(output.status.success(), "{}", stderr(&output));
    let args = argv0(&setup.out);
    assert!(
        args.windows(2)
            .any(|pair| pair[0] == "--home" && pair[1] == setup.pile.display().to_string()),
        "{args:?}"
    );
    std::fs::remove_file(setup.out.join("args")).unwrap();

    let other_key = setup.root.join("piles").join("other.key");
    std::fs::write(&other_key, b"key").unwrap();
    write(&nemotron_binding(&setup, &setup.pile, &other_key));
    let output = with(&[("SPAWN_BRIEF_TOPIC", good.clone())]);
    refused(&setup, &output, "home is the run's own key");
    write(&nemotron_binding(&setup, &setup.pile, &setup.key));

    let output = with(&[]);
    refused(&setup, &output, "SPAWN_BRIEF_TOPIC is not set");
    let elsewhere = topic(&setup.root.join("elsewhere.brief"), BRIEF, CUE);
    let output = with(&[("SPAWN_BRIEF_TOPIC", elsewhere)]);
    refused(&setup, &output, "is the cue of the brief");
    let stale = topic(&setup.brief, b"an older brief", CUE);
    let output = with(&[("SPAWN_BRIEF_TOPIC", stale)]);
    refused(&setup, &output, "is the cue of the text");
    let output = with(&[("SPAWN_BRIEF_TOPIC", "not json".to_owned())]);
    refused(&setup, &output, "is not spawn's");

    let output = with(&[
        ("SPAWN_BRIEF_TOPIC", good.clone()),
        ("SPAWN_PREFERRED_AUTHOR", "0123".to_owned()),
    ]);
    refused(&setup, &output, "SPAWN_PREFERRED_AUTHOR takes the 32-hex");
    let output = with(&[
        ("SPAWN_BRIEF_TOPIC", good.clone()),
        ("SPAWN_MEMORY_CHARS", "many".to_owned()),
    ]);
    refused(
        &setup,
        &output,
        "SPAWN_MEMORY_CHARS takes a character count",
    );

    let mut binding = nemotron_binding(&setup, &setup.pile, &setup.key);
    binding["mind"]["nemotron"]
        .as_object_mut()
        .unwrap()
        .remove("chunk-bytes");
    write(&binding);
    let output = with(&[("SPAWN_BRIEF_TOPIC", good.clone())]);
    refused(&setup, &output, "missing field `chunk-bytes`");
    binding["mind"]["nemotron"]["chunk-bytes"] = 0.into();
    write(&binding);
    let output = with(&[("SPAWN_BRIEF_TOPIC", good)]);
    refused(
        &setup,
        &output,
        "mind.nemotron.chunk-bytes must be positive",
    );
}

/// A spawn whose local executor is `zooid drive-task` over `binding`, on
/// a fresh pile and key in a canonical temporary directory. `bin` is first
/// on the zooid's PATH and holds a wrapper that adds the run's archive
/// route, as a colony's pinned route would be: a fresh test pile pins none.
struct LocalSpawn {
    _directory: tempfile::TempDir,
    base: PathBuf,
    pile: PathBuf,
    key: PathBuf,
    spawn: Spawn,
    launcher: Arc<FakeLauncher>,
    relations: Relations,
}

impl LocalSpawn {
    fn new(binding: impl FnOnce(&Path, &Path) -> serde_json::Value) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(directory.path()).unwrap();
        let pile = base.join("spawn.pile");
        let key = base.join("spawn.key");
        std::fs::File::create(&pile).unwrap();
        initialize_signer(&pile, Some(&key)).unwrap();
        let storage = Storage::new(pile.clone(), Some(key.clone()));
        std::fs::write(base.join("colony.env"), "export TRIBLESPACE_PEERS=none\n").unwrap();
        std::fs::create_dir(base.join("lane")).unwrap();
        std::fs::create_dir(base.join("bin")).unwrap();
        executable(&base.join("bin").join("faculties"), "#!/bin/sh\n");
        let binding_path = base.join("binding.json");
        std::fs::write(&binding_path, binding(&pile, &key).to_string()).unwrap();
        let wrapper = base.join("bin").join("with-archive-route");
        executable(
            &wrapper,
            &format!(
                "#!/bin/sh\nexport TRIBLESPACE_COLLECTION_ARCHIVE={DESCRIPTOR}\nexec {} \"$@\"\n",
                faculties::spawn::shell_word(SPAWN)
            ),
        );
        let template = format!(
            "{} drive-task --binding {} --brief {{brief}} --spawner {{spawner}} --name {{name}} \
             --resume={{resume}}",
            wrapper.display(),
            binding_path.display()
        );
        let launch = LaunchConfig {
            state_dir: base.join("state"),
            claude: PathBuf::from("/fake/claude"),
            model: "fake-model".to_owned(),
            codex: PathBuf::from("/fake/codex"),
            codex_model: None,
            codex_context_window: None,
            codex_auth: Vec::new(),
            vibe: PathBuf::from("/fake/vibe"),
            mistral_model: "fake-mistral".to_owned(),
            mistral_key_secret: "00000000000000000000000000000000".to_owned(),
            mistral_max_price: 1.0,
            agy: PathBuf::from("/fake/agy"),
            agy_model: None,
            agy_token: None,
            agy_window: faculties::spawn::agy::DEFAULT_WINDOW,
            claude_context_percent: faculties::spawn::claude_feed::DEFAULT_CONTEXT_PERCENT,
            claude_quota_account: None,
            real_home: base.to_path_buf(),
            secrets: "secrets".to_owned(),
            colony_env: Some(base.join("colony.env")),
            path: format!("{}:/usr/bin:/bin", base.join("bin").display()),
            own_build: None,
            memory_max: "1G".to_owned(),
            spawn: "zooid".to_owned(),
            spawn_args: Vec::new(),
            parent_owned: false,
            faculties: PathBuf::from("faculties"),
            local: Some(template.split_whitespace().map(str::to_owned).collect()),
            local_max_runtime: None,
            local_memory_max: None,
            codex_models: None,
            claude_projects: None,
            hosted_mcp: None,
        };
        let launcher = Arc::new(FakeLauncher::default());
        let spawn = Spawn::new(storage.clone(), launch)
            .with_launcher(launcher.clone())
            .with_renderer(Arc::new(StubRenderer));
        let relations = Relations::with_storage(storage.clone());
        relations
            .add(
                ProfileInput {
                    label: "agent-parent".to_owned(),
                    affinities: vec!["zooid".to_owned()],
                    ..Default::default()
                },
                None,
                &[],
            )
            .unwrap();
        Self {
            _directory: directory,
            base,
            pile,
            key,
            spawn,
            launcher,
            relations,
        }
    }

    fn request(
        &self,
        brief: &str,
        cover: faculties::spawn::CoverWish,
        zooid: faculties::spawn::ZooidWish,
    ) -> RunRequest {
        RunRequest {
            brief: brief.to_owned(),
            workdir: self.base.join("lane"),
            effort: "high".to_owned(),
            spawner: "agent-parent".to_owned(),
            provider: Provider::Local,
            cover,
            zooid,
        }
    }

    /// Run a launched zooid's unit script as systemd would.
    fn run_unit(&self, launched: &faculties::spawn::Launched, env: &[(&str, &Path)]) -> Output {
        Command::new("/bin/bash")
            .arg(launched.report.with_extension("sh"))
            .current_dir(self.base.join("lane"))
            .env_clear()
            .env("HOME", &self.base)
            .envs(env.iter().copied())
            .env("FAKE_MODE", "silent")
            .output()
            .unwrap()
    }

    fn settle_clean(&self, launched: &faculties::spawn::Launched) {
        self.spawn
            .settle(&SettleRequest {
                name: launched.name.clone(),
                run: launched.run,
                exit: Exit::from_systemd("exited", "0", "success"),
                report: Some(launched.report.clone()),
                usage: None,
            })
            .unwrap();
        self.launcher
            .stopped
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// The next life of `first`, as `next_context` asks for it.
    fn next_context(
        &self,
        brief: &str,
        first: &faculties::spawn::Launched,
    ) -> faculties::spawn::Launched {
        // The cover its predecessor asked for, as `next_context` asks for it
        // again: the same share, and the window when it was named.
        let cover = first
            .cover
            .as_ref()
            .map(|cover| faculties::spawn::CoverWish {
                percent: Some(cover.percent),
                window: (cover.window_source == "--window")
                    .then_some(cover.window)
                    .flatten(),
            })
            .unwrap_or_default();
        self.spawn
            .run(&self.request(
                brief,
                cover,
                faculties::spawn::ZooidWish {
                    name: Some(first.name.clone()),
                    resident: false,
                    previous_context: Some(first.run),
                    declare: None,
                    realising: None,
                    first_only: false,
                    occurrence: None,
                    provider_switch: None,
                    account: None,
                },
            ))
            .unwrap()
    }
}

/// Spawn, its unit script, `zooid drive-task` and a fake Nemotron Drive, end
/// to end. The run's archive route is added by a wrapper in the template, as
/// a colony's pinned route would be: a fresh test pile pins none. A first
/// life sized to a share of its window is given that recorded budget, not
/// the binding's, and spawn's cue; its next life, launched as `next_context`
/// launches it, is given its writer and its previous life to read, and
/// starts fresh.
#[test]
fn spawn_launches_a_nemotron_first_life_and_its_next_context_through_drive_task() {
    let setup = setup();
    let local = LocalSpawn::new(|pile, key| nemotron_binding(&setup, pile, key));
    let (pile, key, spawn, relations) = (&local.pile, &local.key, &local.spawn, &local.relations);
    let task = "-Lean on the GB10 page; check '$HOME' and $(echo x) 🐈";
    let run_unit = |launched: &faculties::spawn::Launched| {
        let output = local.run_unit(launched, &[("FAKE_OUT", &setup.out)]);
        assert!(output.status.success(), "{}", stderr(&output));
        output
    };
    let save = |name: &str| {
        if let Some(dir) = std::env::var_os("DRIVE_TASK_ARGV_RECEIPTS") {
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::copy(setup.out.join("argv0"), Path::new(&dir).join(name)).unwrap();
            std::fs::copy(
                setup.out.join("brief-seen"),
                Path::new(&dir).join(format!("{name}.brief")),
            )
            .unwrap();
        }
    };
    let path = |path: &Path| path.display().to_string();
    let expected =
        |launched: &faculties::spawn::Launched, author: Option<String>, memory_chars: usize| {
            let brief = launched.report.with_extension("brief");
            let mut argv: Vec<String> = vec![
                "run".into(),
                "--mind".into(),
                "nemotron".into(),
                "--native-persona".into(),
                launched.name.clone(),
                "--native-faculties-pile".into(),
                path(&pile),
                "--native-faculties-key".into(),
                path(&key),
                "--native-collection".into(),
                format!("archive={DESCRIPTOR}"),
                "--native-archive".into(),
                DESCRIPTOR.into(),
                format!("--about={}", faculties::spawn::about(task)),
            ];
            argv.extend(author.map(|author| format!("--author={author}")));
            for word in [
                "--brief-file".to_owned(),
                path(&brief),
                "--brief-from".to_owned(),
                "agent-parent".to_owned(),
                "--home".to_owned(),
                path(&pile),
                "--home-key".to_owned(),
                path(&key),
                "--tenant".to_owned(),
                "fake-tenant".to_owned(),
                "--model".to_owned(),
                "/fake/models/model.pile".to_owned(),
                "--model-root".to_owned(),
                "FAKEROOT".to_owned(),
                "--model-collection".to_owned(),
                MODEL_DESCRIPTOR.to_owned(),
                "--resident-bytes".to_owned(),
                RESIDENT_BYTES.to_string(),
                "--chunk-bytes".to_owned(),
                CHUNK_BYTES.to_string(),
                "--context-window".to_owned(),
                "4096".to_owned(),
                "--memory-chars".to_owned(),
                memory_chars.to_string(),
                "--no-telemetry".to_owned(),
                "--playground".to_owned(),
                "/fake/playground".to_owned(),
                "--backend".to_owned(),
                "fake-backend".to_owned(),
                "--backend-arg".to_owned(),
                "two words".to_owned(),
            ] {
                argv.push(word);
            }
            argv
        };

    // A first life, its cover sized to a share of its window.
    let first = spawn
        .run(&local.request(
            task,
            faculties::spawn::CoverWish {
                percent: Some(20.0),
                window: Some(100_000),
            },
            Default::default(),
        ))
        .unwrap();
    let budget = first.cover.as_ref().unwrap().memory_budget;
    assert_ne!(budget, 1_800_000, "differs from the binding's default");
    run_unit(&first);
    assert_eq!(argv0(&setup.out), expected(&first, None, budget));
    let first_brief = std::fs::read_to_string(first.report.with_extension("brief")).unwrap();
    assert_eq!(
        first_brief,
        faculties::spawn::assemble_brief(
            &faculties::spawn::preamble(&first.name, "agent-parent", true, false, false, None),
            task
        )
    );
    assert_eq!(
        std::fs::read_to_string(setup.out.join("brief-seen")).unwrap(),
        first_brief
    );
    assert!(first_brief.contains("`zooid_despawn`"), "{first_brief}");
    save("spawn-first-life.argv0");
    local.settle_clean(&first);

    // Its next life, as `next_context` asks for it: its predecessor's cover, so
    // the same recorded budget, not the binding's; its writer; its previous
    // life to read; fresh.
    let next = local.next_context(task, &first);
    assert_eq!(next.name, first.name);
    run_unit(&next);
    let persona = relations.person_state(&first.name).unwrap().unwrap().person;
    assert_eq!(
        argv0(&setup.out),
        expected(&next, Some(format!("{persona:x}")), budget)
    );
    // Nothing of the first life is archived here and it wrote no memory: no
    // node it ended at, and nothing remembered of it.
    let shown = spawn.show(&first.name).unwrap();
    let previous = faculties::spawn::PreviousContext {
        name: first.name.clone(),
        run: first.run,
        locators: vec![format!("zooid/{}", first.name)],
        tail: shown.runs.last().unwrap().predecessor_end.first().copied(),
        lived: faculties::spawn::context_span(&shown, first.run),
        journal: faculties::spawn::JournalStop::None,
        waiting: faculties::spawn::Waiting::messages(Vec::new()),
        provider_switch: None,
        host_stopped: false,
    };
    let next_brief = std::fs::read_to_string(setup.out.join("brief-seen")).unwrap();
    assert_eq!(
        next_brief,
        faculties::spawn::assemble_brief(
            &faculties::spawn::preamble(
                &first.name,
                "agent-parent",
                true,
                false,
                false,
                Some(&previous)
            ),
            task
        )
    );
    assert!(
        next_brief.contains(&format!("in the Archive as `zooid/{}`", first.name)),
        "{next_brief}"
    );
    save("spawn-next-life.argv0");
    let shown = spawn.show(&first.name).unwrap();
    assert_eq!(shown.runs.last().unwrap().previous_context, [first.run]);
}

/// End to end on a host that has the real binaries: spawn, its unit script,
/// `zooid drive-task`, a real Drive (`DRIVE_E2E_DRIVE`, f141a5e5 or later)
/// run with `--preflight`, and the real Orient it runs (`DRIVE_E2E_ORIENT`),
/// on this test's own disposable pile. Preflight prepares the wake and stops
/// before any model, sandbox or archive writer opens; a default Drive build
/// stops right after the wake, at the missing `nemotron-native` feature.
/// Recorded: Drive's argv, and each Orient call's argv, `TRIBLESPACE_*`
/// environment and exit. Ignored: it needs those binaries. Set
/// `DRIVE_E2E_OUT` to keep the recordings.
#[test]
#[ignore]
fn end_to_end_preflight_through_a_real_drive_and_orient() {
    let drive = PathBuf::from(std::env::var_os("DRIVE_E2E_DRIVE").expect("DRIVE_E2E_DRIVE"));
    let orient = PathBuf::from(std::env::var_os("DRIVE_E2E_ORIENT").expect("DRIVE_E2E_ORIENT"));
    let setup = setup();
    let out = std::env::var_os("DRIVE_E2E_OUT")
        .map(PathBuf::from)
        .unwrap_or_else(|| setup.out.clone());
    std::fs::create_dir_all(&out).unwrap();
    // Drive as the binding names it: the real one, asked to stop at preflight.
    let preflight = setup.root.join("bin").join("preflight-drive");
    executable(
        &preflight,
        &format!(
            "#!/bin/sh\nprintf '%s\\0' \"$@\" > \"$E2E_OUT/$E2E_LIFE.drive.argv0\"\n\
             exec {} \"$@\" --preflight\n",
            faculties::spawn::shell_word(&drive.display().to_string())
        ),
    );
    let local = LocalSpawn::new(|pile, key| {
        let mut binding = nemotron_binding(&setup, pile, key);
        binding["drive"] = preflight.display().to_string().into();
        binding["context-window"] = 1_000_000.into();
        binding
    });
    // The Orient on the zooid's PATH: the real one, recorded.
    executable(
        &local.base.join("bin").join("orient"),
        &format!(
            "#!/bin/sh\nprintf '%s\\0' \"$@\" > \"$E2E_OUT/$E2E_LIFE.orient.argv0\"\n\
             env | grep '^TRIBLESPACE_' | LC_ALL=C sort > \"$E2E_OUT/$E2E_LIFE.orient.env\"\n\
             {} \"$@\" 2> \"$E2E_OUT/$E2E_LIFE.orient.stderr\"\nrc=$?\n\
             echo $rc > \"$E2E_OUT/$E2E_LIFE.orient.rc\"\nexit $rc\n",
            faculties::spawn::shell_word(&orient.display().to_string())
        ),
    );
    let words = |path: PathBuf| -> Vec<String> {
        let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        let mut words: Vec<String> = bytes
            .split(|&b| b == 0)
            .map(|word| String::from_utf8(word.to_vec()).unwrap())
            .collect();
        assert_eq!(words.pop().as_deref(), Some(""));
        words
    };
    let task = "-Lean on the GB10 page; check '$HOME' and $(echo x) 🐈";
    let cue = format!("--about={}", faculties::spawn::about(task));
    let live = |life: &str, launched: &faculties::spawn::Launched| {
        let output = Command::new("/bin/bash")
            .arg(launched.report.with_extension("sh"))
            .current_dir(local.base.join("lane"))
            .env_clear()
            .env("HOME", &local.base)
            .env("E2E_OUT", &out)
            .env("E2E_LIFE", life)
            .output()
            .unwrap();
        let log = stderr(&output);
        std::fs::write(out.join(format!("{life}.unit.stderr")), &log).unwrap();
        // Past the wake, stopped before the model: the default build's stop,
        // or a native build's refusal of the fake model pile.
        assert!(!output.status.success(), "{log}");
        assert!(
            log.contains("--mind nemotron requires Linux and --features nemotron-native")
                || log.contains("/fake/models/model.pile"),
            "{log}"
        );
        let rc = std::fs::read_to_string(out.join(format!("{life}.orient.rc"))).unwrap();
        assert_eq!(
            rc.trim(),
            "0",
            "{}",
            std::fs::read_to_string(out.join(format!("{life}.orient.stderr"))).unwrap()
        );
        let env = std::fs::read_to_string(out.join(format!("{life}.orient.env"))).unwrap();
        assert!(
            env.lines()
                .any(|l| l == format!("TRIBLESPACE_KEY={}", local.key.display())),
            "{env}"
        );
        assert!(
            env.lines()
                .any(|l| l == format!("TRIBLESPACE_COLLECTION_ARCHIVE={DESCRIPTOR}")),
            "{env}"
        );
        let drive = words(out.join(format!("{life}.drive.argv0")));
        assert_eq!(&drive[..3], ["run", "--mind", "nemotron"]);
        (drive, words(out.join(format!("{life}.orient.argv0"))))
    };
    let pile = local.pile.display().to_string();

    let first = local
        .spawn
        .run(&local.request(
            task,
            faculties::spawn::CoverWish {
                percent: Some(20.0),
                window: Some(100_000),
            },
            Default::default(),
        ))
        .unwrap();
    let budget = first.cover.as_ref().unwrap().memory_budget.to_string();
    let (drive, orient) = live("first-life", &first);
    assert!(drive.contains(&cue), "{drive:?}");
    assert!(
        !drive.iter().any(|w| w.starts_with("--author")),
        "{drive:?}"
    );
    let expected: Vec<String> = [
        "--pile",
        &pile,
        "wake",
        "--pairs",
        "--raw-memory",
        "--chars",
        &budget,
    ]
    .map(str::to_owned)
    .to_vec();
    assert_eq!(&orient[..expected.len()], expected, "{orient:?}");
    assert!(
        orient.contains(&"--keep-standing-beliefs".to_owned()),
        "{orient:?}"
    );
    assert!(orient.contains(&cue), "{orient:?}");
    assert!(
        !orient.iter().any(|w| w.starts_with("--preferred-author")),
        "{orient:?}"
    );
    local.settle_clean(&first);

    let next = local.next_context(task, &first);
    let (drive, orient) = live("next-life", &next);
    let persona = local
        .relations
        .person_state(&first.name)
        .unwrap()
        .unwrap()
        .person;
    assert!(
        drive.contains(&format!("--author={persona:x}")),
        "{drive:?}"
    );
    assert!(orient.contains(&cue), "{orient:?}");
    assert!(
        orient.contains(&format!("--preferred-author={persona:x}")),
        "{orient:?}"
    );
    assert_eq!(&orient[..2], ["--pile", pile.as_str()]);
}
