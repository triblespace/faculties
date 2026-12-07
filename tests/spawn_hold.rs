//! W13, "the hold holds" (goal a5fcb3bb, PQ key design r3.4 §3.4 C2 and §6).
//!
//! On a SCRATCH `systemd --user` manager, never the live one: a gated
//! service, a timer whose service is gated, and transient units started
//! through the real spawn path (`SystemdLauncher` with a `UnitSpec`, the
//! `systemd-run --user --unit spawn-<name> --collect` that `zooid spawn`
//! uses) under a `spawn-.service.d/` prefix drop-in. Every unit body is a
//! writer that leaves a receipt file and does nothing else.
//!
//! With the marker present: start each by hand, let the timer fire, start
//! a spawn unit; then `daemon-reexec` the manager (standing in for a
//! reboot) and do it all again. No receipt appears. A transient unit
//! without the prefix is started beside them as the positive control: it
//! does run, so a missing receipt means held, not "transient units never
//! run here". Then the marker is lifted, and each leaves its receipt.
//!
//! The hold is the cutover's: `ConditionPathExists=!<marker>`, the same
//! form as sky's `cutover-hold.conf` drop-ins. The witness writes its own
//! drop-ins, because nothing in faculties or triblespace installs them.
//!
//! Isolation. The manager runs with `env -i`, scratch `XDG_RUNTIME_DIR`,
//! `XDG_CONFIG_HOME` and `XDG_DATA_HOME`, and `SYSTEMD_UNIT_PATH` naming
//! only the scratch unit directory, so no live unit file loads. It starts
//! in its own child cgroup, because a user manager moves every process of
//! its starting cgroup into its `init.scope` and enables controllers
//! there. Every client (`systemctl`, and `systemd-run` inside
//! `SystemdLauncher`) gets the scratch `XDG_RUNTIME_DIR` and no
//! `DBUS_SESSION_BUS_ADDRESS`, so it can only reach the scratch manager's
//! private socket; before anything is started, the test asks the manager
//! it reaches for its unit path and refuses unless it is the scratch one.
//!
//! Needs systemd and a writable own cgroup (true in any unit of a user
//! manager), so it is ignored by default:
//! `cargo test --test spawn_hold -- --ignored --nocapture`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, MutexGuard};
use std::thread::sleep;
use std::time::{Duration, Instant};

use faculties::spawn::operations::{Launcher, SystemdLauncher, UnitSpec, WaiterSpec};

const WRITER: &str = "hold-writer";
const TICK: &str = "hold-tick";
const CONTROL: &str = "w13-control";
const PIN: &str = "w13-pin";

/// A writer: appends its own name (from its file name) and its argument to
/// its receipt. `settle` is the argument spawn's ExecStopPost passes.
const WRITER_BODY: &str = r#"#!/bin/bash
name=$(basename "$0" .sh)
printf '%s %s\n' "$name" "${1:-main}" >> "$(dirname "$0")/receipts/$name"
"#;

struct Scratch {
    dir: PathBuf,
    run: PathBuf,
    units: PathBuf,
    marker: PathBuf,
    /// The scratch cgroup, once this invocation has created it: Drop
    /// removes only what it created.
    cgroup: Option<PathBuf>,
    manager: Option<Child>,
    /// Held for the whole test, and released after Drop has cleaned up:
    /// `XDG_RUNTIME_DIR` is process-wide, so two scratch managers in one
    /// test binary would each be reached by the other's clients.
    _serial: MutexGuard<'static, ()>,
}

/// One scratch manager per test binary at a time.
static SERIAL: Mutex<()> = Mutex::new(());

impl Scratch {
    fn receipts(&self) -> PathBuf {
        self.dir.join("receipts")
    }

    /// A unit's receipt, or `None` when it has none. Only a receipt that
    /// does not exist is absent: any other read error is surfaced, never
    /// counted as a held unit.
    fn receipt(&self, name: &str) -> Option<String> {
        let path = self.receipts().join(name);
        match fs::read_to_string(&path) {
            Ok(text) => Some(text),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => panic!("read the receipt {}: {error}", path.display()),
        }
    }

    fn script(&self, name: &str) -> PathBuf {
        let path = self.dir.join(format!("{name}.sh"));
        fs::write(&path, WRITER_BODY).unwrap();
        path
    }

    /// `systemctl --user` against the scratch manager, with the same
    /// environment `SystemdLauncher` gives `systemd-run`.
    fn systemctl(&self, args: &[&str]) -> (bool, String) {
        let out = Command::new("systemctl")
            .arg("--user")
            .args(args)
            .output()
            .expect("run systemctl");
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        (out.status.success(), text.trim().to_owned())
    }

    fn show(&self, unit: &str, prop: &str) -> String {
        let mut args = vec!["show", "-p", prop, "--value"];
        if !unit.is_empty() {
            args.push(unit);
        }
        let (ok, text) = self.systemctl(&args);
        assert!(ok, "systemctl show {prop} {unit}: {text}");
        text
    }

    /// Held means: systemd evaluated the unit's conditions (a nonzero
    /// `ConditionTimestampMonotonic`) and they failed, and no receipt.
    /// `ConditionResult` alone is not evidence: a unit with no conditions
    /// that ran reports `no` too, with a zero timestamp.
    fn assert_held(&self, name: &str, round: &str) {
        let unit = format!("{name}.service");
        let checked = self.show(&unit, "ConditionTimestampMonotonic");
        assert_ne!(checked, "0", "{round}: {unit} had no condition checked");
        assert_eq!(self.show(&unit, "ConditionResult"), "no", "{round}: {unit}");
        assert_eq!(
            self.receipt(name),
            None,
            "{round}: {name} ran under the hold"
        );
    }

    fn start(&self, unit: &str) {
        let (ok, text) = self.systemctl(&["start", unit]);
        assert!(ok, "systemctl start {unit}: {text}");
    }

    /// The real spawn shape, through the real launcher: what
    /// `SystemdLauncher::start` reports.
    fn try_spawn(&self, unit: &str) -> Result<(), String> {
        let script = self.script(unit);
        let spec = UnitSpec {
            unit: unit.to_owned(),
            workdir: self.dir.clone(),
            script,
            log: self.dir.join(format!("{unit}.log")),
            memory_max: "256M".to_owned(),
            runtime_max: Some(60),
            interrupt: false,
        };
        SystemdLauncher
            .start(&spec)
            .map_err(|error| format!("{error:#}"))
    }

    /// A spawn that must start.
    fn spawn(&self, unit: &str) {
        self.try_spawn(unit)
            .unwrap_or_else(|error| panic!("SystemdLauncher refused {unit}: {error}"));
    }

    /// A spawn under the hold: `systemd-run` exits 0 for it, and the
    /// launcher must still say it did not start (goal 834573cf), or realise
    /// records a run that never ran and whose settlement never fires.
    fn spawn_held(&self, unit: &str) {
        match self.try_spawn(unit) {
            Ok(()) => panic!("{unit} was reported started under the hold"),
            Err(error) => assert!(error.contains("did not start"), "{unit}: {error}"),
        }
    }

    /// The waiter a resident's settlement starts (`spawn-<name>-next`), which
    /// the `spawn-` prefix drop-in holds too.
    fn try_waiter(&self, unit: &str) -> Result<(), String> {
        let script = self.script(unit);
        let waiter = WaiterSpec {
            unit: unit.to_owned(),
            workdir: self.dir.clone(),
            script,
            log: self.dir.join(format!("{unit}.log")),
        };
        SystemdLauncher
            .start_waiter(&waiter)
            .map_err(|error| format!("{error:#}"))
    }

    fn wait_answering(&self) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if self.systemctl(&["show", "-p", "Version", "--value"]).0 {
                return;
            }
            assert!(Instant::now() < deadline, "scratch manager never answered");
            sleep(Duration::from_millis(100));
        }
    }

    /// Wait until the timer's service has had its condition checked after
    /// `after` (a `ConditionTimestampMonotonic`), and return the new value.
    fn wait_tick(&self, after: u64) -> u64 {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let now: u64 = self
                .show(&format!("{TICK}.service"), "ConditionTimestampMonotonic")
                .parse()
                .unwrap();
            if now > after {
                return now;
            }
            assert!(
                Instant::now() < deadline,
                "the timer never fired {TICK}.service after {after}"
            );
            sleep(Duration::from_millis(200));
        }
    }

    fn wait_receipt(&self, name: &str) -> String {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(text) = self.receipt(name) {
                return text;
            }
            assert!(Instant::now() < deadline, "{name} left no receipt");
            sleep(Duration::from_millis(100));
        }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Some(mut manager) = self.manager.take() {
            let _ = manager.kill();
            let _ = manager.wait();
        }
        // Leave no cgroup behind, deepest first, and only one we created.
        if let Some(cgroup) = self.cgroup.take() {
            let mut dirs = Vec::new();
            collect_dirs(&cgroup, &mut dirs);
            dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
            for dir in dirs {
                let _ = fs::remove_dir(&dir);
            }
        }
        // The manager leaves mode-000 entries (run/systemd/inaccessible).
        let _ = Command::new("chmod")
            .arg("-R")
            .arg("u+rwx")
            .arg(&self.dir)
            .status();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn collect_dirs(dir: &Path, out: &mut Vec<PathBuf>) {
    out.push(dir.to_owned());
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                collect_dirs(&entry.path(), out);
            }
        }
    }
}

fn own_cgroup() -> PathBuf {
    let text = fs::read_to_string("/proc/self/cgroup").unwrap();
    let path = text
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .expect("a cgroup v2 path in /proc/self/cgroup");
    PathBuf::from(format!("/sys/fs/cgroup{path}"))
}

/// The hold, in the form of sky's `cutover-hold.conf`.
fn hold_conf(marker: &Path) -> String {
    format!("[Unit]\nConditionPathExists=!{}\n", marker.display())
}

/// The three hold drop-ins of C2.1: the ordinary service, the timer's
/// service, and the prefix drop-in that reaches every transient `spawn-`
/// unit (a zooid's run and its `-next` waiter alike).
fn install_holds(s: &Scratch) {
    for unit in [
        format!("{WRITER}.service"),
        format!("{TICK}.service"),
        "spawn-.service".to_owned(),
    ] {
        let dir = s.units.join(format!("{unit}.d"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("cutover-hold.conf"), hold_conf(&s.marker)).unwrap();
    }
}

fn setup() -> Scratch {
    // A test that panicked still cleaned up through Drop; its poison is not
    // a reason to refuse the next.
    let serial = SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // Short, so the private socket's path fits in a sockaddr_un, and
    // created exclusively (mkdtemp, mode 0700): this invocation owns it, and
    // Drop removes it. Nothing at a predictable path is removed first.
    let dir = tempfile::Builder::new()
        .prefix("w13-")
        .tempdir_in("/tmp")
        .expect("create a private scratch directory in /tmp")
        .keep();
    // Owned from here: a panic below still removes it, through Drop.
    let mut scratch = Scratch {
        marker: dir.join("cutover-hold"),
        run: dir.join("run"),
        units: dir.join("units"),
        dir,
        cgroup: None,
        manager: None,
        _serial: serial,
    };
    for d in [
        &scratch.run,
        &scratch.units,
        &scratch.dir.join("config"),
        &scratch.dir.join("data"),
        &scratch.receipts(),
    ] {
        fs::create_dir_all(d).unwrap();
    }
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&scratch.run, fs::Permissions::from_mode(0o700)).unwrap();

    // Stubs: services pull basic.target in by default, and a manager
    // without default.target does not come up.
    for target in [
        "default", "basic", "sysinit", "timers", "sockets", "paths", "shutdown", "exit",
    ] {
        fs::write(
            scratch.units.join(format!("{target}.target")),
            format!("[Unit]\nDescription=W13 scratch {target}\n"),
        )
        .unwrap();
    }

    for name in [WRITER, TICK] {
        let script = scratch.script(name);
        fs::write(
            scratch.units.join(format!("{name}.service")),
            format!(
                "[Service]\nType=oneshot\nExecStart=/bin/bash {}\n",
                script.display()
            ),
        )
        .unwrap();
    }
    // An idle unit that nothing references is garbage-collected after its
    // job, and `systemctl show` then reloads it with default values
    // (ConditionResult=no, a zero timestamp) whether or not it ran. The
    // pin, an ordinary active unit ordered after the writer, references
    // it, so its condition values stay readable. The timer pins its own
    // service.
    fs::write(
        scratch.units.join(format!("{PIN}.service")),
        format!("[Unit]\nAfter={WRITER}.service\n[Service]\nType=oneshot\nRemainAfterExit=yes\nExecStart=/bin/true\n"),
    )
    .unwrap();
    fs::write(
        scratch.units.join(format!("{TICK}.timer")),
        "[Timer]\nOnCalendar=*-*-* *:*:*\nAccuracySec=1ms\n",
    )
    .unwrap();

    // Every client reaches the scratch manager only.
    std::env::set_var("XDG_RUNTIME_DIR", &scratch.run);
    std::env::remove_var("DBUS_SESSION_BUS_ADDRESS");

    // The cgroup takes the scratch directory's unique name. Exclusive: an
    // existing cgroup of that name is not ours to use or remove.
    let cgroup = own_cgroup().join(scratch.dir.file_name().unwrap());
    fs::create_dir(&cgroup).unwrap_or_else(|error| {
        panic!(
            "cannot make the scratch cgroup {}: {error}",
            cgroup.display()
        )
    });
    scratch.cgroup = Some(cgroup.clone());
    let manager = Command::new("/bin/sh")
        .arg("-c")
        .arg(r#"echo $$ > "$W13_CGROUP/cgroup.procs" && exec /usr/lib/systemd/systemd --user"#)
        .env_clear()
        .env("W13_CGROUP", &cgroup)
        .env("HOME", &scratch.dir)
        .env("PATH", "/usr/bin:/bin")
        .env("XDG_RUNTIME_DIR", &scratch.run)
        .env("XDG_CONFIG_HOME", scratch.dir.join("config"))
        .env("XDG_DATA_HOME", scratch.dir.join("data"))
        .env("SYSTEMD_UNIT_PATH", &scratch.units)
        .env("SYSTEMD_LOG_TARGET", "console")
        .stdin(Stdio::null())
        .stdout(fs::File::create(scratch.dir.join("manager.log")).unwrap())
        .stderr(fs::File::create(scratch.dir.join("manager.err")).unwrap())
        .spawn()
        .expect("start a scratch systemd --user");
    scratch.manager = Some(manager);
    scratch.wait_answering();

    // Refuse to go on unless the manager we reach is the scratch one.
    let path = scratch.show("", "UnitPath");
    assert_eq!(
        path,
        scratch.units.display().to_string(),
        "the manager reached is not the scratch manager"
    );
    scratch
}

#[test]
#[ignore = "needs systemd and a writable own cgroup; run with --ignored"]
fn the_hold_holds() {
    let s = setup();
    fs::write(&s.marker, "").unwrap();
    install_holds(&s);
    let (ok, text) = s.systemctl(&["daemon-reload"]);
    assert!(ok, "daemon-reload: {text}");

    let held = |s: &Scratch, round: &str, tick_after: u64| -> u64 {
        s.start(&format!("{WRITER}.service"));
        s.assert_held(WRITER, round);
        assert_eq!(
            s.show(&format!("{WRITER}.service"), "ActiveState"),
            "inactive"
        );

        let tick = s.wait_tick(tick_after);
        s.assert_held(TICK, round);

        s.spawn_held(&format!("spawn-w13-{round}"));
        s.spawn(&format!("{CONTROL}-{round}"));
        s.wait_receipt(&format!("{CONTROL}-{round}"));
        tick
    };

    s.start(&format!("{PIN}.service"));
    s.start(&format!("{TICK}.timer"));
    let tick = held(&s, "before", 0);

    let pid = s.manager.as_ref().unwrap().id();
    let (ok, text) = s.systemctl(&["daemon-reexec"]);
    assert!(ok, "daemon-reexec: {text}");
    s.wait_answering();
    let cmdline = fs::read_to_string(format!("/proc/{pid}/cmdline")).unwrap();
    assert!(
        cmdline.contains("--deserialize"),
        "the manager did not re-execute: {cmdline:?}"
    );

    held(&s, "after", tick);

    // Give anything that was wrongly started time to write.
    sleep(Duration::from_secs(2));
    for name in [WRITER, TICK, "spawn-w13-before", "spawn-w13-after"] {
        assert_eq!(s.receipt(name), None, "{name} ran under the hold");
    }

    // Lift the marker: each runs.
    fs::remove_file(&s.marker).unwrap();
    s.start(&format!("{WRITER}.service"));
    assert_eq!(s.wait_receipt(WRITER), format!("{WRITER} main\n"));
    let tick = s.wait_tick(tick);
    let _ = tick;
    assert!(s.wait_receipt(TICK).starts_with(&format!("{TICK} main\n")));
    s.spawn("spawn-w13-lifted");
    assert!(s
        .wait_receipt("spawn-w13-lifted")
        .starts_with("spawn-w13-lifted main\n"));
    eprintln!("W13: held before and after daemon-reexec; ran once lifted");
}

/// Goal 834573cf: under the hold, `systemd-run --collect` exits 0 for a
/// `spawn-` unit and the unit is gone by the time it returns, so the
/// launcher has to look. Both the run and its `-next` waiter report "did not
/// start", and a transient unit outside the prefix still starts beside them
/// (the control); lifted, both start.
#[test]
#[ignore = "needs systemd and a writable own cgroup; run with --ignored"]
fn a_held_spawn_unit_is_reported_as_not_started() {
    let s = setup();
    fs::write(&s.marker, "").unwrap();
    install_holds(&s);
    let (ok, text) = s.systemctl(&["daemon-reload"]);
    assert!(ok, "daemon-reload: {text}");

    s.spawn_held("spawn-held-run");
    match s.try_waiter("spawn-held-run-next") {
        Ok(()) => panic!("the held waiter was reported started"),
        Err(error) => assert!(error.contains("did not start"), "{error}"),
    }
    s.spawn(&format!("{CONTROL}-held"));
    s.wait_receipt(&format!("{CONTROL}-held"));
    sleep(Duration::from_secs(1));
    for name in ["spawn-held-run", "spawn-held-run-next"] {
        assert_eq!(s.receipt(name), None, "{name} ran under the hold");
    }

    fs::remove_file(&s.marker).unwrap();
    s.spawn("spawn-lifted-run");
    assert!(s
        .wait_receipt("spawn-lifted-run")
        .starts_with("spawn-lifted-run main\n"));
    s.try_waiter("spawn-lifted-run-next")
        .unwrap_or_else(|error| panic!("the lifted waiter: {error}"));
    assert!(s
        .wait_receipt("spawn-lifted-run-next")
        .starts_with("spawn-lifted-run-next next\n"));
}
