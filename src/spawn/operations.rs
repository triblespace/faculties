//! Spawn operations: launch a task zooid, settle its end, read what happened.
//!
//! A launch touches four things in order. Relations gives the zooid its
//! persona (refusing while a live one has the name), the opening context is
//! rendered, the unit is started through a [`Launcher`], and only then is the
//! spawn and its run published, so a launch that never started leaves no run
//! behind. The unit is pinned to every collection route the launch resolved,
//! so the zooid and its settlement read and write where the run was recorded.
//!
//! Settlement, the unit's stop-post step, records the end on the run,
//! messages the spawner as the zooid, and only then retires the persona: a
//! persona retired before its message went out could never send it. A failed
//! step is recorded on the run and the persona stays live, so settlement can
//! simply be run again. It is idempotent: an end already recorded is not
//! recorded twice, and a spawner already messaged is not messaged again.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use anybytes::View;
use anyhow::{anyhow, bail, ensure, Context, Result};
use hifitime::Epoch;
use triblespace::core::collection::CollectionHandle;
#[cfg(test)]
use triblespace::core::collection::CollectionStoreExt;
use triblespace::core::metadata;
use triblespace::core::repo::{BlobStoreGet, SnapshotSource, StorageFlush};
use triblespace::prelude::*;

use super::cover::{self, CoverRecord, MISTRAL_CONTEXT_TOKENS, PLAIN_MEMORY_CHARS};
use super::hosted;
use super::{Exit, HostKey, IntervalValue, Reported, RunFacts, ScriptFacts, TextHandle};
use crate::goals::{Goals, NoteOptions};
use crate::orient::WakeTint;
use crate::out::{Out, Part};
use crate::relations::{ProfileInput, Relations};
use crate::schemas::archive::archive as archive_attrs;
use crate::schemas::imagine::imagine as imagine_attrs;
use crate::schemas::quota::quota as quota_attrs;
use crate::schemas::spawn::{
    spawn as attrs, DEFAULT_SCOPE_ID, KIND_OUTCOME, KIND_REQUEST, KIND_RUN, KIND_SPAWN,
    OUTCOME_ACCEPTED, OUTCOME_REFUSED, OUTCOME_RUNNING, OUTCOME_TERMINAL, TAG_COMPACTED_RUN,
    TAG_CONTEXT_FULL_RUN, TAG_HOOK_ENDED_TURN_RUN, TAG_LIMIT_ENDED_RUN, TAG_PARENT_OWNED_RUN,
    TAG_PARENT_STOPPED_RUN, TAG_PROVIDER_ERROR_RUN, TAG_RESIDENT_RUN, TAG_STOPPED_UNEXITED_RUN,
    TAG_TASK_UNFINISHED_RUN,
};
use crate::storage::{AcquiringReader, FactArchive, FacultySnapshot, Storage};

/// Starts a unit and reports its state. The systemd implementation is
/// [`SystemdLauncher`]; tests substitute their own.
pub trait Launcher: Send + Sync {
    /// Start the unit and return once systemd has accepted it.
    fn start(&self, unit: &UnitSpec) -> Result<()>;
    /// Start the waiter that starts a resident's next context, and return once
    /// systemd has accepted it.
    fn start_waiter(&self, waiter: &WaiterSpec) -> Result<()>;
    /// systemd's `ActiveState` for the unit. A collected unit that has ended
    /// reads `inactive`.
    fn state(&self, unit: &str) -> Result<String>;
    /// Ask for the unit to be stopped, and return once systemd has queued
    /// the stop (not once it is done): a unit may ask this of itself.
    fn stop(&self, unit: &str) -> Result<()>;
}

/// Whether an `ActiveState` means the unit has not finished yet. A unit in
/// its stop-post step is `deactivating`: settlement is still running.
pub fn is_running(state: &str) -> bool {
    matches!(
        state.trim(),
        "active" | "activating" | "deactivating" | "reloading" | "refreshing"
    )
}

/// One transient unit: the script run twice, once as the zooid and once
/// with `settle` as its stop-post step.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UnitSpec {
    pub unit: String,
    pub workdir: PathBuf,
    pub script: PathBuf,
    pub log: PathBuf,
    pub memory_max: String,
    /// `RuntimeMaxSec`, when the unit has a runtime limit. Only local units
    /// have one ([`LaunchConfig::local_max_runtime`]).
    pub runtime_max: Option<u64>,
    /// Stop the unit by interrupting its main process (`KillSignal=SIGINT`,
    /// `KillMode=mixed`): a local zooid lives in Drive's loop, which ends
    /// on SIGINT after its ordinary teardown. Any stop, its runtime limit
    /// included, is then that end; the rest of the unit goes after it.
    pub interrupt: bool,
}

impl UnitSpec {
    /// The file this unit's `ExecStartPre` touches: see [`started_mark`].
    pub fn started_mark(&self) -> PathBuf {
        started_mark(&self.log, &self.unit)
    }

    /// The `systemd-run` arguments that start this unit.
    pub fn systemd_run_args(&self) -> Vec<String> {
        let script = self.script.display().to_string();
        let log = self.log.display().to_string();
        let mut args = vec![
            "--user".to_owned(),
            "--unit".to_owned(),
            self.unit.clone(),
            "--collect".to_owned(),
            "--quiet".to_owned(),
            "-p".to_owned(),
            format!("MemoryMax={}", self.memory_max),
            "-p".to_owned(),
            // Settlement opens the pile and publishes three times.
            "TimeoutStopSec=15min".to_owned(),
            "-p".to_owned(),
            format!("WorkingDirectory={}", self.workdir.display()),
            "-p".to_owned(),
            format!("StandardOutput=append:{log}"),
            "-p".to_owned(),
            format!("StandardError=append:{log}"),
            "-p".to_owned(),
            format!("ExecStopPost=/bin/bash {script} settle"),
            "-p".to_owned(),
            format!(
                "ExecStartPre=/usr/bin/touch {}",
                exec_word(&self.started_mark())
            ),
        ];
        if let Some(seconds) = self.runtime_max {
            // Settlement runs after the limit fires: ExecStopPost is not
            // counted against RuntimeMaxSec.
            args.extend(["-p".to_owned(), format!("RuntimeMaxSec={seconds}")]);
        }
        if self.interrupt {
            // TimeoutStopSec above bounds the teardown before SIGKILL.
            // A local zooid's shell sandbox (playground's bubblewrap) needs a
            // delegated cgroup: the unit's own processes live in its
            // `supervisor` subgroup, so the unit's cgroup has no processes of
            // its own and can hand cpu, memory and pids to the sandbox's
            // groups beside it.
            args.extend([
                "-p".to_owned(),
                "KillSignal=SIGINT".to_owned(),
                "-p".to_owned(),
                "KillMode=mixed".to_owned(),
                "-p".to_owned(),
                "Delegate=cpu memory pids".to_owned(),
                "-p".to_owned(),
                "DelegateSubgroup=supervisor".to_owned(),
            ]);
        }
        args.extend(["--".to_owned(), "/bin/bash".to_owned(), script]);
        args
    }
}

/// The unit settlement starts when a resident's context ended at its limit:
/// the ended context's own script run as `next`, so it has exactly that unit's
/// routes, pile, key and PATH, never the user manager's. It waits for the
/// ended unit to be gone, then starts the next context ([`Spawn::next_context`]).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WaiterSpec {
    pub unit: String,
    pub workdir: PathBuf,
    pub script: PathBuf,
    pub log: PathBuf,
}

impl WaiterSpec {
    /// The file the waiter's `ExecStartPre` touches: see [`started_mark`].
    pub fn started_mark(&self) -> PathBuf {
        started_mark(&self.log, &self.unit)
    }

    /// The `systemd-run` arguments that start the waiter.
    pub fn systemd_run_args(&self) -> Vec<String> {
        let log = self.log.display().to_string();
        vec![
            "--user".to_owned(),
            "--unit".to_owned(),
            self.unit.clone(),
            "--collect".to_owned(),
            "--quiet".to_owned(),
            "-p".to_owned(),
            format!("WorkingDirectory={}", self.workdir.display()),
            "-p".to_owned(),
            format!("StandardOutput=append:{log}"),
            "-p".to_owned(),
            format!("StandardError=append:{log}"),
            "-p".to_owned(),
            format!(
                "ExecStartPre=/usr/bin/touch {}",
                exec_word(&self.started_mark())
            ),
            "--".to_owned(),
            "/bin/bash".to_owned(),
            self.script.display().to_string(),
            "next".to_owned(),
        ]
    }
}

/// The mark a unit's `ExecStartPre` leaves beside its log, so a start can be
/// shown to have happened.
///
/// `systemd-run` exits 0 for a unit whose start condition failed (a cutover
/// hold's `ConditionPathExists=!` drop-in on `spawn-`): its start job ends
/// "done" and nothing runs. With `--collect` such a unit is gone by the time
/// `systemd-run` returns, and so is a unit that ran and exited at once: an
/// unloaded unit reads `ConditionResult=no` with a zero timestamp either way.
/// `ExecStartPre` runs only once the conditions have passed, and the start job
/// `systemd-run` waits for ends only after it, so the mark exists when
/// `systemd-run` returns exactly when the unit started (goal 834573cf).
///
/// The unit touches it in its own `WorkingDirectory`, so the mark is made
/// absolute here, against the caller's directory, the one `systemd-run`
/// resolves the log against.
pub fn started_mark(log: &Path, unit: &str) -> PathBuf {
    let mut mark = std::path::absolute(log)
        .unwrap_or_else(|_| log.to_path_buf())
        .into_os_string();
    mark.push(format!(".{unit}.started"));
    PathBuf::from(mark)
}

/// A path as one word of a transient unit's Exec line: double-quoted, the
/// quote and backslash escaped, and `$` doubled so variable expansion leaves
/// it alone. `%` stays: systemd expands no specifiers in a transient unit's
/// properties (on a scratch manager, systemd 255, `%%` reached the command
/// as `%%`).
fn exec_word(path: &Path) -> String {
    let mut word = String::from('"');
    for c in path.display().to_string().chars() {
        match c {
            '"' => word.push_str("\\\""),
            '\\' => word.push_str("\\\\"),
            '$' => word.push_str("$$"),
            c => word.push(c),
        }
    }
    word.push('"');
    word
}

/// Start a transient unit with `systemd-run`, and return only once its
/// [`started_mark`] shows it started. The mark is removed before and after.
fn start_transient(unit: &str, args: &[String], mark: &Path) -> Result<()> {
    let clear = |mark: &Path| match std::fs::remove_file(mark) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("remove {}", mark.display())),
    };
    clear(mark)?;
    let status = Command::new("systemd-run")
        .args(args)
        .status()
        .context("run systemd-run")?;
    if !status.success() {
        bail!("systemd-run refused unit {unit}: {status}");
    }
    if clear(mark)? {
        return Ok(());
    }
    let shown = Command::new("systemctl")
        .args(["--user", "show", "-p", "LoadState", "-p", "ConditionResult"])
        .args(["-p", "ConditionTimestampMonotonic", unit])
        .output()
        .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
        .unwrap_or_default();
    bail!("{}", not_started(unit, &shown))
}

/// Why a unit that `systemd-run` accepted did not start, from its
/// `systemctl show` properties: held, when its failed condition can still be
/// read; otherwise gone, which a held unit under `--collect` is too.
fn not_started(unit: &str, shown: &str) -> String {
    let property = |name: &str| {
        shown
            .lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix('='))
            .unwrap_or("")
    };
    let checked = !matches!(property("ConditionTimestampMonotonic"), "" | "0");
    if property("LoadState") == "loaded" && checked && property("ConditionResult") == "no" {
        format!(
            "{unit} did not start: it was held, a start condition failed; systemd-run exited 0 \
             and nothing ran"
        )
    } else {
        format!(
            "{unit} did not start: systemd-run exited 0, but its start never ran (no ExecStartPre \
             mark) and the unit is gone (LoadState={}); a failed start condition, such as a \
             cutover hold, does this, so it is most likely held",
            match property("LoadState") {
                "" => "unknown",
                state => state,
            }
        )
    }
}

/// `systemd-run --user` and `systemctl --user`.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemdLauncher;

impl Launcher for SystemdLauncher {
    fn start(&self, unit: &UnitSpec) -> Result<()> {
        start_transient(&unit.unit, &unit.systemd_run_args(), &unit.started_mark())
    }

    fn start_waiter(&self, waiter: &WaiterSpec) -> Result<()> {
        start_transient(
            &waiter.unit,
            &waiter.systemd_run_args(),
            &waiter.started_mark(),
        )
    }

    fn state(&self, unit: &str) -> Result<String> {
        let output = Command::new("systemctl")
            .args(["--user", "show", "-p", "ActiveState", "--value", unit])
            .output()
            .context("run systemctl")?;
        if !output.status.success() {
            bail!(
                "systemctl could not read {unit}: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }

    fn stop(&self, unit: &str) -> Result<()> {
        // `--no-block`: the caller may be in the unit, and the stop ends it.
        // The stop is the unit's ordinary one: SIGTERM to all of it,
        // `TimeoutStopSec` before SIGKILL, then the stop-post settlement.
        let status = Command::new("systemctl")
            .args(["--user", "stop", "--no-block", unit])
            .status()
            .context("run systemctl")?;
        if !status.success() {
            bail!("systemctl refused to stop {unit}: {status}");
        }
        Ok(())
    }
}

/// Renders the pile-derived part of the opening context.
pub trait Renderer: Send + Sync {
    /// Scores the memory cover's recollections against a topic. Its own
    /// step, so a launch can tell a tint that failed from a wake that did.
    fn tint(&self, storage: &Storage, about: &str) -> Result<WakeTint>;
    /// Render one wake. `memory_chars` is the journal's budget. Supplemental
    /// Knowledge readings have their own allowance. Zero measures the fixed
    /// sections for cover sizing.
    /// A wake without a tint carries the complete standing beliefs.
    /// `preferred_author` is the zooid whose own memories and knowledge a
    /// successor context's wake prefers (JP, 29 Nov: "tinted towards that
    /// previous zooid"): `Some` only for a resident's next context, `None`
    /// for every first wake and every task cover. A preference, never a cut.
    fn wake(
        &self,
        storage: &Storage,
        tint: Option<&WakeTint>,
        memory_chars: usize,
        preferred_author: Option<Id>,
    ) -> Result<String>;
}

/// The tint through the Memory library and the wake through Orient's, on
/// the caller's storage.
#[derive(Clone, Copy, Debug, Default)]
pub struct LibraryRenderer;

impl Renderer for LibraryRenderer {
    fn tint(&self, storage: &Storage, about: &str) -> Result<WakeTint> {
        Ok(crate::orient::Orient::with_storage(storage.clone()).topic(about, PLAIN_MEMORY_CHARS))
    }

    fn wake(
        &self,
        storage: &Storage,
        tint: Option<&WakeTint>,
        memory_chars: usize,
        preferred_author: Option<Id>,
    ) -> Result<String> {
        let orient = crate::orient::Orient::with_storage(storage.clone());
        let mut text = String::new();
        let mut collect = |part: Part| {
            if let Part::Text { text: part } = part {
                text.push_str(&part);
            }
            Ok(())
        };
        // The launch selects recall without recording a presentation.
        orient.wake_unpresented(
            None,
            &crate::orient::WakeOptions {
                chars: memory_chars,
                tint: tint.cloned(),
                preferred_author,
                ..Default::default()
            },
            &mut Out::new(&mut collect),
        )?;
        Ok(text)
    }
}

/// Validate an additional hosted MCP server name so it is safe across all
/// harness configs (Claude `mcp__<server>__`, Codex TOML bare keys, Vibe TOML,
/// Agy per-server directories, shell `case` labels, and credential filenames).
pub fn validate_mcp_server_name(name: &str) -> Result<()> {
    if name.is_empty() || name.len() > 48 {
        bail!(
            "hosted MCP server name {:?} must be 1..=48 ASCII characters",
            name
        );
    }
    let bytes = name.as_bytes();
    if !bytes[0].is_ascii_alphanumeric() {
        bail!(
            "hosted MCP server name {:?} must start with an ASCII letter or digit",
            name
        );
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        bail!(
            "hosted MCP server name {:?} may contain only ASCII letters, digits, '-' and '_'",
            name
        );
    }
    if name.eq_ignore_ascii_case("faculties") {
        bail!(
            "hosted MCP server name {:?} is reserved for the primary workspace",
            name
        );
    }
    Ok(())
}

/// Hosted MCP bridge configuration supplied by the Erlkönig node that parents
/// a run. When present, the unit script's `mcp` branch execs this bridge with
/// a per-run credential path (`<credential_dir>/<name>-<run:x>.mcp-token`)
/// instead of starting a standalone `faculties mcp` process. Additional named
/// workspace connections in `extra_servers` mount alongside `"faculties"` and
/// read `<credential_dir>/<name>-<run:x>-<server>.mcp-token`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostedMcp {
    /// Absolute path to the `erlkonig` executable.
    pub program: PathBuf,
    /// Exact loopback HTTP root URL of the hosting owner (`http://127.0.0.1:PORT/`).
    pub url: String,
    /// Private directory where the hosting owner writes `<name>-<run:x>.mcp-token`.
    pub credential_dir: PathBuf,
    /// Additional workspace-scoped MCP server names mounted beside `"faculties"`.
    pub extra_servers: Vec<String>,
}

impl HostedMcp {
    /// Exact credential file path bound to one committed run's primary server.
    pub fn credential_path(&self, name: &str, run: Id) -> PathBuf {
        self.credential_dir
            .join(format!("{name}-{run:x}.mcp-token"))
    }

    /// Exact credential file path bound to one additional named MCP server.
    pub fn server_credential_path(&self, name: &str, run: Id, server: &str) -> PathBuf {
        self.credential_dir
            .join(format!("{name}-{run:x}-{server}.mcp-token"))
    }

    pub(crate) fn validate(&self) -> Result<()> {
        use std::net::SocketAddr;
        use std::os::unix::fs::PermissionsExt as _;
        if !self.program.is_absolute() {
            bail!(
                "hosted MCP bridge {} must be an absolute executable path",
                self.program.display()
            );
        }
        let ok_exec = std::fs::metadata(&self.program)
            .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
            .unwrap_or(false);
        if !ok_exec {
            bail!(
                "hosted MCP bridge {} is not an executable file; nothing was started",
                self.program.display()
            );
        }
        super::require_shell_path("hosted MCP bridge", &self.program.display().to_string())?;
        let loopback = self
            .url
            .strip_prefix("http://")
            .and_then(|s| s.strip_suffix('/'))
            .and_then(|s| s.parse::<SocketAddr>().ok())
            .filter(|a| a.ip().is_loopback() && a.port() != 0)
            .filter(|a| format!("http://{a}/") == self.url)
            .is_some();
        if !loopback {
            bail!(
                "hosted MCP URL {:?} must be an exact loopback HTTP root URL",
                self.url
            );
        }
        super::require_unit_safe("hosted MCP url", &self.url)?;
        if !self.credential_dir.is_absolute() {
            bail!(
                "hosted MCP credential directory {} must be absolute",
                self.credential_dir.display()
            );
        }
        super::require_shell_path(
            "hosted MCP credential dir",
            &self.credential_dir.display().to_string(),
        )?;
        let mut seen = std::collections::BTreeSet::new();
        for server in &self.extra_servers {
            validate_mcp_server_name(server)?;
            let lower = server.to_ascii_lowercase();
            if !seen.insert(lower) {
                bail!("duplicate hosted MCP server name {:?}", server);
            }
        }
        Ok(())
    }
}

/// Where a zooid's files live and what its unit runs.
#[derive(Clone, Debug)]
pub struct LaunchConfig {
    /// Prompt, script, report and log, one set per zooid name.
    pub state_dir: PathBuf,
    pub claude: PathBuf,
    /// The model claude zooids are told to use.
    pub model: String,
    /// The codex command, for `--provider codex`.
    pub codex: PathBuf,
    /// The model codex zooids are told to use (`codex -m`). `None` names
    /// none: codex then picks its own default, and the run records that no
    /// model was configured rather than a model it cannot know.
    pub codex_model: Option<String>,
    /// The raw context window codex zooids ask codex for, from
    /// `SPAWN_CODEX_CONTEXT_WINDOW` (`model_context_window` in the thread's
    /// configuration). `None` asks for none: codex uses its catalog's
    /// default window. A host setting, not a zooid's wish: codex honours it
    /// only up to the `max_context_window` the login's catalog lists, and
    /// reports the effective window it then uses.
    pub codex_context_window: Option<u64>,
    /// The files codex keeps this host's logins in, outside any run, the
    /// first being the one `--provider codex` runs on. A codex run gets its
    /// own `CODEX_HOME` holding only a link to one of them, so it reads none
    /// of the ambient configuration (MCP servers, hook trust, model). Each
    /// login names the account it draws on ([`login_account`]), which is how
    /// `auto` scores accounts rather than providers ([`LaunchConfig::offers`]).
    /// Empty links nothing, for a codex that authenticates from its
    /// environment.
    pub codex_auth: Vec<PathBuf>,
    /// The `vibe` command, for `--provider mistral`.
    pub vibe: PathBuf,
    /// The model mistral zooids run. The per-run vibe configuration prices
    /// it at [`MISTRAL_INPUT_PRICE`] and [`MISTRAL_OUTPUT_PRICE`], which are
    /// Large 4's, so this is not overridable from the environment.
    pub mistral_model: String,
    /// The exact Secrets version holding the Mistral API key. The unit reads
    /// it with `secrets get` just before vibe starts; it is never written to
    /// the prompt, a configuration file or a log. `SPAWN_MISTRAL_KEY_SECRET`
    /// overrides it.
    pub mistral_key_secret: String,
    /// The most one mistral run may spend, in US dollars (`vibe --max-price`,
    /// by vibe's own estimate from the configured prices).
    /// `SPAWN_MISTRAL_MAX_PRICE` overrides it.
    pub mistral_max_price: f64,
    /// The `agy` command (the Antigravity CLI), for `--provider agy`.
    /// `SPAWN_AGY` overrides it.
    pub agy: PathBuf,
    /// The model agy zooids are told to use (`agy --model`). `None` names
    /// none: agy runs its own default, and the run says so.
    /// `SPAWN_AGY_MODEL` sets it.
    pub agy_model: Option<String>,
    /// agy's login file, outside any run. Each agy zooid's own home links
    /// it, so a token one agy refreshes is the one every agy here reads.
    /// `None` links nothing. `SPAWN_AGY_TOKEN` overrides it.
    pub agy_token: Option<PathBuf>,
    /// The context window an agy zooid's context is measured against, in
    /// tokens ([`super::agy::DEFAULT_WINDOW`]). `SPAWN_AGY_WINDOW` overrides it.
    pub agy_window: u64,
    /// The percent of its window past which a fed Claude's context ends
    /// after its turn ([`super::claude_feed::DEFAULT_CONTEXT_PERCENT`]).
    /// `SPAWN_CLAUDE_CONTEXT_PERCENT` overrides it.
    pub claude_context_percent: u8,
    /// A file holding one line: the opaque digest naming the Claude account
    /// (the interactive status line's `claude-account.sha256`). A fed
    /// Claude's feeder records the quota readings its run reports under it
    /// ([`super::claude_feed::RateLimit`]). Missing, empty or `None`, it
    /// records nothing rather than invent an account.
    /// `SPAWN_CLAUDE_QUOTA_ACCOUNT` overrides it.
    pub claude_quota_account: Option<PathBuf>,
    /// The home directory whose entries an agy zooid's own home links, so
    /// `~` still finds its tools.
    pub real_home: PathBuf,
    /// The command the unit reads secrets with, found on `path` inside it.
    pub secrets: String,
    /// The colony's routes file. The unit sources it for what the launch
    /// did not resolve itself, and a launch refuses while it names a route
    /// the launch lacks.
    pub colony_env: Option<PathBuf>,
    pub path: String,
    /// The directory of the build that launched the zooid, put first on
    /// `path` by [`Self::own_build_first`]; `None` when nothing was put
    /// there. A next context is started on the PATH without it first
    /// ([`Self::next_context_path`]).
    pub own_build: Option<String>,
    /// A node parents what this configuration launches (contract v0,
    /// [`parent`]): a launch records its run as the node's and starts
    /// nothing, returning the process for the node to start
    /// ([`Launched::child`]). Off for every launch through a launcher.
    pub parent_owned: bool,
    pub memory_max: String,
    /// The command settlement runs, found on `path` inside the unit.
    pub spawn: String,
    /// Optional fixed leading arguments inserted after `spawn` (for example
    /// `["zooid"]` when `spawn` is a self-hosted `erlkonig` executable).
    pub spawn_args: Vec<String>,
    /// The `faculties` binary each zooid's own MCP server runs. A relative
    /// name is resolved on `path` at launch, so the unit names an absolute
    /// file.
    pub faculties: PathBuf,
    /// When `Some`, a hosted zooid routes MCP through the hosting Erlkönig
    /// owner's loopback endpoint with a per-run credential instead of starting
    /// a standalone `faculties mcp` process. Provisioning errors fail closed
    /// without falling back to standalone `faculties mcp`.
    pub hosted_mcp: Option<HostedMcp>,
    /// The local executor, for `--provider local`: an argv template whose
    /// words may hold [`LOCAL_PLACEHOLDERS`]. `None` means this host has
    /// none, and local is refused. `SPAWN_LOCAL_EXECUTOR` sets it.
    pub local: Option<Vec<String>>,
    /// The longest a local unit may run, in seconds: its `RuntimeMaxSec`.
    /// `None` is no limit. Units of other providers never get one.
    /// `SPAWN_LOCAL_MAX_RUNTIME` sets it.
    pub local_max_runtime: Option<u64>,
    /// Optional cgroup MemoryMax for a local executor, set by SPAWN_LOCAL_MEMORY_MAX.
    /// Device allocations must be admitted separately.
    pub local_memory_max: Option<String>,
    /// codex's model catalog (`models_cache.json` of the ambient codex
    /// home), read for a `--cover` launch's window when a codex model is
    /// named. `None` reads none.
    pub codex_models: Option<PathBuf>,
    /// claude's session transcripts (`~/.claude/projects`), read at
    /// settlement for the first model call's input tokens. `None` reads none.
    pub claude_projects: Option<PathBuf>,
}

/// The placeholders a local executor template may name, each replaced inside
/// a word: the prompt file (also the executor's stdin), the message file it
/// may write the zooid's closing words to, the zooid's name, the effort, the
/// unit script, which run as `{script} mcp` is the zooid's own faculties MCP
/// server, and the unit's
/// runtime limit in seconds (`SPAWN_LOCAL_MAX_RUNTIME`), which a template
/// may name only when the limit is set, and the archived node the zooid's
/// history ends at (32 hex digits), or nothing when it has none: a template
/// that names `{resume}` makes the launch look the zooid up in the archive,
/// and a lookup that refuses fails the launch. `{brief}` is a file holding
/// the zooid's first input without the wake (who she is and the brief), for
/// an executor that reads its own wake, as Drive does; `{spawner}` is the
/// spawning persona's label.
pub const LOCAL_PLACEHOLDERS: [&str; 9] = [
    "{prompt}",
    "{message}",
    "{name}",
    "{effort}",
    "{script}",
    "{runtime}",
    "{resume}",
    "{brief}",
    "{spawner}",
];

/// Why a template that names `{runtime}` cannot run without a limit.
const RUNTIME_UNSET: &str = "SPAWN_LOCAL_EXECUTOR names {runtime}, but SPAWN_LOCAL_MAX_RUNTIME \
     is unset, so the unit has no runtime limit to pass on. Nothing was started";

/// What to do when a host has no local executor.
const LOCAL_UNCONFIGURED: &str = "no local executor is configured on this host. Set \
     SPAWN_LOCAL_EXECUTOR to its argv template, words separated by whitespace, with {prompt}, \
     {message}, {name}, {effort}, {script}, {runtime}, {resume}, {brief} and {spawner} replaced at launch; the executor reads the \
     prompt on stdin and may write the zooid's closing message to {message}. Nothing falls back \
     to a hosted model";

/// A local executor template from `SPAWN_LOCAL_EXECUTOR`: whitespace
/// separates words, and there is no quoting (a wrapper script holds anything
/// more). Every `{...}` must be one of [`LOCAL_PLACEHOLDERS`]. None is
/// required: a closing message is optional, so a template that names no
/// `{message}` only means its runs never leave one.
fn parse_local_executor(template: &str) -> Result<Vec<String>> {
    let words: Vec<String> = template.split_whitespace().map(str::to_owned).collect();
    if words.is_empty() {
        bail!("SPAWN_LOCAL_EXECUTOR is empty");
    }
    for word in &words {
        let mut rest = word.as_str();
        while let Some(open) = rest.find('{') {
            let Some(close) = rest[open..].find('}') else {
                bail!("SPAWN_LOCAL_EXECUTOR word {word:?} has an unclosed {{");
            };
            let placeholder = &rest[open..open + close + 1];
            if !LOCAL_PLACEHOLDERS.contains(&placeholder) {
                bail!(
                    "SPAWN_LOCAL_EXECUTOR names {placeholder}, which is not one of {}",
                    LOCAL_PLACEHOLDERS.join(", ")
                );
            }
            rest = &rest[open + close + 1..];
        }
    }
    Ok(words)
}

/// Whether a local executor template names `{runtime}`.
fn names_runtime(template: &[String]) -> bool {
    template.iter().any(|word| word.contains("{runtime}"))
}

/// Whether a local executor template names `{resume}`.
fn names_resume(template: &[String]) -> bool {
    template.iter().any(|word| word.contains("{resume}"))
}

impl LaunchConfig {
    /// Sky's layout under one home directory: the pinned claude build,
    /// `worker-unit.sh`'s PATH, and the colony routes file.
    pub fn under_home(home: &Path) -> Self {
        let pinned = home.join(".local/share/claude/versions/2.1.312");
        let path = [".local/bin", "bin", ".cargo/bin"]
            .iter()
            .map(|dir| home.join(dir).display().to_string())
            .chain(["/usr/local/bin", "/usr/bin", "/bin"].map(str::to_owned))
            .collect::<Vec<_>>()
            .join(":");
        Self {
            state_dir: home.join(".local/state/spawn"),
            claude: if pinned.exists() {
                pinned
            } else {
                PathBuf::from("claude")
            },
            model: "claude-opus-5-5".to_owned(),
            codex: PathBuf::from("codex"),
            codex_model: None,
            codex_context_window: None,
            codex_auth: vec![home.join(".codex/auth.json")],
            vibe: PathBuf::from("vibe"),
            mistral_model: "mistral-large-4".to_owned(),
            mistral_key_secret: "c2c7b31676a61315928103941b04d487".to_owned(),
            mistral_max_price: 2.0,
            agy: PathBuf::from("agy"),
            agy_model: None,
            agy_token: Some(home.join(super::agy::TOKEN_FILE)),
            agy_window: super::agy::DEFAULT_WINDOW,
            claude_context_percent: super::claude_feed::DEFAULT_CONTEXT_PERCENT,
            claude_quota_account: Some(home.join(".config/triblespace/claude-account.sha256")),
            real_home: home.to_path_buf(),
            secrets: "secrets".to_owned(),
            colony_env: Some(home.join(".config/triblespace/faculty-collections.env")),
            path,
            own_build: None,
            parent_owned: false,
            memory_max: "24G".to_owned(),
            spawn: "zooid".to_owned(),
            spawn_args: Vec::new(),
            faculties: PathBuf::from("faculties"),
            hosted_mcp: None,
            local: None,
            local_max_runtime: None,
            local_memory_max: None,
            codex_models: Some(home.join(".codex/models_cache.json")),
            claude_projects: Some(home.join(".claude/projects")),
        }
    }

    /// [`Self::under_home`] for `$HOME`, read when a frontend calls this,
    /// with the overrides [`Self::override_from`] reads from the environment,
    /// and the directory of the running executable first on the zooid's PATH
    /// ([`Self::own_build_first`]).
    pub fn from_home_env() -> Result<Self> {
        let home = std::env::var_os("HOME").ok_or_else(|| anyhow!("HOME is not set"))?;
        let mut config = Self::under_home(Path::new(&home));
        config.override_from(|name| std::env::var(name).ok())?;
        if let Some(dir) = std::env::current_exe()
            .ok()
            .as_deref()
            .and_then(Path::parent)
        {
            config.own_build_first(dir);
        }
        Ok(config)
    }

    /// Put `dir`, the directory of the program launching the zooid, first on
    /// its PATH, so its settlement, inbox hook and `faculties` MCP server come
    /// from the same build that started it, not from whatever the host has
    /// installed. A release generation copied to a host without activating it
    /// (for example one whose installed tools predate `zooid`) then works as
    /// it is.
    fn own_build_first(&mut self, dir: &Path) {
        let dir = dir.display().to_string();
        if !self
            .path
            .split(':')
            .next()
            .is_some_and(|first| first == dir)
        {
            self.path = format!("{dir}:{}", self.path);
        }
        self.own_build = Some(dir);
    }

    /// The logins this host can run a hosted provider on, as `auto` and a
    /// provider-error rollover score them: one per codex login file, named by
    /// the account it holds ([`login_account`]), one for claude, named by
    /// [`Self::claude_account`] when the host has that file, and one for agy,
    /// whose login names no account here. A host without a codex login file
    /// offers codex once, on its ambient login.
    pub fn offers(&self) -> Vec<Offer> {
        let ambient = |provider| Offer {
            provider,
            account: None,
        };
        let mut offers = vec![Offer {
            provider: Provider::Claude,
            account: self.claude_account(),
        }];
        if self.codex_auth.is_empty() {
            offers.push(ambient(Provider::Codex));
        }
        offers.extend(self.codex_auth.iter().map(|login| Offer {
            provider: Provider::Codex,
            account: login_account(login),
        }));
        offers.push(ambient(Provider::Agy));
        offers
    }

    /// The subset of [`Self::offers`] this host can actually launch right now:
    /// the provider executable exists on this host, and any configured login
    /// file (`codex_auth` entries, or `agy_token` resolved via
    /// [`super::agy::resolve_token`]) exists. Shared by addressed demand,
    /// `auto`, and provider-error rollover; each caller keeps its own
    /// unknown-quota policy.
    pub fn runnable_offers(&self) -> Vec<Offer> {
        self.runnable_offers_with_skipped().0
    }

    pub(super) fn runnable_offers_with_skipped(&self) -> (Vec<Offer>, Vec<String>) {
        let mut runnable = Vec::new();
        let mut skipped = Vec::new();
        if self.executable(&self.claude).is_some() {
            runnable.push(Offer {
                provider: Provider::Claude,
                account: self.claude_account(),
            });
        } else {
            skipped.push("claude (executable not found)".to_owned());
        }
        if self.executable(&self.codex).is_some() {
            if self.codex_auth.is_empty() {
                runnable.push(Offer {
                    provider: Provider::Codex,
                    account: None,
                });
            } else {
                for login in &self.codex_auth {
                    if login.is_file() {
                        runnable.push(Offer {
                            provider: Provider::Codex,
                            account: login_account(login),
                        });
                    } else {
                        skipped.push(format!("codex (no login at {})", login.display()));
                    }
                }
            }
        } else {
            skipped.push("codex (executable not found)".to_owned());
        }
        if self.executable(&self.agy).is_some() {
            if self
                .agy_token
                .as_ref()
                .is_none_or(|token| super::agy::resolve_token(token).is_some())
            {
                runnable.push(Offer {
                    provider: Provider::Agy,
                    account: None,
                });
            } else {
                skipped.push("agy (no login)".to_owned());
            }
        } else {
            skipped.push("agy (executable not found)".to_owned());
        }
        (runnable, skipped)
    }

    /// The quota account this host's claude login draws on: the digest in
    /// [`Self::claude_quota_account`], the same one its fed runs record
    /// readings under. `None` when there is no such file or it is empty.
    pub fn claude_account(&self) -> Option<String> {
        let text = std::fs::read_to_string(self.claude_quota_account.as_ref()?).ok()?;
        let account = text.trim();
        (!account.is_empty()).then(|| account.to_owned())
    }

    /// The PATH a zooid's next context is started on: `path` with the
    /// launching build ([`Self::own_build`]) moved last. A next context is a
    /// new launch, so the host's installed `zooid` starts it and the new
    /// context then puts that build first, rather than the ended context's
    /// build carrying itself forward for ever. A host without an installed
    /// `zooid` still finds the launching build's.
    pub fn next_context_path(&self) -> String {
        let Some(own) = &self.own_build else {
            return self.path.clone();
        };
        self.path
            .split(':')
            .filter(|dir| dir != own)
            .chain([own.as_str()])
            .collect::<Vec<_>>()
            .join(":")
    }

    /// The codex model from `SPAWN_CODEX_MODEL`, the codex login files from
    /// `SPAWN_CODEX_AUTH` (several separated by `:`, the first the default), the vibe command from `SPAWN_VIBE`, the Mistral
    /// key's Secrets version from `SPAWN_MISTRAL_KEY_SECRET`, a mistral
    /// run's price cap from `SPAWN_MISTRAL_MAX_PRICE`, the local executor
    /// from `SPAWN_LOCAL_EXECUTOR`, and the local unit's limits from
    /// `SPAWN_LOCAL_MAX_RUNTIME` and `SPAWN_LOCAL_MEMORY_MAX`, when set. A price cap
    /// that is not a positive number, a malformed executor template and a
    /// runtime limit that is not a positive whole number of seconds are
    /// refused.
    fn override_from(&mut self, var: impl Fn(&str) -> Option<String>) -> Result<()> {
        let set = |name: &str| {
            var(name)
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        };
        self.codex_model = set("SPAWN_CODEX_MODEL");
        self.codex_context_window = match set("SPAWN_CODEX_CONTEXT_WINDOW") {
            None => None,
            // codex reads model_context_window as an i64 and refuses a
            // thread/start with anything larger.
            Some(window) => match window.parse::<i64>() {
                Ok(tokens) if tokens > 0 => Some(tokens as u64),
                _ => bail!(
                    "SPAWN_CODEX_CONTEXT_WINDOW {window:?} is not a positive whole number of tokens \
                     up to {}",
                    i64::MAX
                ),
            },
        };
        if let Some(auth) = set("SPAWN_CODEX_AUTH") {
            self.codex_auth = auth
                .split(':')
                .map(str::trim)
                .filter(|path| !path.is_empty())
                .map(PathBuf::from)
                .collect();
        }
        if let Some(vibe) = set("SPAWN_VIBE") {
            self.vibe = PathBuf::from(vibe);
        }
        if let Some(secret) = set("SPAWN_MISTRAL_KEY_SECRET") {
            self.mistral_key_secret = secret;
        }
        if let Some(price) = set("SPAWN_MISTRAL_MAX_PRICE") {
            self.mistral_max_price = match price.parse::<f64>() {
                Ok(price) if price.is_finite() && price > 0.0 => price,
                _ => bail!("SPAWN_MISTRAL_MAX_PRICE {price:?} is not a positive number of dollars"),
            };
        }
        if let Some(agy) = set("SPAWN_AGY") {
            self.agy = PathBuf::from(agy);
        }
        if let Some(model) = set("SPAWN_AGY_MODEL") {
            self.agy_model = Some(model);
        }
        if let Some(token) = set("SPAWN_AGY_TOKEN") {
            self.agy_token = Some(PathBuf::from(token));
        }
        if let Some(account) = set("SPAWN_CLAUDE_QUOTA_ACCOUNT") {
            self.claude_quota_account = Some(PathBuf::from(account));
        }
        if let Some(window) = set("SPAWN_AGY_WINDOW") {
            self.agy_window = match window.parse::<u64>() {
                Ok(window) if window > 0 => window,
                _ => bail!("SPAWN_AGY_WINDOW {window:?} is not a positive whole number of tokens"),
            };
        }
        if let Some(percent) = set("SPAWN_CLAUDE_CONTEXT_PERCENT") {
            self.claude_context_percent = match percent.parse::<u8>() {
                Ok(percent) if (1..=100).contains(&percent) => percent,
                _ => bail!(
                    "SPAWN_CLAUDE_CONTEXT_PERCENT {percent:?} is not a whole percent from 1 to 100"
                ),
            };
        }
        if let Some(template) = set("SPAWN_LOCAL_EXECUTOR") {
            self.local = Some(parse_local_executor(&template)?);
        }
        if let Some(size) = set("SPAWN_LOCAL_MEMORY_MAX") {
            let digits = size.strip_suffix(['K', 'M', 'G', 'T']).unwrap_or(&size);
            ensure!(
                !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
                    && digits.parse::<u64>().is_ok_and(|bytes| bytes > 0),
                "SPAWN_LOCAL_MEMORY_MAX must be a positive integer with an optional K, M, G or T suffix"
            );
            self.local_memory_max = Some(size);
        }
        if let Some(seconds) = set("SPAWN_LOCAL_MAX_RUNTIME") {
            self.local_max_runtime = match seconds.parse::<u64>() {
                Ok(seconds) if seconds > 0 => Some(seconds),
                _ => bail!(
                    "SPAWN_LOCAL_MAX_RUNTIME {seconds:?} is not a positive whole number of seconds"
                ),
            };
        }
        Ok(())
    }

    /// The model a provider's zooid is told to use, or why it names none.
    fn model_for(&self, provider: Provider) -> (Option<String>, Option<String>) {
        match provider {
            Provider::Codex => match &self.codex_model {
                Some(model) => (Some(model.clone()), None),
                None => (
                    None,
                    Some(
                        "no codex model is configured (SPAWN_CODEX_MODEL), so codex chose its \
                         own default"
                            .to_owned(),
                    ),
                ),
            },
            Provider::Mistral => (Some(self.mistral_model.clone()), None),
            Provider::Agy => match &self.agy_model {
                Some(model) => (Some(model.clone()), None),
                None => (
                    None,
                    Some(
                        "no agy model is configured (SPAWN_AGY_MODEL), so agy chose its own \
                         default"
                            .to_owned(),
                    ),
                ),
            },
            Provider::Local => (
                None,
                Some("the local executor (SPAWN_LOCAL_EXECUTOR) chooses its own model".to_owned()),
            ),
            _ => (Some(self.model.clone()), None),
        }
    }

    fn executable(&self, program: &Path) -> Option<PathBuf> {
        use std::os::unix::fs::PermissionsExt as _;
        let executable = |path: &Path| {
            std::fs::metadata(path)
                .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
                .unwrap_or(false)
        };
        if program.is_absolute() {
            return executable(program).then(|| program.to_owned());
        }
        self.path
            .split(':')
            .filter(|dir| dir.starts_with('/'))
            .map(|dir| Path::new(dir).join(program))
            .find(|candidate| executable(candidate))
    }

    fn faculties_binary(&self) -> Result<PathBuf> {
        if let Some(path) = self.executable(&self.faculties) {
            return Ok(path);
        }
        if self.faculties.is_absolute() {
            bail!(
                "the faculties binary {} is not an executable file; a zooid would have no MCP \
                 tools. Nothing was started.",
                self.faculties.display()
            );
        }
        Err(anyhow!(
            "no executable {} on the zooid's PATH ({}); a zooid would have no MCP tools. \
                     Nothing was started.",
            self.faculties.display(),
            self.path
        ))
    }

    /// An agy zooid's own home ([`super::agy::prepare_home`]).
    pub fn agy_home(&self, name: &str) -> PathBuf {
        self.file(name, "agy")
    }

    /// The directory of a zooid's wake parts, for a context that reads its
    /// wake by tools ([`super::wake_files`]).
    pub fn wake_dir(&self, name: &str) -> PathBuf {
        self.file(name, "wake")
    }

    fn file(&self, name: &str, suffix: &str) -> PathBuf {
        self.state_dir.join(format!("{name}.{suffix}"))
    }
}

/// The MCP server(s) every zooid gets, as a claude `--mcp-config` file: its
/// unit script run as `mcp` (for primary `"faculties"`) and `mcp <server>`
/// for each additional mounted workspace.
pub fn claude_mcp_config_with_servers(script: &Path, extra_servers: &[&str]) -> String {
    let mut servers = serde_json::Map::new();
    servers.insert(
        "faculties".to_owned(),
        serde_json::json!({
            "type": "stdio",
            "command": "/bin/bash",
            "args": [script.display().to_string(), "mcp"],
        }),
    );
    for server in extra_servers {
        servers.insert(
            (*server).to_owned(),
            serde_json::json!({
                "type": "stdio",
                "command": "/bin/bash",
                "args": [script.display().to_string(), "mcp", *server],
            }),
        );
    }
    let config = serde_json::json!({ "mcpServers": servers });
    format!("{config}\n")
}

/// The MCP server every zooid gets, as a claude `--mcp-config` file: its
/// unit script run as `mcp`, which execs `faculties mcp` in the
/// environment the script exports for the CLI.
pub fn claude_mcp_config(script: &Path) -> String {
    claude_mcp_config_with_servers(script, &[])
}

/// The same server(s) as codex `config.toml`, the whole of it: no model, hook
/// trust or other server. `script` is unit-safe (no quotes or backslashes),
/// so a basic TOML string holds it verbatim. codex's defaults would cut a
/// tool call at 60 s and a cold first call can take longer.
pub fn codex_mcp_config_with_servers(script: &Path, extra_servers: &[&str]) -> String {
    let mut out = format!(
        "# Written by `zooid` for this run. Nothing else is configured here.\n\
         [mcp_servers.faculties]\n\
         command = \"/bin/bash\"\n\
         args = [\"{}\", \"mcp\"]\n\
         startup_timeout_sec = 120\n\
         tool_timeout_sec = 3600\n",
        script.display()
    );
    for server in extra_servers {
        out.push_str(&format!(
            "\n\
             [mcp_servers.{server}]\n\
             command = \"/bin/bash\"\n\
             args = [\"{}\", \"mcp\", \"{server}\"]\n\
             startup_timeout_sec = 120\n\
             tool_timeout_sec = 3600\n",
            script.display()
        ));
    }
    out
}

pub fn codex_mcp_config(script: &Path) -> String {
    codex_mcp_config_with_servers(script, &[])
}

/// Mistral Large 4's list price, US dollars per million input tokens.
pub const MISTRAL_INPUT_PRICE: f64 = 0.70;
/// Mistral Large 4's list price, US dollars per million output tokens.
pub const MISTRAL_OUTPUT_PRICE: f64 = 2.10;

/// The vibe thinking level for a spawn effort. Large 4 accepts only low,
/// medium and high and answers 400 to `off`, so the higher efforts are high.
pub fn vibe_thinking(effort: &str) -> &'static str {
    match effort {
        "low" => "low",
        "medium" => "medium",
        _ => "high",
    }
}

/// A mistral run's vibe `config.toml`, the whole of it: one provider whose
/// key vibe reads from `MISTRAL_API_KEY`, one model at Large 4's list
/// prices, telemetry, update checks and subagents off, and one MCP server,
/// the unit script run as `mcp`. No cached-input price is configured:
/// Mistral publishes none for Large 4, and vibe then bills cached tokens at
/// the input price, so its cost estimate and the `--max-price` cap err high.
/// `script` and `model` are unit-safe, so basic TOML strings hold them.
pub fn vibe_config_with_servers(
    script: &Path,
    model: &str,
    thinking: &str,
    extra_servers: &[&str],
) -> String {
    let mut out = format!(
        "# Written by `zooid` for this run. Nothing else is configured here.\n\
         active_model = \"{model}\"\n\
         enable_telemetry = false\n\
         enable_update_checks = false\n\
         enable_auto_update = false\n\
         enable_subagents = false\n\
         enable_notifications = false\n\
         include_commit_signature = false\n\
         \n\
         [[providers]]\n\
         name = \"mistral\"\n\
         api_base = \"https://api.mistral.ai/v1\"\n\
         api_key_env_var = \"MISTRAL_API_KEY\"\n\
         backend = \"mistral\"\n\
         \n\
         [[models]]\n\
         name = \"{model}\"\n\
         provider = \"mistral\"\n\
         alias = \"{model}\"\n\
         temperature = 1.0\n\
         input_price = {MISTRAL_INPUT_PRICE:?}\n\
         output_price = {MISTRAL_OUTPUT_PRICE:?}\n\
         thinking = \"{thinking}\"\n\
         thinking_levels = [\"low\", \"medium\", \"high\"]\n\
         max_context_length = {MISTRAL_CONTEXT_TOKENS}\n\
         \n\
         [[mcp_servers]]\n\
         name = \"faculties\"\n\
         transport = \"stdio\"\n\
         command = \"/bin/bash\"\n\
         args = [\"{}\", \"mcp\"]\n\
         startup_timeout_sec = 120\n\
         tool_timeout_sec = 3600\n",
        script.display()
    );
    for server in extra_servers {
        out.push_str(&format!(
            "\n\
             [[mcp_servers]]\n\
             name = \"{server}\"\n\
             transport = \"stdio\"\n\
             command = \"/bin/bash\"\n\
             args = [\"{}\", \"mcp\", \"{server}\"]\n\
             startup_timeout_sec = 120\n\
             tool_timeout_sec = 3600\n",
            script.display()
        ));
    }
    out
}

pub fn vibe_config(script: &Path, model: &str, thinking: &str) -> String {
    vibe_config_with_servers(script, model, thinking, &[])
}

/// Reserve an empty Vibe home exclusively for one run.
fn vibe_home_for_run(home: &Path, config: &str) -> Result<()> {
    std::fs::create_dir(home).with_context(|| format!("reserve {}", home.display()))?;
    let settings = home.join("config.toml");
    std::fs::write(&settings, config).with_context(|| format!("write {}", settings.display()))
}

/// Make `home` a codex home holding nothing ambient: whatever an earlier
/// run of this zooid left there stays (its sessions and logs), the login is
/// a link to `auth`, so a token codex refreshes is the one every codex on
/// this host reads, and `config.toml` is `config`, written fresh, so no MCP
/// server, hook trust or model from the ambient `~/.codex/config.toml`
/// applies.
fn codex_home_for_run(home: &Path, auth: Option<&Path>, config: &str) -> Result<()> {
    std::fs::create_dir_all(home).with_context(|| format!("create {}", home.display()))?;
    let settings = home.join("config.toml");
    std::fs::write(&settings, config).with_context(|| format!("write {}", settings.display()))?;
    let Some(auth) = auth else {
        return Ok(());
    };
    let link = home.join("auth.json");
    match std::fs::symlink_metadata(&link) {
        Ok(_) => {
            std::fs::remove_file(&link).with_context(|| format!("replace {}", link.display()))?
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).with_context(|| format!("inspect {}", link.display())),
    }
    std::os::unix::fs::symlink(auth, &link)
        .with_context(|| format!("link {} to {}", link.display(), auth.display()))
}

/// Which agent runs a zooid. The provider annotates the run; it is never
/// part of the brief or the name.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Provider {
    #[default]
    Claude,
    Codex,
    /// Mistral Large 4 through Mistral's `vibe` CLI. Opt-in only: Mistral
    /// bills money per token rather than drawing on a plan quota, so it is
    /// not in the quota table and `auto` never chooses it. A run is capped
    /// by [`LaunchConfig::mistral_max_price`].
    Mistral,
    /// The Antigravity CLI (`agy`), headless, on the host's Google login.
    /// Its zooids run with a home of their own ([`super::agy`]) and their
    /// contexts end before agy would compact the conversation.
    Agy,
    /// Whichever of claude, codex and agy the latest fresh quota readings show
    /// with the most headroom. Never mistral.
    Auto,
    /// A local model, through the host's configured executor
    /// ([`LaunchConfig::local`]). Refused on a host without one; never falls
    /// back to a hosted model.
    Local,
}

impl Provider {
    pub const NAMES: [&'static str; 6] = ["claude", "codex", "mistral", "agy", "auto", "local"];

    pub fn parse(text: &str) -> Result<Self> {
        match text.trim().to_lowercase().as_str() {
            "claude" => Ok(Self::Claude),
            "codex" => Ok(Self::Codex),
            "mistral" => Ok(Self::Mistral),
            "agy" => Ok(Self::Agy),
            "auto" => Ok(Self::Auto),
            "local" => Ok(Self::Local),
            other => bail!(
                "provider {other:?} is not one of {}",
                Self::NAMES.join(", ")
            ),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Mistral => "mistral",
            Self::Agy => "agy",
            Self::Auto => "auto",
            Self::Local => "local",
        }
    }
}

/// One login a host can run a provider on, named by the quota account it
/// draws on when the host can tell. A host offers one per codex login
/// ([`LaunchConfig::codex_auth`]), one for claude and one for agy
/// ([`LaunchConfig::offers`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Offer {
    pub provider: Provider,
    /// The account's opaque quota digest ([`login_account`]); `None` when
    /// the login does not say which account it is. A launch finds the login
    /// again by this digest, so a choice carries no host's file path.
    pub account: Option<String>,
}

/// What `auto` or a provider-error rollover chose: a provider, the account
/// it runs on when its login names one, and the readings that decided it.
/// The launch finds this host's login for the account ([`login_account`]).
#[derive(Clone, Debug, PartialEq)]
pub struct Choice {
    pub provider: Provider,
    pub account: Option<String>,
    pub reason: String,
}

/// The quota account a codex login draws on: the SHA-256 hex of the
/// `tokens.account_id` in its `auth.json`, the digest the quota collector
/// records for the same account (it hashes app-server's `accountId`). `None`
/// when the file is missing, unreadable or names no account; its contents are
/// never returned or logged.
pub fn login_account(login: &Path) -> Option<String> {
    use sha2::{Digest, Sha256};
    let bytes = std::fs::read(login).ok()?;
    let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let account = value.get("tokens")?.get("account_id")?.as_str()?;
    (!account.is_empty()).then(|| hex::encode(Sha256::digest(account.as_bytes())))
}

fn quota_provider(provider: Provider) -> Option<Id> {
    use crate::schemas::quota::{PROVIDER_CLAUDE, PROVIDER_CODEX, PROVIDER_GEMINI};
    match provider {
        Provider::Claude => Some(PROVIDER_CLAUDE),
        Provider::Codex => Some(PROVIDER_CODEX),
        Provider::Agy => Some(PROVIDER_GEMINI),
        _ => None,
    }
}

/// An offer's headroom: the least left in its account's fresh weekly buckets, with
/// the reading that decided it, and how the offer is described. An offer
/// that names no account is scored by the tightest window over all of its
/// provider's accounts, since it may draw on any of them. A reading older
/// than the quota faculty's stale age, or whose window has already reset,
/// says nothing about now: such an offer is unknown.
fn offer_headroom(
    view: &crate::quota::operations::QuotaView,
    offer: &Offer,
) -> (Option<f64>, String) {
    let stale_after = i128::from(crate::quota::STALE_AFTER_SECONDS) * 1_000_000_000;
    let name = offer_name(offer);
    let Some(id) = quota_provider(offer.provider) else {
        return (None, format!("{name} (no quota table)"));
    };
    let tightest = view
        .groups
        .iter()
        .filter(|group| group.provider == id)
        .filter(|group| {
            offer
                .account
                .as_deref()
                .is_none_or(|account| group.account == account)
        })
        .filter(|group| view.now - group.observed <= stale_after)
        .filter(|group| group.resets_at.iter().any(|at| *at > view.now))
        .filter_map(|group| {
            let used = group.used_percent.iter().copied().fold(f64::NAN, f64::max);
            (!used.is_nan()).then_some((100.0 - used, group))
        })
        .min_by(|(a, _), (b, _)| a.total_cmp(b));
    match tightest {
        Some((headroom, group)) => (
            Some(headroom),
            format!(
                "{name} {headroom:.1}% left (reading {:x}, {} s window{})",
                group.event,
                group.window_secs,
                group
                    .bucket
                    .as_deref()
                    .map(|bucket| format!(", bucket {bucket}"))
                    .unwrap_or_default()
            ),
        ),
        None => (None, format!("{name} unknown (no fresh reading)")),
    }
}

/// An offer as reasons name it: the provider, and its account by the first
/// eight hex digits when it names one.
fn offer_name(offer: &Offer) -> String {
    match &offer.account {
        Some(account) => format!(
            "{} account {}",
            offer.provider.name(),
            &account[..account.len().min(8)]
        ),
        None => offer.provider.name().to_owned(),
    }
}

/// The choice of `offer`, its reason naming what was chosen (the account by
/// its first eight hex digits) before the readings that decided it.
fn chosen(offer: &Offer, how: &str, readings: &str) -> Choice {
    let what = offer_name(offer);
    Choice {
        provider: offer.provider,
        account: offer.account.clone(),
        reason: format!("{how} chose {what}: {readings}"),
    }
}

/// What `auto` picks among a host's offers: the account with the most
/// headroom left in its tightest fresh weekly bucket. Candidates are accounts, not
/// providers: one spent codex account leaves another codex account free.
/// Candidates are `claude`, `codex`, and `agy` offers (they draw on plan
/// quotas); `mistral`, which bills money per token, is only ever run when
/// named. Unknown is never spare.
pub fn choose_provider(
    view: &crate::quota::operations::QuotaView,
    offers: &[Offer],
) -> Result<Choice> {
    let mut known = Vec::new();
    let mut said = Vec::new();
    for offer in offers.iter().filter(|offer| {
        matches!(
            offer.provider,
            Provider::Claude | Provider::Codex | Provider::Agy
        )
    }) {
        let (headroom, text) = offer_headroom(view, offer);
        said.push(text);
        if let Some(headroom) = headroom {
            known.push((headroom, offer));
        }
    }
    let readings = said.join("; ");
    match known
        .into_iter()
        .filter(|(headroom, _)| *headroom > 0.0)
        .max_by(|(a, _), (b, _)| a.total_cmp(b))
    {
        Some((_, offer)) => Ok(chosen(offer, "auto", &readings)),
        None => bail!(
            "--provider auto found no provider with known headroom ({readings}); name one with \
             --provider claude, --provider codex, or --provider agy"
        ),
    }
}

/// Choose another eligible hosted offer after a provider-level error,
/// excluding the offers in `excluded` (the run that just errored plus the
/// runs before it in the current consecutive provider-error chain). An
/// excluded offer that names an account excludes only that account's login:
/// one failed codex account leaves another codex account eligible. One that
/// names none excludes every offer of its provider, since its run may have
/// drawn on any of them.
///
/// Eligible rollover targets are `claude`, `codex`, and `agy` offers (Mistral
/// bills money and is only run when explicitly named; `local` is a separate
/// runtime). Each offer is scored by its own account, as `auto` does.
/// Preference order:
/// 1. The offer with the highest fresh Quota headroom (`> 0.0%`).
/// 2. The first offer with no fresh Quota reading (neither exhausted nor
///    excluded, e.g. `agy` when every Claude and Codex account is at 100%).
/// Never picks an excluded offer or one whose fresh reading reports `<= 0%`.
pub fn choose_fallback_provider(
    view: &crate::quota::operations::QuotaView,
    offers: &[Offer],
    excluded: &[Offer],
) -> Result<Choice> {
    let mut positive = Vec::new();
    let mut unread = Vec::new();
    let mut said = Vec::new();
    let failed = |offer: &Offer| {
        excluded.iter().any(|failed| {
            failed.provider == offer.provider
                && failed
                    .account
                    .as_ref()
                    .is_none_or(|account| offer.account.as_ref() == Some(account))
        })
    };
    for provider in [Provider::Claude, Provider::Codex, Provider::Agy] {
        for offer in offers.iter().filter(|offer| offer.provider == provider) {
            if failed(offer) {
                said.push(format!("{} excluded (failed)", offer_name(offer)));
                continue;
            }
            let (headroom, text) = offer_headroom(view, offer);
            said.push(text);
            match headroom {
                Some(headroom) if headroom > 0.0 => positive.push((headroom, offer)),
                Some(_) => {}
                None => unread.push(offer),
            }
        }
    }
    let readings = said.join("; ");
    if let Some((_, offer)) = positive.into_iter().max_by(|(a, _), (b, _)| a.total_cmp(b)) {
        return Ok(chosen(offer, "fallback", &readings));
    }
    if let Some(offer) = unread.into_iter().next() {
        return Ok(chosen(offer, "fallback", &readings));
    }
    if readings.is_empty() {
        bail!("no eligible fallback provider remains (no runnable offers on this host)")
    }
    bail!("no eligible fallback provider remains ({readings})")
}

#[derive(Clone, Debug)]
pub struct RunRequest {
    /// The brief, verbatim.
    pub brief: String,
    pub workdir: PathBuf,
    pub effort: String,
    /// The spawning persona: label, alias or id.
    pub spawner: String,
    pub provider: Provider,
    pub cover: CoverWish,
    pub zooid: ZooidWish,
}

/// Which zooid a launch is, beyond its brief, and how it began. The default
/// asks nothing: the brief alone says which zooid it is.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ZooidWish {
    /// The name of someone already here, when the launch addresses them by
    /// name (a realisation, a next context): the zooid holding it, or an
    /// active persona of that label that no zooid holds yet. Any other name
    /// refuses: a new zooid's name comes from its brief.
    pub name: Option<String>,
    /// `--resident`: recorded on the run (`TAG_RESIDENT_RUN`) and nothing
    /// more. No lifecycle decision reads it: every zooid's persona is
    /// retired only at rest (`zooid despawn`), and every context
    /// that ends cleanly at its limit, on its provider's recorded capacity
    /// evidence, gets a next one.
    pub resident: bool,
    /// The context whose end starts this one by itself: set only by
    /// [`Spawn::next_context`], and recorded on the run
    /// ([`attrs::previous_life`]).
    pub previous_context: Option<Id>,
    /// Spawning is declaring: `Some` records that the zooid lives on this
    /// host, as this wish says, before its context starts (nothing is
    /// written when its one standing declaration already says so), and the
    /// run realises that declaration. `None` declares nothing, as a next
    /// context does: its run realises the standing declaration that places
    /// it here, when one does.
    pub declare: Option<super::declaration::DeclareWish>,
    /// A realisation's guard, checked again under the zooid's lock just
    /// before the unit starts: the declaration the run must realise. When
    /// another stands, or none places the zooid here, nothing starts and the
    /// error carries [`super::Refusal::Changed`].
    pub realising: Option<Id>,
    /// With `realising`: start nothing when a run already realises it
    /// ([`super::Refusal::AlreadyRealised`]).
    pub first_only: bool,
    /// The occurrence the run realises, checked again under the zooid's
    /// lock: when a run names it already or a later one superseded it,
    /// nothing starts. Recorded on the run ([`attrs::occurrence`]).
    pub occurrence: Option<Id>,
    /// Set only by [`Spawn::next_context`] when rolling a predecessor over
    /// onto another provider after a provider-level error.
    pub provider_switch: Option<super::ProviderSwitch>,
    /// The quota account a next context goes on drawing on: the one its
    /// predecessor's run recorded. The launch runs on this host's login for
    /// it, or on the default login when the host has none, and says so.
    pub account: Option<String>,
}

/// What a launch asks of its cover's size: `percent` of the worker's
/// context window for the whole cover, a best-effort wish, and the window
/// itself when the caller knows it. The default asks nothing: the plain
/// cover of [`PLAIN_MEMORY_CHARS`] memory characters.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CoverWish {
    pub percent: Option<f64>,
    /// The window in tokens (`--window`), before any other source.
    pub window: Option<u64>,
}

/// Spawn (declare) a zooid whose brief is rendered from a goal.
#[derive(Clone, Debug)]
pub struct GoalRequest {
    /// The goal: an id or a unique id prefix.
    pub goal: String,
    /// The spawner's own instructions, appended to the rendered brief.
    pub extra: Option<String>,
    /// Where it lives.
    pub place: super::PlaceWish,
    /// The model it binds, a label, and why.
    pub declare: super::DeclareWish,
    pub spawner: String,
}

/// What one launch runs from: the brief text, the memory tail's topic, and
/// for `zooid goal`, the goal revision it was rendered from.
struct Brief {
    text: String,
    about: String,
    goal: Option<(Id, Vec<Id>)>,
}

#[derive(Clone, Debug)]
pub struct Launched {
    pub name: String,
    pub spawn: Id,
    pub run: Id,
    pub persona: Id,
    pub brief: TextHandle,
    pub unit: String,
    pub report: PathBuf,
    pub log: PathBuf,
    pub prompt_chars: usize,
    pub provider: Provider,
    pub provider_reason: String,
    /// The model the agent was told to use, or why it names none.
    pub model: Option<String>,
    pub model_unset: Option<String>,
    /// Why the recollection has no topic, if reported.
    pub untinted: Option<String>,
    /// Why this launch used the lexical cue after semantic scoring failed.
    pub lexical_fallback: Option<String>,
    /// The archived node a local run continues its zooid's history from.
    pub resumes: Option<Id>,
    /// Whether an agy run continues its zooid's conversation, and why.
    pub agy_resume: AgyResume,
    /// How the cover was sized, when the launch asked for a share
    /// (`--cover`).
    pub cover: Option<CoverRecord>,
    /// Why a newly named zooid's name has no colony prefix (one line).
    pub unprefixed: Option<String>,
    /// The goal note the zooid added at launch (`zooid goal`).
    pub goal_note: Option<Id>,
    /// What the launch declared, when it was asked to declare.
    pub declaring: Option<super::Declaring>,
    /// The declaration the run realises, if any.
    pub realises: Option<Id>,
    /// The occurrence the run realises, if any.
    pub occurrence: Option<Id>,
    /// What went wrong after the unit had started. The zooid runs anyway.
    pub warnings: Vec<String>,
    /// The process a node starts for a run it parents
    /// ([`LaunchConfig::parent_owned`]); `None` once a launcher started it.
    pub child: Option<parent::ChildSpec>,
}

/// Whether an agy launch continues its zooid's conversation, and why.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgyResume {
    /// The conversation `--conversation` continues; `None` starts fresh.
    pub conversation: Option<String>,
    /// The bytes its transcript held at launch: the earlier contexts' part.
    pub start: Option<u64>,
    pub reason: String,
}

/// The archive outcome of an agy run whose home held no conversation it
/// wrote: final, unlike a search that failed.
const NO_CONVERSATION: &str = "It left no conversation in its home to archive.";

/// What says an ended run's conversation was not empty, whatever a search
/// for its transcript finds now: bytes of its own part a settlement bound
/// or imported, a capacity end, or a reply.
///
/// When `agy_home` is supplied (during settlement archiving), an agy run with
/// no bound locator whose sole report is a single stream-json `init` event is
/// treated as empty only when its conversation SQLite database in `agy_home`
/// positively confirms zero steps and zero generation metadata (failing closed
/// on any uncertainty).
fn lived(view: &RunView, agy_home: Option<&Path>) -> Option<String> {
    // Only its own part: a run that continued a conversation began at the
    // bytes the transcript already held ([`attrs::archive_start`]).
    let start = view.archive_start.iter().copied().max().unwrap_or(0);
    let bound = view
        .archive_end
        .iter()
        .chain(&view.archive_imported)
        .copied()
        .max()
        .filter(|bytes| *bytes > start);
    match bound {
        Some(bytes) => Some(format!("a settlement bound {} bytes of it", bytes - start)),
        None if view.limit_ended => Some("the provider recorded a capacity end".to_owned()),
        // A Claude report settled before such reports were no reply may
        // still be only init and SessionStart hook events (claude_feed::said_nothing).
        None if view.provider.iter().any(|p| p == Provider::Claude.name())
            && view
                .report_text
                .as_deref()
                .is_some_and(super::claude_feed::said_nothing) =>
        {
            None
        }
        // An agy run stopped after its single `init` event keeps that report
        // and has no locator or transcript file; accept it as empty only with
        // positive zero-step/zero-generation DB evidence for that conversation.
        None if view.provider.as_slice() == [Provider::Agy.name()]
            && view.source_locator.is_empty()
            && start == 0
            && view.report.len() == 1 =>
        {
            let Some(conversation) = view
                .report_text
                .as_deref()
                .and_then(super::agy::init_only_conversation)
            else {
                return Some("it replied".to_owned());
            };
            let Some(home) = agy_home else {
                return Some(format!(
                    "its init-only report named conversation {conversation}, without an agy home \
                     to verify its database"
                ));
            };
            match super::agy::verify_empty_conversation(home, &conversation) {
                Ok(super::agy::EmptyConversation::Confirmed) => None,
                Ok(super::agy::EmptyConversation::NotEmpty(why)) => Some(format!(
                    "its init-only report named conversation {conversation}, and {why}"
                )),
                Err(error) => Some(format!(
                    "its init-only report named conversation {conversation}, and verifying its \
                     database failed ({error:#})"
                )),
            }
        }
        None => (!view.report.is_empty()).then(|| "it replied".to_owned()),
    }
}

/// Where an ended run's transcript is ([`Spawn::run_transcript`]).
enum Located {
    /// The provider's transcript is not located at settlement.
    Outside,
    /// Nothing to archive, and nothing went wrong: why.
    Nothing(String),
    /// A transcript that should be found was not: why.
    Refused(String),
    Found(RunTranscript),
    /// A journal of named documents, bound and imported as a unit.
    Vibe,
}

/// A run's conversation, its transcript file, and the importer that reads it.
struct RunTranscript {
    conversation: String,
    path: PathBuf,
    source: crate::archive::ImportSource,
}

/// Which context a launch starts or continues, for a local executor that
/// continues a zooid's archived history (`{resume}`). The launch that starts
/// a next context ([`ZooidWish::previous_context`], set only by
/// [`Spawn::next_context`]) never resumes: it starts fresh, and records where
/// its predecessor's history ended. A relaunch resumes the context where its
/// history ends, unless that is still its predecessor's end: then nothing of
/// this context is archived, and the relaunch starts that next context again.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct LocalContext {
    /// The context this one follows when this launch starts a next context: told
    /// in its first input and recorded as its `previous_context`.
    starts_after: Option<Id>,
    /// The archived node this launch continues the zooid's context from.
    resumes: Option<Id>,
    /// Where the predecessor's history ended, when this launch starts a
    /// next context ([`attrs::predecessor_end`]).
    predecessor_end: Option<Id>,
    /// Whether the context is a next context, started or continued: its wake
    /// prefers the zooid's own writing for the whole context.
    next_context: bool,
}

/// The files of one run that an agent's command line names.
struct RunFiles {
    /// The zooid's name.
    name: String,
    workdir: PathBuf,
    /// The unit script; run as `mcp` it is the zooid's MCP server.
    script: PathBuf,
    prompt: PathBuf,
    report: PathBuf,
    mcp_config: PathBuf,
    settings: PathBuf,
    codex_home: PathBuf,
    vibe_home: PathBuf,
    vibe_out: PathBuf,
    /// An agy run's own home, and the conversation it continues, if any.
    agy_home: PathBuf,
    agy_conversation: Option<String>,
    /// The archived node a local run continues from, for `{resume}`.
    resume: Option<Id>,
    /// A local run's first input without the wake, for `{brief}`.
    brief: PathBuf,
    /// The spawning persona's label, for `{spawner}`.
    spawner: String,
    /// A fed resident: its input is `zooid feed`'s stream of user events.
    fed: bool,
    /// A claude run's session, chosen at launch ([`claude_session_for`]).
    claude_session: Option<String>,
}

/// The claude session of `run`: its id as a version 4 UUID, which claude's
/// `--session-id` takes. Chosen at launch and recorded on the run, so the
/// transcript of a run killed before its result is still found.
fn claude_session_for(run: Id) -> String {
    let mut hex: Vec<char> = format!("{run:x}").chars().collect();
    hex[12] = '4';
    let variant = hex[16].to_digit(16).expect("hex digit");
    hex[16] = std::char::from_digit(0x8 | (variant & 0x3), 16).expect("a hex digit");
    let hex: String = hex.into_iter().collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// An agent command line and what the unit gives it.
struct AgentLine {
    argv: Vec<String>,
    /// Exported for the agent only.
    env: Vec<(String, String)>,
    /// Variable and Secrets version, read inside the unit for the agent only.
    secrets: Vec<(String, String)>,
    stdout_is_report: bool,
}

#[derive(Clone, Debug)]
pub struct SettleRequest {
    pub name: String,
    pub run: Id,
    pub exit: Exit,
    /// The run's report file: a hosted run's final reply, or a local run's
    /// closing message. A missing or empty file records none; other bytes
    /// are recorded as they are.
    pub report: Option<PathBuf>,
    /// vibe's `export.json`, for a mistral run: its usage and cost are
    /// recorded with the end. A file that is missing or unreadable is a
    /// settlement failure, recorded on the run.
    pub usage: Option<PathBuf>,
}

#[derive(Clone, Debug)]
pub struct Settled {
    pub run: Id,
    pub report: Option<TextHandle>,
    pub message: Option<Id>,
    /// The end was already recorded by an earlier settlement.
    pub already_ended: bool,
    /// The spawner was already messaged by an earlier settlement.
    pub already_messaged: bool,
}

/// One spawn as this observation holds it.
#[derive(Clone, Debug)]
pub struct SpawnView {
    pub id: Id,
    /// The zooid's name. When hosts named it apart, every stored name,
    /// joined: see `names`.
    pub name: String,
    /// Every stored name, sorted. Normally one; several are a conflict that
    /// `zooid list` and `zooid show` surface and nothing resolves.
    pub names: Vec<String>,
    /// The colony the name was taken from, when one was recorded.
    pub origin_colony: Vec<Id>,
    pub brief: TextHandle,
    pub brief_text: Option<String>,
    /// The goal the brief was rendered from, and that revision.
    pub goal: Vec<Id>,
    pub goal_revision: Vec<Id>,
    /// What it declares about where and how it lives.
    pub declared: super::declaration::Declared,
    /// Its briefs: the first, which is `brief`, and its brief now.
    pub briefed: super::rebrief::Briefed,
    /// Oldest first.
    pub runs: Vec<RunView>,
    /// Its due turns, oldest submission first, each with what became of it.
    pub occurrences: Vec<super::occurrence::Occurrence>,
    /// What the removed host queue recorded about this zooid, oldest first.
    /// History: nothing answers these.
    pub requests: Vec<RequestView>,
}

/// One run. The fields after `started` are annotations, so each is a list:
/// normally one value, none when it was never recorded, several shown as is.
#[derive(Clone, Debug)]
pub struct RunView {
    pub id: Id,
    pub started: Option<IntervalValue>,
    pub finished: Vec<IntervalValue>,
    pub exit_code: Vec<u64>,
    pub result: Vec<String>,
    pub signal: Vec<String>,
    pub unit: Vec<String>,
    pub workdir: Vec<String>,
    pub effort: Vec<String>,
    pub persona: Vec<Id>,
    pub spawner: Vec<Id>,
    pub prompt: Vec<TextHandle>,
    /// The brief the run started from, recorded since 2026-11-30.
    pub brief: Vec<TextHandle>,
    /// The wake given to read by tools, when the prompt lists its parts.
    pub wake: Vec<TextHandle>,
    pub report: Vec<TextHandle>,
    /// The first report's text, when it is here.
    pub report_text: Option<String>,
    pub provider: Vec<String>,
    pub provider_reason: Vec<String>,
    /// The quota account the run's login drew on ([`RunFacts::account`]).
    pub account: Vec<String>,
    pub model: Vec<String>,
    pub model_unset: Vec<String>,
    pub untinted: Vec<String>,
    pub lexical_fallback: Vec<String>,
    /// The directory of the build that launched the run ([`attrs::launched_by`]).
    pub launched_by: Vec<String>,
    /// The archived node(s) a local run continued its zooid's history from.
    pub resumes: Vec<Id>,
    /// The declaration(s) the run made true.
    pub realises: Vec<Id>,
    /// The occurrence(s) the run realised.
    pub occurrence: Vec<Id>,
    pub message: Vec<Id>,
    pub settle_failure: Vec<String>,
    pub goal_note: Vec<Id>,
    /// The past request the run served.
    pub request: Vec<Id>,
    /// Usage the agent reported, recorded at settlement (mistral runs).
    pub input_tokens: Vec<u64>,
    pub cached_input_tokens: Vec<u64>,
    pub output_tokens: Vec<u64>,
    /// The agent's own cost estimate in US dollars, not the provider's bill.
    pub cost_usd: Vec<f64>,
    /// How the cover was sized, in words (`--cover` launches).
    pub cover_sizing: Vec<String>,
    /// The share of the window the cover was asked for, the window it was
    /// sized against and where that window came from (`--cover` launches):
    /// what a next context asks for again.
    pub cover_percent: Vec<f64>,
    pub window: Vec<u64>,
    pub window_source: Vec<String>,
    /// The window the provider reported at settlement.
    pub context_window: Vec<u64>,
    /// The first model call's input tokens as the provider reported them.
    pub first_call_input_tokens: Vec<u64>,
    /// The conversation the provider recorded, as the archive locates it
    /// (`session/<id>`); `archive thread` reads it once imported.
    pub source_locator: Vec<String>,
    /// The launch's exclusive Vibe home, if it recorded one.
    pub vibe_home: Vec<String>,
    /// The part of the conversation's transcript that settlement archives
    /// for this run: its byte length, digest, and the unfinished tail it
    /// withheld ([`attrs::archive_end`]).
    pub archive_end: Vec<u64>,
    pub archive_digest: Vec<DigestValue>,
    pub archive_withheld: Vec<u64>,
    /// What each settlement's archive step did, in words.
    pub archive_outcome: Vec<String>,
    /// The transcript's length when this run launched to continue it.
    pub archive_start: Vec<u64>,
    /// The bytes of its conversation an import accepted: recorded only on
    /// success ([`attrs::archive_imported`]).
    pub archive_imported: Vec<u64>,
    /// A resident run: its persona outlives it ([`TAG_RESIDENT_RUN`]).
    pub resident: bool,
    /// The latest call's context and the limit it was past, when the context
    /// ended at its forecast limit ([`attrs::life_occupancy`]): only runs
    /// settled before 5 Dec 2026 have them.
    pub context_occupancy: Vec<u64>,
    pub context_limit: Vec<u64>,
    /// The context whose end started this one by itself
    /// ([`attrs::previous_life`]); none for a run started by hand.
    pub previous_context: Vec<Id>,
    /// Where its predecessor's archived history ended when this local next
    /// context started ([`attrs::predecessor_end`]).
    pub predecessor_end: Vec<Id>,
    /// Its own context-limit hook ended it ([`TAG_LIMIT_ENDED_RUN`]): read
    /// only by [`ended_clean`].
    pub limit_ended: bool,
    /// Its hosted provider ended it on a provider-level error
    /// ([`TAG_PROVIDER_ERROR_RUN`]): quota/rate limit, auth/login expired, or
    /// service unavailable. Distinct from [`Self::limit_ended`] and from
    /// task-level failures.
    pub provider_error_ended: bool,
    /// Observed provider-error reason(s) recorded at settlement
    /// ([`attrs::provider_error`]).
    pub provider_error: Vec<String>,
    /// Its provider summarised its conversation ([`TAG_COMPACTED_RUN`]): its
    /// context is over, a clean end of it ([`reached_its_limit`]).
    pub compacted: bool,
    /// agy reported its context full, or could not compact it
    /// ([`TAG_CONTEXT_FULL_RUN`]): its context is over, as a summarised
    /// one's is ([`reached_its_limit`]).
    pub context_full: bool,
    /// Its agent did not exit after its feeder closed its input, and the
    /// feeder had its unit stopped ([`TAG_STOPPED_UNEXITED_RUN`]): a clean
    /// end only past its recorded limit ([`stopped_at_its_limit`]).
    pub stopped_unexited: bool,
    /// A node parents the run's process ([`TAG_PARENT_OWNED_RUN`]): it
    /// holds its input and finishes it by its run id.
    pub parent_owned: bool,
    /// Its node stopped it on the node's way down ([`TAG_PARENT_STOPPED_RUN`]):
    /// not the zooid's own end, so its context comes back with the node
    /// ([`NextContextCause::HostStopped`]).
    pub parent_stopped: bool,
    /// The host whose node parents the run (only for one it parents).
    pub parent_host: Vec<super::HostKey>,
    /// Its transcript shows its context-limit hook ending a turn
    /// ([`TAG_HOOK_ENDED_TURN_RUN`]).
    pub hook_ended_turn: bool,
    /// Its transcript shows a background task that had not reported back
    /// ([`TAG_TASK_UNFINISHED_RUN`]).
    pub task_unfinished: bool,
}

/// A BLAKE3 digest as the pile stores it.
pub type DigestValue = Inline<inlineencodings::Hash<inlineencodings::Blake3>>;

impl RunView {
    pub fn ended(&self) -> bool {
        !self.finished.is_empty()
    }
}

/// One outcome recorded for a past request.
#[derive(Clone, Debug)]
pub struct OutcomeView {
    pub id: Id,
    pub kind: Id,
    pub at: Vec<IntervalValue>,
    pub run: Vec<Id>,
    pub reason: Vec<String>,
}

/// One past request as this observation holds it. Fields that are lists may
/// hold none or several values, all shown.
#[derive(Clone, Debug)]
pub struct RequestView {
    pub id: Id,
    pub host: Vec<HostKey>,
    pub host_label: Vec<String>,
    pub provider: Vec<String>,
    pub effort: Vec<String>,
    pub previous: Vec<Id>,
    pub handoff: Vec<String>,
    pub cover_percent: Vec<f64>,
    pub spawner: Vec<Id>,
    pub requested_at: Vec<IntervalValue>,
    /// Earliest first.
    pub outcomes: Vec<OutcomeView>,
    /// Runs that served it, and whether each has a recorded end.
    pub runs: Vec<(Id, bool)>,
}

/// The name a launch gives a zooid.
#[derive(Clone, Debug)]
pub(super) struct Naming {
    pub(super) name: String,
    /// The colony the name was taken from, recorded with a new name.
    pub(super) origin: Option<Id>,
    /// Whether the name is new and has to be stored.
    pub(super) fresh: bool,
    /// Why a new name has no colony prefix.
    pub(super) unprefixed: Option<String>,
}

/// The stored names of one spawn, sorted, and the name handles whose text
/// has not arrived. Absence is not knowledge: a reader that needs the name
/// waits for the missing text rather than acting without it.
pub(super) fn stored_names<R: BlobStoreGet + ?Sized>(
    facts: &FactArchive,
    reader: &R,
    spawn: Id,
) -> (Vec<String>, Vec<TextHandle>) {
    let mut names = Vec::new();
    let mut missing = Vec::new();
    for handle in find!(
        handle: TextHandle,
        pattern!(facts, [{ spawn @ attrs::name: ?handle }])
    ) {
        match read_text(reader, handle) {
            Some(text) => names.push(text),
            None => missing.push(handle),
        }
    }
    names.sort();
    names.dedup();
    (names, missing)
}

/// [`stored_names`] for display: a missing text is shown as its handle.
fn shown_names<R: BlobStoreGet + ?Sized>(
    facts: &FactArchive,
    reader: &R,
    spawn: Id,
) -> Vec<String> {
    let (mut names, missing) = stored_names(facts, reader, spawn);
    names.extend(missing.into_iter().map(super::handle_text));
    names.sort();
    names
}

/// The least time between two inbox reads by one run's post hook.
pub const INBOX_POST_INTERVAL_SECS: u64 = 60;

/// The longest message body an inbox hook shows; a longer one is cut, and
/// says where the whole of it is.
pub const INBOX_BODY_CHARS: usize = 4000;

/// Which claude hook `zooid inbox` answers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InboxHook {
    /// Stop: the zooid is about to end its run.
    Stop,
    /// PostToolUse: a tool call just finished.
    Post,
}

impl InboxHook {
    pub fn parse(text: &str) -> Result<Self> {
        match text {
            "stop" => Ok(Self::Stop),
            "post" => Ok(Self::Post),
            other => bail!("hook {other:?} is not stop or post"),
        }
    }
}

/// One hook call: whose inbox, which run, which hook, and what the agent
/// said about it.
#[derive(Clone, Debug)]
pub struct InboxRequest {
    pub name: String,
    pub run: Id,
    pub hook: InboxHook,
    /// The Stop input's `stop_hook_active`: this stop follows a Stop block.
    pub stop_hook_active: bool,
    /// Seconds since the Unix epoch.
    pub now: u64,
}

/// What a hook prints and logs. No output means "carry on": the agent
/// treats an empty stdout with exit 0 as no decision.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct InboxAnswer {
    /// The hook's JSON, printed on stdout.
    pub output: Option<serde_json::Value>,
    /// Written to stderr, which the unit script appends to the run's log.
    pub warning: Option<String>,
}

/// The answer when the inbox could not be read. A stop says so and blocks
/// the end once, since the zooid may be ending without a message meant to
/// change its task; a post logs it and lets the tool result through.
pub fn inbox_failure(hook: InboxHook, error: &anyhow::Error) -> InboxAnswer {
    let warning = Some(format!(
        "zooid inbox: the inbox could not be read: {error:#}"
    ));
    match hook {
        InboxHook::Stop => InboxAnswer {
            output: Some(serde_json::json!({
                "decision": "block",
                "reason": format!(
                    "Your inbox could not be read before you finish: {error:#}. Messages sent \
                     to you while you worked may be unread. Check with `orient_poll` (peek true) \
                     if you can, and say in your report that the inbox could not be read. This \
                     hook stops you only once: your next reply ends the run and becomes your \
                     report, so give the whole report again."
                ),
            })),
            warning,
        },
        InboxHook::Post => InboxAnswer {
            output: None,
            warning,
        },
    }
}

/// A run's post-hook state: the run it belongs to, when its inbox was last
/// read, and the messages already shown.
#[derive(Clone, Debug, Default, PartialEq)]
struct InboxState {
    run: Option<Id>,
    checked_at: Option<u64>,
    shown: Vec<Id>,
    /// A feeder has read this run's news once: what was there then is in
    /// `shown`, and everything after is news.
    fed: bool,
    /// A fed Claude's news written and not yet seen presented in its
    /// session's transcript ([`ClaudeOffer`]): at most one.
    offer: Option<ClaudeOffer>,
    /// News turns of a fed Claude in a row that ended with nothing in the
    /// transcript showing their news presented ([`MAX_UNSEEN_OFFERS`]).
    unseen: u32,
}

/// How many news turns in a row a fed Claude's feeder lets end with no
/// evidence that the news was presented, offering it again after each,
/// before it holds the last offer until the transcript shows it.
const MAX_UNSEEN_OFFERS: u32 = 3;

/// News written to a fed Claude, in flight until the session's transcript
/// shows it presented ([`super::claude_feed::presented`]). Its items count
/// as delivered only then; nothing more is written while it is in flight.
#[derive(Clone, Debug, Default, PartialEq)]
struct ClaudeOffer {
    ids: Vec<Id>,
    /// Written into the event's text, and found in the transcript.
    nonce: String,
    /// Where the transcript stood when it was written.
    transcript_at: u64,
    /// Its turn ended once with nothing in the transcript to show it. The
    /// CLI can write stdout before the session's file, so the next read
    /// decides whether it was seen.
    ended: bool,
}

impl InboxState {
    fn parse(text: &str) -> Result<Self> {
        let value: serde_json::Value = serde_json::from_str(text)?;
        let id = |text: &str| Id::from_hex(text).ok_or_else(|| anyhow!("invalid id {text:?}"));
        Ok(Self {
            run: value["run"].as_str().map(id).transpose()?,
            checked_at: value["checked_at"].as_u64(),
            shown: value["shown"]
                .as_array()
                .map(|ids| {
                    ids.iter()
                        .map(|text| {
                            text.as_str()
                                .ok_or_else(|| anyhow!("shown id is not a string"))
                                .and_then(id)
                        })
                        .collect::<Result<Vec<_>>>()
                })
                .transpose()?
                .unwrap_or_default(),
            fed: value["fed"].as_bool().unwrap_or(false),
            offer: match &value["offer"] {
                serde_json::Value::Null => None,
                offer => Some(ClaudeOffer {
                    ids: offer["ids"]
                        .as_array()
                        .ok_or_else(|| anyhow!("an offer names no ids"))?
                        .iter()
                        .map(|text| {
                            text.as_str()
                                .ok_or_else(|| anyhow!("offer id is not a string"))
                                .and_then(id)
                        })
                        .collect::<Result<Vec<_>>>()?,
                    nonce: offer["nonce"]
                        .as_str()
                        .ok_or_else(|| anyhow!("an offer has no nonce"))?
                        .to_owned(),
                    transcript_at: offer["transcript_at"].as_u64().unwrap_or(0),
                    ended: offer["ended"].as_bool().unwrap_or(false),
                }),
            },
            unseen: value["unseen"]
                .as_u64()
                .and_then(|unseen| u32::try_from(unseen).ok())
                .unwrap_or(0),
        })
    }

    fn render(&self) -> String {
        let value = serde_json::json!({
            "run": self.run.map(|run| format!("{run:x}")),
            "checked_at": self.checked_at,
            "shown": self.shown.iter().map(|id| format!("{id:x}")).collect::<Vec<_>>(),
            "fed": self.fed,
            "offer": self.offer.as_ref().map(|offer| serde_json::json!({
                "ids": offer.ids.iter().map(|id| format!("{id:x}")).collect::<Vec<_>>(),
                "nonce": offer.nonce,
                "transcript_at": offer.transcript_at,
                "ended": offer.ended,
            })),
            "unseen": self.unseen,
        });
        format!("{value}\n")
    }
}

/// Each message as the hooks show it: id, sender and body.
fn inbox_listing(messages: &[crate::message::MessageObservation]) -> String {
    let mut text = String::new();
    for entry in messages {
        let body = match &entry.body {
            crate::message::MessageText::Text(body) => {
                let mut chars = body.chars();
                let cut: String = chars.by_ref().take(INBOX_BODY_CHARS).collect();
                if chars.next().is_some() {
                    format!(
                        "{cut}\n[cut at {INBOX_BODY_CHARS} characters; `orient_poll` shows the whole message]"
                    )
                } else {
                    cut
                }
            }
            crate::message::MessageText::Unavailable(handle) => format!(
                "[its text {} is not here yet; `orient_poll` may show it later]",
                super::handle_text(*handle)
            ),
            crate::message::MessageText::Undecodable(handle) => {
                format!("[its text {} is not UTF-8]", super::handle_text(*handle))
            }
        };
        let _ = write!(
            text,
            "\n- message {:x} from {}:\n{}\n",
            entry.id, entry.from_label, body
        );
    }
    text
}

fn stop_reason(name: &str, unread: &UnreadInbox) -> String {
    let partial_view = !unread.notes.is_empty();
    let header = match (unread.truncated, partial_view) {
        (true, false) => format!(
            "Before you finish: at least {} message(s) sent to you ({name}) are unread (newest {} \
             shown). They may change your task or its boundaries.",
            unread.entries.len().saturating_add(1),
            unread.entries.len()
        ),
        (true, true) => format!(
            "Before you finish: in the available records, at least {} message(s) sent to you \
             ({name}) appear unread (newest {} shown). They may change your task or its boundaries.",
            unread.entries.len().saturating_add(1),
            unread.entries.len()
        ),
        (false, false) => format!(
            "Before you finish: {} message(s) sent to you ({name}) are unread. They may change \
             your task or its boundaries.",
            unread.entries.len()
        ),
        (false, true) => format!(
            "Before you finish: in the available records, {} message(s) sent to you ({name}) \
             appear unread. They may change your task or its boundaries.",
            unread.entries.len()
        ),
    };
    let partial = if unread.notes.is_empty() {
        String::new()
    } else {
        format!("\nInbox read note: {}", unread.notes.join("; "))
    };
    let more = if unread.truncated {
        format!(
            "\nAdditional older unread message(s) exist beyond the newest {}; check `message_list` \
             (reader {name}, unread true, limit 0 or a larger limit).",
            unread.entries.len()
        )
    } else {
        String::new()
    };
    format!(
        "{header}\n{}{more}{partial}\nHandle each: answer with `message_send` from {name} if it \
         asks something, and `message_ack` it once handled. This hook stops you only once: your \
         next reply ends the run and becomes your report, so give the whole report again, \
         including what these messages changed.",
        inbox_listing(&unread.entries)
    )
}

fn post_context(
    name: &str,
    new: &[crate::message::MessageObservation],
    truncated: bool,
    window: usize,
    notes: &[String],
) -> String {
    let mut text = format!(
        "New message(s) for {name} arrived while you work. They are shown once and are not \
         acknowledged; handle them before your next step if they bear on it, and `message_ack` \
         each once handled.\n{}",
        inbox_listing(new)
    );
    if truncated {
        if notes.is_empty() {
            let _ = write!(
                text,
                "\nAt least {} unread message(s) for {name} exist in total; older unread messages \
                 beyond the newest {window} were not listed (check `message_list`, reader {name}, \
                 unread true, limit 0 or a larger limit).",
                window.saturating_add(1)
            );
        } else {
            let _ = write!(
                text,
                "\nIn the available records, at least {} unread message(s) for {name} appear \
                 unacknowledged in total; older messages beyond the newest {window} were not \
                 listed (check `message_list`, reader {name}, unread true, limit 0 or a larger \
                 limit).",
                window.saturating_add(1)
            );
        }
    }
    if !notes.is_empty() {
        let _ = write!(text, "\nInbox read note: {}", notes.join("; "));
    }
    text
}

struct UnreadInbox {
    entries: Vec<crate::message::MessageObservation>,
    truncated: bool,
    notes: Vec<String>,
}

/// One item of news for one persona, as its source reads it now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewsItem {
    /// The event's own id (a message's, a Discord message anchor's): what a
    /// consumer records as delivered.
    pub id: Id,
    pub text: String,
    /// An unread message: news until the persona acknowledges it, whenever
    /// it arrived. Anything else is news from the moment a consumer first
    /// looks; what was already there then is the context's past.
    pub unread_message: bool,
    /// When it happened, when its source knows: one after the run started
    /// is news even at the first look.
    pub at: Option<Epoch>,
}

/// The news of one persona: what is news to it now, in order, none of it
/// consumed by reading. What was delivered is the consumer's to keep (the
/// run's inbox state), so two personas behind one signing key never consume
/// each other's news. The node's notification delivery may replace this
/// source; the feeder does not change with it.
pub trait NewsSource: Send + Sync {
    fn news(&self, storage: &Storage, persona: &str) -> Result<Vec<NewsItem>>;
}

/// Today's source: Orient's attention set for the persona, read without
/// its receipts ([`crate::orient::Orient::attention`]): messages, Discord
/// lines in channels addressed to nobody or to the persona, goals and the
/// rest Orient shows. A set that is still being prepared is no news yet.
#[derive(Clone, Copy, Debug, Default)]
pub struct OrientNews;

impl NewsSource for OrientNews {
    fn news(&self, storage: &Storage, persona: &str) -> Result<Vec<NewsItem>> {
        let items = crate::orient::Orient::with_storage(storage.clone()).attention(persona)?;
        Ok(items
            .unwrap_or_default()
            .into_iter()
            .map(|item| NewsItem {
                id: item.id,
                text: item.text,
                unread_message: item.message,
                at: item.at,
            })
            .collect())
    }
}

/// `zooid feed`: what a fed resident's feeder is given.
#[derive(Clone, Debug)]
pub struct FeedRequest {
    pub name: String,
    pub run: Id,
    /// Between two reads of the news.
    pub interval: Duration,
    /// Stop after this many reads (tests); `None` runs until the context is
    /// over or the agent is gone.
    pub rounds: Option<u64>,
    /// The node delivers this zooid's news ([`super::handoff`]): the feeder
    /// reads none, holds the run's custody of the offer sidecar for its
    /// context, and writes a prepared offer only while the agent is idle.
    pub claimed: bool,
    /// The fed provider: agy, Claude stream-json, or claimed Codex
    /// app-server JSON-RPC. Claimed news is accepted from the provider's
    /// transcript, never from a transport acknowledgement.
    pub provider: Provider,
    /// Claude and Codex end after a completed turn past this share of the
    /// window, or after compaction. Defaults: Claude 90%, Codex 85%.
    pub context_percent: u8,
}

/// Why a feeder ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FeedEnd {
    /// The context is over (agy summarised it, or reported it full): the
    /// agent's input is closed, so it ends
    /// once its turn under way, if any, has ended and no background task of
    /// its runs. Nothing is asked of it.
    ContextOver,
    /// The zooid despawned during this context: its input is closed.
    Despawned,
    /// A write failed: the agent no longer reads.
    AgentGone,
    /// A hosted turn ended in an error result: its input is closed,
    /// so it exits as an unfed one would have, and settlement reads the
    /// error as it reads an unfed one's.
    TurnFailed,
    /// The requested number of reads.
    Rounds,
    /// Its parent asked it to stop ([`Spawn::feed_until`]): the run's
    /// custody of its offers is fenced.
    Stopped,
}

/// What a node is told by its claimed feeder ([`Spawn::feed_until_observed`]):
/// the run, and the conversation that run's own agy named in its `init`
/// event. It is called outside the run's custody lock, so custody, checked
/// when the `init` was read, may have ended by the time it runs. `Err` when
/// the node could not bind it: the feeder tells it again on its next read;
/// once it returned `Ok`, never again.
pub type ConversationObserver<'a> = dyn FnMut(Id, &str) -> Result<()> + 'a;

/// How far a claimed feeder got reading its run's report for agy's `init`.
#[derive(Clone, Debug, PartialEq, Eq)]
enum InitRead {
    /// No complete line names the conversation yet.
    Waiting,
    Named(String),
    /// It never will be read from this report, and why.
    Never(String),
}

/// How much of its report a feeder reads looking for agy's `init`, which
/// is the first event agy writes.
const INIT_READ_LIMIT: usize = 1 << 20;

/// A claimed feeder's reader of its own run's report (`<name>.report`, the
/// agent's stdout) for agy's `init` event ([`super::agy::stream_start`]).
///
/// The bytes are this run's. The report is read only while the run holds
/// custody of the offer sidecar, with the sidecar locked
/// ([`super::handoff::Handoff::while_in_custody`]). The zooid's contexts share
/// the path, but a launch removes and rewrites it only when no parented run
/// of the zooid lacks its end (the launch refuses otherwise). A parent
/// finishes a run ([`Spawn::finish`]) by fencing its custody before it
/// records its end, and a fenced run takes no custody again. So while a run
/// holds custody, no other run's script has written its report. The reader
/// also keeps the one file it opened, and reads nothing more once the path
/// names another. Only complete lines are read: a line still being written
/// is read whole on a later read.
struct InitReader {
    path: PathBuf,
    /// Whose `init` it reads: agy's, or Claude's
    /// ([`super::claude_feed::stream_start`]).
    provider: Provider,
    /// The file opened, and its device and inode.
    file: Option<(std::fs::File, (u64, u64))>,
    buffer: Vec<u8>,
    /// How much of `buffer` is complete lines already read.
    scanned: usize,
    verdict: Option<InitRead>,
}

/// Agy children inherit the unit's hook command and run id, but their
/// conversation is not the one the node bound. Use the same first complete
/// init as the feeder, including before a first delivery exists.
pub(super) fn agy_parent_matches(report: &Path, conversation: &str) -> bool {
    let mut reader = InitReader::new(report.to_owned(), Provider::Agy);
    matches!(reader.advance(), InitRead::Named(id) if id == conversation)
}

impl InitReader {
    fn new(path: PathBuf, provider: Provider) -> Self {
        Self {
            path,
            provider,
            file: None,
            buffer: Vec::new(),
            scanned: 0,
            verdict: None,
        }
    }

    fn advance(&mut self) -> InitRead {
        if let Some(verdict) = &self.verdict {
            return verdict.clone();
        }
        let read = self.read();
        if read != InitRead::Waiting {
            self.verdict = Some(read.clone());
        }
        read
    }

    fn read(&mut self) -> InitRead {
        use std::io::Read as _;
        use std::os::unix::fs::MetadataExt as _;
        let identity = |metadata: &std::fs::Metadata| (metadata.dev(), metadata.ino());
        let path = self.path.display();
        if self.file.is_none() {
            let file = match std::fs::File::open(&self.path) {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return InitRead::Waiting
                }
                Err(error) => return InitRead::Never(format!("open {path}: {error}")),
            };
            let opened = match file.metadata() {
                Ok(metadata) => identity(&metadata),
                Err(error) => return InitRead::Never(format!("stat {path}: {error}")),
            };
            self.file = Some((file, opened));
        }
        let Some((file, opened)) = self.file.as_mut() else {
            return InitRead::Waiting;
        };
        match std::fs::metadata(&self.path) {
            Ok(metadata) if identity(&metadata) == *opened => {}
            Ok(_) => {
                return InitRead::Never(format!(
                    "{path} names another file than the one this run's feeder opened"
                ))
            }
            Err(error) => {
                return InitRead::Never(format!("{path} went away while it was read: {error}"))
            }
        }
        // A hook may open a long-running parent's report from the start.
        // Never read the rest of its turns to identify the first event.
        let remaining = (INIT_READ_LIMIT + 1).saturating_sub(self.buffer.len());
        if let Err(error) = file.take(remaining as u64).read_to_end(&mut self.buffer) {
            return InitRead::Never(format!("read {path}: {error}"));
        }
        while let Some(end) = self.buffer[self.scanned..]
            .iter()
            .position(|&byte| byte == b'\n')
        {
            let line = &self.buffer[self.scanned..self.scanned + end];
            self.scanned += end + 1;
            let start = match self.provider {
                Provider::Claude => super::claude_feed::stream_start(line),
                Provider::Codex => super::codex_feed::stream_start(line),
                _ => super::agy::stream_start(line),
            };
            match start {
                super::agy::StreamStart::Init(conversation) => {
                    return InitRead::Named(conversation)
                }
                super::agy::StreamStart::Unnamed => {
                    return InitRead::Never(
                        "the agent's init event names no usable conversation".into(),
                    )
                }
                super::agy::StreamStart::Result => {
                    return InitRead::Never(
                        "a turn ended before the agent named its conversation".into(),
                    )
                }
                super::agy::StreamStart::Other => {}
            }
        }
        if self.buffer.len() > INIT_READ_LIMIT {
            return InitRead::Never(format!(
                "no init event in the first {INIT_READ_LIMIT} bytes of {path}"
            ));
        }
        InitRead::Waiting
    }
}

/// Whether process `pid` is still there. An exited process not yet reaped
/// (a zombie) is not: `kill(pid, 0)` succeeds for it, so its state is read.
fn process_alive(pid: u32) -> bool {
    let Ok(raw) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 sends nothing; it only checks that the process exists.
    if unsafe { libc::kill(raw, 0) } != 0 {
        // EPERM: it exists, and is not ours to signal.
        return std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
    }
    // The state follows the command name, which ends at the last ')'.
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => !stat
            .rsplit_once(')')
            .is_some_and(|(_, rest)| rest.trim_start().starts_with(['Z', 'X'])),
        Err(_) => true,
    }
}

/// How long a fed resident's agent has to exit after its feeder closed its
/// input as its context ended, before the feeder has its unit stopped.
/// Once the context is over no tool runs (PreToolUse refuses every call) and
/// no model call starts (PreInvocation ends the turn first), so what is left is the
/// model call under way and agy's own shutdown: in every earlier rollover
/// (log of 1 Dec 2026) the agent was gone within the minute its input
/// closed. Five minutes is that several times over. An agy with a background
/// task still running does not exit at all: it waits for the task, and when
/// the task's completion cannot be delivered past the limit, it retries in a
/// loop (runs 8118a74c and e90ba275, 3 Dec 2026; run e790ebeb's 40 hours of
/// empty error steps).
pub const INPUT_CLOSED_GRACE: Duration = Duration::from_secs(5 * 60);

/// What a fed resident's feeder watches once it has closed the agent's
/// input as its context ended ([`Spawn::outlive_input`]).
#[derive(Clone, Debug)]
pub struct AgentWatch {
    pub name: String,
    pub run: Id,
    /// The agent's process id: the unit's main process, which the script
    /// passes the feeder as `$$` before it execs the agent.
    pub agent: u32,
    /// How long the agent has to exit ([`INPUT_CLOSED_GRACE`]).
    pub grace: Duration,
    /// Between two looks.
    pub poll: Duration,
}

/// How an agent whose input closed ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentEnd {
    /// It exited within its grace.
    Exited,
    /// It had not exited at the end of its grace: the run was tagged
    /// [`TAG_STOPPED_UNEXITED_RUN`] and its unit's stop was asked for.
    Stopped,
}

/// Write `bytes` to an unbuffered agent stdin sink, distinguishing a proven
/// zero-byte `BrokenPipe` (closed OS pipe `EPIPE` or hosted input fenced
/// before writing any byte) from any partial write, flush error, or other I/O
/// failure. Callers must pass an unbuffered sink whose `write` reports
/// positive progress before any `BrokenPipe` (not `LineWriter`).
pub(super) fn write_stdin_bytes(
    out: &mut dyn std::io::Write,
    bytes: &[u8],
) -> std::result::Result<(), super::handoff::StdinWriteError> {
    use super::handoff::StdinWriteError;
    use std::io::ErrorKind;

    let mut written = 0usize;
    while written < bytes.len() {
        match out.write(&bytes[written..]) {
            Ok(0) => {
                return Err(StdinWriteError::Ambiguous(anyhow!(
                    "write zero bytes to agent input after {written} byte(s)"
                )));
            }
            Ok(n) => written += n,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) if written == 0 && error.kind() == ErrorKind::BrokenPipe => {
                let detail = match error.raw_os_error() {
                    Some(code) => format!("os error {code}"),
                    None => "fenced/synthetic".to_owned(),
                };
                return Err(StdinWriteError::NotSubmitted(anyhow!(
                    "the agent's input closed before any byte was written ({detail}): {error}"
                )));
            }
            Err(error) => {
                return Err(StdinWriteError::Ambiguous(anyhow!(
                    "writing agent input failed after {written} byte(s): {error}"
                )));
            }
        }
    }
    out.flush().map_err(|error| {
        StdinWriteError::Ambiguous(anyhow!(
            "flushing agent input failed after {written} byte(s): {error}"
        ))
    })
}

/// Write `text` in `provider`'s stream-json input format to an unbuffered
/// agent stdin sink, preserving zero-byte non-submission evidence.
fn send_stdin_as(
    provider: Provider,
    out: &mut dyn std::io::Write,
    text: &str,
) -> std::result::Result<(), super::handoff::StdinWriteError> {
    let event = match provider {
        Provider::Claude => super::claude_feed::user_message(text),
        _ => super::agy::user_event(text),
    };
    write_stdin_bytes(out, event.as_bytes())
}

/// Write `text` as one user event: whether all of it was written and
/// flushed. Anything less is doubt, and an event in doubt counts as not
/// shown: showing news twice is cheap, losing it is not.
fn send(out: &mut dyn std::io::Write, text: &str) -> bool {
    send_as(Provider::Agy, out, text)
}

/// [`send`] in the event format of `provider`'s stream-json input.
fn send_as(provider: Provider, out: &mut dyn std::io::Write, text: &str) -> bool {
    send_stdin_as(provider, out, text).is_ok()
}

/// A fed Claude's feeder's own reading of its run: its report, its
/// session, and where its last write went in.
struct ClaudeFeed {
    report: super::claude_feed::ReportReader,
    session: String,
    /// The report's length when the last event was written: a turn that
    /// event began has ended once a `result` starts at or after it.
    written_at: u64,
    /// The last event went in mid-turn, and the session's transcript does
    /// not show it taken in yet: the CLI holds it queued, and may make it
    /// the next turn, so the result that follows the write is no turn's end
    /// for it ([`super::claude_feed::taken_in`]). A claimed feeder's only.
    steered: bool,
    /// The held offer's lack of evidence was told once.
    told_held: Option<String>,
    /// Which of the report's quota readings were recorded.
    quota: super::claude_feed::QuotaWatch,
}

fn ids_text(items: &[NewsItem]) -> String {
    items
        .iter()
        .map(|item| format!("{:x}", item.id))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Bytes kept free in a news event for what is said after its items.
const FEED_TAIL_BYTES: usize = 1_024;

/// One feeder event: the news items not delivered before, as many as fit
/// in one user event ([`super::wake_files::EVENT_BYTES`]), and how many of
/// `items` it holds. Nothing that waits is kept by the feeder: each read
/// derives the news again. An unread message is still unread then, so it
/// comes in a later turn; anything else is the source's current state, so
/// one replaced before the next read comes as its replacement and the one
/// it replaced is not shown. The event says which waits, and how. An item
/// larger than an event alone is shown cut, marked delivered, and the cut
/// names where the whole of it is.
fn feed_text(name: &str, items: &[NewsItem]) -> (String, usize) {
    let cap = super::wake_files::EVENT_BYTES - FEED_TAIL_BYTES;
    let mut text = format!(
        "News for {name}, between your turns. A message comes at least once, now and then \
         twice, and stays unread until you `message_ack` it (from {name}). Anything else is \
         what Orient sees as it is read: one that changes before it is shown is shown as it \
         is then.\n\n"
    );
    let mut held = 0;
    for item in items {
        let body = item.text.trim_end();
        if text.len() + body.len() + 1 <= cap {
            text.push_str(body);
            text.push('\n');
            held += 1;
            continue;
        }
        if held == 0 {
            let mut end = cap.saturating_sub(text.len()).min(body.len());
            while !body.is_char_boundary(end) {
                end -= 1;
            }
            text.push_str(&body[..end]);
            let whole = if item.unread_message {
                format!("Its whole text is in `message_list` (reader {name}).")
            } else {
                format!(
                    "It is not a message, so `message_list` does not hold it; `orient_poll` \
                     (persona {name}, peek true) shows it again while it is still news, and \
                     the faculty it is from (Goals, Discord, Mail, Teams) holds it whole. \
                     This feeder keeps no copy."
                )
            };
            text.push_str(&format!(
                "\n[This item was cut here: it is {} bytes, more than one news turn holds, and \
                 only its first {end} are shown. {whole}]\n",
                body.len()
            ));
            held = 1;
        }
        break;
    }
    let waiting = &items[held..];
    let messages = waiting.iter().filter(|item| item.unread_message).count();
    let others = waiting.len() - messages;
    if messages > 0 {
        text.push_str(&format!(
            "\n{messages} more message(s) did not fit in this turn: they stay unread, and a \
             later news turn brings them.\n"
        ));
    }
    if others > 0 {
        text.push_str(&format!(
            "\n{others} more item(s) that are not messages did not fit in this turn. They are \
             current state, read again at the next poll: one replaced before then comes as its \
             replacement, and the one it replaced is not shown.\n"
        ));
    }
    (text, held)
}

/// Configured Spawn operations.
#[derive(Clone)]
pub struct Spawn {
    storage: Storage,
    launch: LaunchConfig,
    launcher: Arc<dyn Launcher>,
    renderer: Arc<dyn Renderer>,
    news: Arc<dyn NewsSource>,
}

impl Spawn {
    pub fn new(storage: Storage, launch: LaunchConfig) -> Self {
        Self {
            storage,
            launch,
            launcher: Arc::new(SystemdLauncher),
            renderer: Arc::new(LibraryRenderer::default()),
            news: Arc::new(OrientNews),
        }
    }

    pub fn with_news(mut self, news: Arc<dyn NewsSource>) -> Self {
        self.news = news;
        self
    }

    /// The storage every operation reads and writes through.
    pub fn storage(&self) -> &Storage {
        &self.storage
    }

    pub(super) fn has_scoped_transport(&self) -> bool {
        self.launch.parent_owned && self.launch.hosted_mcp.is_some()
    }

    pub fn with_launcher(mut self, launcher: Arc<dyn Launcher>) -> Self {
        self.launcher = launcher;
        self
    }

    pub fn with_renderer(mut self, renderer: Arc<dyn Renderer>) -> Self {
        self.renderer = renderer;
        self
    }

    /// Launch the zooid a brief names. Refuses while its persona is live.
    /// This is a library operation. `zooid spawn` only declares placement.
    pub fn run(&self, request: &RunRequest) -> Result<Launched> {
        self.run_for_goal(request, None)
    }

    /// [`Self::run`] for a zooid born of a goal: its id, the revision its
    /// brief was rendered from, and the goal's tint (its title and purpose).
    /// The run notes its launch on the goal, and its wake is tinted by the
    /// goal rather than the brief's opening.
    pub(super) fn run_for_goal(
        &self,
        request: &RunRequest,
        goal: Option<(Id, Vec<Id>, String)>,
    ) -> Result<Launched> {
        let (goal, about) = match goal {
            Some((goal, revision, about)) => (Some((goal, revision)), about),
            None => (None, super::about(&request.brief).to_owned()),
        };
        let brief = Brief {
            about,
            text: request.brief.clone(),
            goal,
        };
        self.launch(
            brief,
            &request.workdir,
            &request.effort,
            &request.spawner,
            request.provider,
            request.cover,
            &request.zooid,
        )
    }

    /// `zooid goal`: spawn the zooid for a goal's current revision, which
    /// declares it and starts nothing, as [`Self::spawn`] does. The brief is
    /// rendered from the goal ([`super::goal_brief`]); the zooid records the
    /// goal and the revision, and the spawner notes the declaration on the
    /// goal. Each realisation of it notes its run there too. The goal's
    /// status is the zooid's to move: nothing here touches it.
    pub fn goal(&self, request: &GoalRequest) -> Result<super::Spawned> {
        let reading = Goals::with_storage(self.storage.clone())
            .reading(&request.goal)
            .with_context(|| format!("read goal {}", request.goal))?;
        let rendered = super::goal_brief(&reading, request.extra.as_deref());
        let mut spawned = self.spawn(&super::SpawnRequest {
            brief: Some(rendered.text),
            name: None,
            place: request.place,
            declare: request.declare.clone(),
            spawner: request.spawner.clone(),
            occurrence: None,
        })?;
        let name = spawned.name.clone();
        self.publish(super::goal_fragment(
            spawned.zooid,
            reading.goal,
            &rendered.revision,
        ))
        .with_context(|| format!("{name} is declared, but its goal link was not recorded"))?;
        let note = format!(
            "spawned {name} from goal revision {}: {}. Erlkönig can start eligible runs automatically. \
             Check placement and runs with `zooid show {name}` or `zooid_show` (name: {name}). \
             The goal's status is {name}'s to move.",
            rendered
                .revision
                .iter()
                .map(|id| format!("{id:x}"))
                .collect::<Vec<_>>()
                .join(", "),
            spawned.declaring.line(&name)
        );
        match Goals::with_storage(self.storage.clone()).note(
            &format!("{:x}", reading.goal),
            &note,
            NoteOptions {
                persona: Some(&request.spawner),
                ..Default::default()
            },
        ) {
            Ok(added) => spawned.goal_note = Some(added.note),
            Err(error) => spawned.warnings.push(format!(
                "{name} is declared, but noting it on goal {:x} failed: {error:#}",
                reading.goal
            )),
        }
        Ok(spawned)
    }

    /// Every collection route this launch resolves, as the environment
    /// variable and value the unit exports.
    fn pinned_routes(&self) -> Result<Vec<(String, String)>> {
        let mut routes = Vec::new();
        for (scope, _) in crate::collection_names::table() {
            let handle = match self.storage.collection_handle(scope) {
                Ok(handle) => handle,
                // A workspace leaves roles it does not use unconfigured.
                Err(_) if self.storage.collection_routes().is_some() => None,
                Err(error) => return Err(error),
            };
            if let Some(handle) = handle {
                routes.push((
                    crate::collection_names::override_env_name(scope),
                    format!("blake3:{}", hex::encode(handle.raw)),
                ));
            }
        }
        Ok(routes)
    }

    /// The concrete provider, the quota account it runs on when one was
    /// chosen (`None`: the host's default login), and why, before anything
    /// is touched.
    fn resolve_provider(
        &self,
        provider: Provider,
        scheduled: bool,
    ) -> Result<(Provider, Option<String>, String)> {
        match provider {
            Provider::Claude | Provider::Codex | Provider::Mistral | Provider::Agy => {
                Ok((provider, None, format!("{} was asked for", provider.name())))
            }
            Provider::Local => match &self.launch.local {
                Some(template)
                    if names_runtime(template) && self.launch.local_max_runtime.is_none() =>
                {
                    bail!("{RUNTIME_UNSET}.")
                }
                Some(_) => Ok((provider, None, "local was asked for".to_owned())),
                None => bail!("{LOCAL_UNCONFIGURED}. Nothing was started."),
            },
            Provider::Auto => {
                let view = crate::quota::operations::Quota::with_storage(self.storage.clone())
                    .show()
                    .context("--provider auto reads the quota faculty")?;
                let mut offers = self.launch.runnable_offers();
                if scheduled {
                    offers.retain(|offer| {
                        matches!(offer.provider, Provider::Claude | Provider::Codex)
                    });
                }
                let choice = choose_provider(&view, &offers)?;
                Ok((choice.provider, choice.account, choice.reason))
            }
        }
    }

    /// The prompt, and how its cover was sized when the launch asked for a
    /// share of the context window. Without one the wake is the plain cover
    /// and nothing is looked up. With one, the target is `percent` of `W`;
    /// fixed text is measured by a wake with no journal budget. The journal
    /// gets the remaining target, initially at least
    /// [`cover::MIN_MEMORY_CHARS`], and a task's Knowledge readings their own
    /// allowance beside it. If the whole prompt is then
    /// estimated above `W` less the headroom, the memory part is rendered
    /// once more aimed at that line, possibly with no memory at all, and the
    /// second render replaces the first. Every figure is an estimate, the
    /// line is an aim and not an observed limit, and nothing is refused.
    fn size_cover(
        &self,
        provider: Provider,
        model: Option<&str>,
        tint: Option<&WakeTint>,
        preferred_author: Option<Id>,
        wish: CoverWish,
        assemble: &dyn Fn(&str) -> String,
    ) -> Result<(String, String, Option<CoverRecord>)> {
        let wake = |memory_chars| {
            self.renderer
                .wake(&self.storage, tint, memory_chars, preferred_author)
        };
        let has_readings = tint.is_some() || preferred_author.is_some();
        let Some(percent) = wish.percent else {
            let delivered = wake(PLAIN_MEMORY_CHARS)?;
            let prompt = assemble(&delivered);
            return Ok((delivered, prompt, None));
        };
        let window = match self.window(provider, model, wish.window) {
            Ok(window) => window,
            Err(why) => {
                let delivered = wake(PLAIN_MEMORY_CHARS)?;
                let cover_chars = delivered.chars().count();
                let prompt = assemble(&delivered);
                let summary = format!(
                    "cover {percent}%: no context window is known for {} {} ({why}), so it was \
                     rendered at the plain size, {PLAIN_MEMORY_CHARS} journal characters; \
                     --window N gives one",
                    provider.name(),
                    model.unwrap_or("(no model named)")
                );
                return Ok((
                    delivered,
                    prompt,
                    Some(CoverRecord {
                        percent,
                        window: None,
                        window_source: why,
                        calibration: None,
                        target_chars: None,
                        fixed_chars: None,
                        memory_budget: PLAIN_MEMORY_CHARS,
                        cover_chars,
                        estimate: None,
                        headroom: None,
                        reduction: None,
                        summary,
                    }),
                ));
            }
        };
        let calibration = cover::calibration(provider.name(), model);
        let ratio = calibration.chars_per_token;
        let (overhead, overhead_basis) = cover::overhead(provider.name());
        let target = cover::target_chars(percent, window.tokens, ratio);
        let fixed = wake(0)?.chars().count();
        let mut budget = cover::memory_budget(target, fixed);
        let mut delivered = wake(budget)?;
        let mut prompt = assemble(&delivered);
        let mut estimate = cover::estimate_tokens(prompt.chars().count(), ratio, overhead);
        // The context ends before the window where spawn ends it (fed Codex,
        // Claude); agy's ends only when agy compacts, at all of it.
        let end_percent = match provider {
            Provider::Codex => super::codex_feed::DEFAULT_CONTEXT_PERCENT,
            Provider::Claude => self.launch.claude_context_percent,
            _ => 100,
        };
        let end = cover::end_tokens(window.tokens, end_percent);
        let aim = cover::aim_tokens(end);
        let mut reduction = None;
        if estimate > aim {
            let rendered = delivered.chars().count().saturating_sub(fixed);
            let smaller = cover::reduced_budget(rendered, estimate, aim, ratio);
            // What was rendered over the fixed sections is journal and
            // readings together; a task's wake has both.
            let smaller = if has_readings {
                cover::journal_budget(smaller)
            } else {
                smaller
            };
            let again = wake(smaller)?;
            let again_prompt = assemble(&again);
            let again_estimate =
                cover::estimate_tokens(again_prompt.chars().count(), ratio, overhead);
            let mut text = format!(
                "the prompt was estimated at {estimate} tokens, above {aim} (the context ends \
                 at {end}, {end_percent}% of W {}, less {}% headroom for the work), so the \
                 memory part was rendered once more: budget {budget} -> {smaller} characters, \
                 estimate {again_estimate} tokens",
                window.tokens,
                cover::HEADROOM * 100.0
            );
            if again_estimate > window.tokens {
                text.push_str(&format!(
                    "; still estimated above the whole window of {} tokens{}, launched anyway: \
                     an estimate, not a refusal",
                    window.tokens,
                    if smaller == 0 {
                        " even with no memories"
                    } else {
                        ""
                    }
                ));
            }
            reduction = Some(text);
            budget = smaller;
            delivered = again;
            prompt = again_prompt;
            estimate = again_estimate;
        }
        let cover_chars = delivered.chars().count();
        let readings = if has_readings {
            format!(
                " and up to {} for Knowledge readings",
                crate::knowledge::recall::readings_allowance(budget)
            )
        } else {
            String::new()
        };
        let mut summary = format!(
            "cover {percent}% of a {} token window ({}): target {target} characters at {ratio} \
             characters per token ({}); fixed wake {fixed} characters, journal budget \
             {budget}{readings}, cover {cover_chars} characters{}; whole prompt estimated at {estimate} \
             tokens with {overhead} tokens of harness overhead ({overhead_basis})",
            window.tokens,
            window.source,
            calibration.basis,
            if cover_chars > target {
                ", over its target (fixed sections render whole)"
            } else {
                ""
            }
        );
        if let Some(reduction) = &reduction {
            summary.push_str("; ");
            summary.push_str(reduction);
        }
        Ok((
            delivered,
            prompt,
            Some(CoverRecord {
                percent,
                window: Some(window.tokens),
                window_source: window.source,
                calibration: Some(calibration),
                target_chars: Some(target),
                fixed_chars: Some(fixed),
                memory_budget: budget,
                cover_chars,
                estimate: Some(estimate),
                headroom: Some(cover::HEADROOM),
                reduction,
                summary,
            }),
        ))
    }

    /// The worker model's context window, from the first source that gives
    /// one: `--window`; the provider's own configuration for the model
    /// (codex's catalog, the window spawn writes for mistral); a value the
    /// provider reported at the end of an earlier run of the same provider
    /// and model, the latest. A local run takes `--window` only. `Err` says
    /// why no source gave one; nothing invents a window.
    fn window(
        &self,
        provider: Provider,
        model: Option<&str>,
        flag: Option<u64>,
    ) -> std::result::Result<cover::Window, String> {
        if let Some(tokens) = flag {
            return Ok(cover::Window {
                tokens,
                source: "--window".to_owned(),
            });
        }
        let mut why = Vec::new();
        match provider {
            Provider::Local => {
                return Err("a local run takes its window from --window only".to_owned());
            }
            Provider::Agy => {
                return Ok(cover::Window {
                    tokens: self.launch.agy_window,
                    source: "the window an agy zooid's context is measured against \
                             (SPAWN_AGY_WINDOW, default Gemini 4 Neon's 512K)"
                        .to_owned(),
                });
            }
            Provider::Mistral => {
                return Ok(cover::Window {
                    tokens: MISTRAL_CONTEXT_TOKENS,
                    source: "the max_context_length spawn writes into the run's vibe \
                             configuration"
                        .to_owned(),
                });
            }
            Provider::Codex => match (model, &self.launch.codex_models) {
                (Some(model), Some(path)) => {
                    match cover::codex_catalog_window(path, model, self.launch.codex_context_window)
                    {
                        Ok(window) => return Ok(window),
                        Err(error) => why.push(error),
                    }
                }
                (None, Some(path)) => {
                    match cover::codex_catalog_least_window(path, self.launch.codex_context_window)
                    {
                        Ok(window) => return Ok(window),
                        Err(error) => why.push(format!(
                            "no codex model is named (SPAWN_CODEX_MODEL), and {error}"
                        )),
                    }
                }
                (None, None) => why.push(
                    "no codex model is named (SPAWN_CODEX_MODEL) and no codex model catalog \
                     is configured"
                        .to_owned(),
                ),
                (Some(_), None) => why.push("no codex model catalog is configured".to_owned()),
            },
            _ => {}
        }
        let Some(model) = model else {
            why.push("no model is named to look up a recorded window for".to_owned());
            return Err(why.join("; "));
        };
        match self.recorded_window(provider.name(), model) {
            Ok(Some(window)) => Ok(window),
            Ok(None) => {
                why.push(format!(
                    "no settled {} run of {model} has recorded one",
                    provider.name()
                ));
                Err(why.join("; "))
            }
            Err(error) => {
                why.push(format!("reading recorded windows failed: {error:#}"));
                Err(why.join("; "))
            }
        }
    }

    /// The latest context window a settled run of this provider and model
    /// recorded, with that run and its end. Its age refuses nothing.
    fn recorded_window(&self, provider: &str, model: &str) -> Result<Option<cover::Window>> {
        self.observe(|facts, _| {
            let latest = find!(
                (run: Id, window: Inline<inlineencodings::U256BE>, at: IntervalValue),
                pattern!(facts, [{ ?run @
                    attrs::provider: provider,
                    attrs::model: model,
                    attrs::context_window: ?window,
                    metadata::finished_at: ?at,
                }])
            )
            .filter_map(|(run, window, at)| {
                let window = window.try_from_inline::<u64>().ok()?;
                let (from, _) = at.try_from_inline::<(Epoch, Epoch)>().ok()?;
                Some((from, run, window, at))
            })
            .max_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
            Ok(latest.map(|(_, run, tokens, at)| cover::Window {
                tokens,
                source: format!(
                    "reported by {provider} for {model} at the end of run {run:x}, {}",
                    crate::care::format_time(at)
                ),
            }))
        })
    }

    /// The agent command line for a provider, the environment it runs in,
    /// and whether its stdout is the report. Every concrete provider has its
    /// own arm; `auto` is refused, and `local` without an executor, never
    /// sent to claude.
    fn agent(&self, provider: Provider, effort: &str, files: &RunFiles) -> Result<AgentLine> {
        let text = |path: &Path| path.display().to_string();
        Ok(match provider {
            Provider::Codex if files.fed => AgentLine {
                argv: vec![text(&self.launch.codex), "app-server".to_owned()],
                env: vec![("CODEX_HOME".to_owned(), text(&files.codex_home))],
                secrets: Vec::new(),
                stdout_is_report: true,
            },
            Provider::Codex => {
                // codex has no `max`; `xhigh` is its highest.
                let effort = if effort == "max" { "xhigh" } else { effort };
                let mut argv = vec![
                    text(&self.launch.codex),
                    "exec".to_owned(),
                    "--dangerously-bypass-approvals-and-sandbox".to_owned(),
                    "--skip-git-repo-check".to_owned(),
                ];
                if let Some(model) = &self.launch.codex_model {
                    argv.extend(["-m".to_owned(), model.clone()]);
                }
                if let Some(window) = self.launch.codex_context_window {
                    argv.extend(["-c".to_owned(), format!("model_context_window={window}")]);
                }
                argv.extend([
                    "-c".to_owned(),
                    format!("model_reasoning_effort={effort}"),
                    "-o".to_owned(),
                    text(&files.report),
                    "-".to_owned(),
                ]);
                AgentLine {
                    argv,
                    env: vec![("CODEX_HOME".to_owned(), text(&files.codex_home))],
                    secrets: Vec::new(),
                    stdout_is_report: false,
                }
            }
            Provider::Mistral => AgentLine {
                // The prompt is read from its file and the model's last reply
                // is stdout; vibe leaves usage and cost in export.json under
                // the output directory on every exit, for settlement.
                argv: vec![
                    text(&self.launch.vibe),
                    "--workdir".to_owned(),
                    text(&files.workdir),
                    "--trust".to_owned(),
                    "--auto-approve".to_owned(),
                    "--model".to_owned(),
                    self.launch.mistral_model.clone(),
                    "--max-price".to_owned(),
                    format!("{}", self.launch.mistral_max_price),
                    "--output".to_owned(),
                    "text".to_owned(),
                    "--output-dir".to_owned(),
                    text(&files.vibe_out),
                    "--prompt-file".to_owned(),
                    text(&files.prompt),
                ],
                env: vec![("VIBE_HOME".to_owned(), text(&files.vibe_home))],
                // Known limit: vibe's own bash tool inherits this variable,
                // so a zooid's shell can read the key, as a codex zooid can
                // read its linked auth.json. Settlement and the MCP server
                // never hold it (the script unsets it for every branch).
                secrets: vec![(
                    "MISTRAL_API_KEY".to_owned(),
                    self.launch.mistral_key_secret.clone(),
                )],
                stdout_is_report: true,
            },
            Provider::Agy => {
                // Non-fed agy receives its first input as a `--print=<prompt>`
                // argument constructed by `unit_script` from the prompt file
                // (with `/dev/null` on stdin): agy takes `-p -` literally as
                // `"-"`, and treats `-p "--help"` as a flag, while `--print=`
                // delivers arbitrary text literally. Its wake is read by tools
                // from part files so the first input stays small. The result
                // object is stdout; settlement reads the reply, usage and
                // conversation id from it.
                // A fed resident reads user events from the feeder and
                // writes events: its run spans many turns. Its prompt is the
                // feeder's first event, so it has no `--print=` / `-p`: agy
                // refuses a command-line prompt beside `--input-format
                // stream-json` (exit 2).
                let mut argv = vec![text(&self.launch.agy)];
                if files.fed {
                    argv.extend(["--input-format".to_owned(), "stream-json".to_owned()]);
                }
                argv.extend([
                    "--output-format".to_owned(),
                    if files.fed { "stream-json" } else { "json" }.to_owned(),
                    "--dangerously-skip-permissions".to_owned(),
                    "--disable-slash-commands".to_owned(),
                    "--effort".to_owned(),
                    effort.to_owned(),
                    "--settings".to_owned(),
                    text(&files.settings),
                ]);
                if let Some(model) = &self.launch.agy_model {
                    argv.extend(["--model".to_owned(), model.clone()]);
                }
                if let Some(conversation) = &files.agy_conversation {
                    argv.extend(["--conversation".to_owned(), conversation.clone()]);
                }
                AgentLine {
                    argv,
                    // agy reads everything from $HOME/.gemini, always: the
                    // zooid's own home, never the host's.
                    env: vec![
                        ("HOME".to_owned(), text(&files.agy_home)),
                        (
                            "AGY_CLI_AUTO_COMPACT_OVERRIDE".to_owned(),
                            super::agy::COMPACT_AT.to_owned(),
                        ),
                        (
                            "AGY_CLI_FORCE_FILE_TOKEN_STORAGE".to_owned(),
                            "1".to_owned(),
                        ),
                        ("AGY_CLI_DISABLE_AUTO_UPDATE".to_owned(), "1".to_owned()),
                    ],
                    secrets: Vec::new(),
                    stdout_is_report: true,
                }
            }
            Provider::Claude => {
                let mut argv = vec![
                    text(&self.launch.claude),
                    "-p".to_owned(),
                    "--model".to_owned(),
                    self.launch.model.clone(),
                    "--effort".to_owned(),
                    effort.to_owned(),
                ];
                // The session is the run's, chosen at launch: its transcript
                // is found by it even when no result names it.
                if let Some(session) = &files.claude_session {
                    argv.extend(["--session-id".to_owned(), session.clone()]);
                }
                argv.extend([
                    "--dangerously-skip-permissions".to_owned(),
                    "--strict-mcp-config".to_owned(),
                    "--mcp-config".to_owned(),
                    text(&files.mcp_config),
                    "--settings".to_owned(),
                    text(&files.settings),
                ]);
                if files.fed {
                    // A fed resident reads user events from its feeder, and
                    // writes its events to the report, where the feeder reads
                    // its turns ([`super::claude_feed`]). The CLI takes
                    // stream-json output in print mode only with --verbose.
                    argv.extend([
                        "--input-format".to_owned(),
                        "stream-json".to_owned(),
                        "--verbose".to_owned(),
                    ]);
                }
                argv.extend([
                    // One result object on stdout, or a fed run's stream
                    // ending in one: settlement records its last `result`
                    // text as the report, as the text format's stdout was,
                    // and the window the CLI reports.
                    "--output-format".to_owned(),
                    if files.fed { "stream-json" } else { "json" }.to_owned(),
                ]);
                AgentLine {
                    argv,
                    // A fed Claude's context ends at its share of the window,
                    // after a turn ([`super::claude_feed::Turns::over`]), not
                    // in a summary Claude writes mid-turn. A compaction still
                    // ends it, should one come.
                    env: if files.fed {
                        vec![("DISABLE_AUTO_COMPACT".to_owned(), "1".to_owned())]
                    } else {
                        Vec::new()
                    },
                    secrets: Vec::new(),
                    stdout_is_report: true,
                }
            }
            Provider::Local => {
                let Some(template) = &self.launch.local else {
                    bail!("{LOCAL_UNCONFIGURED}");
                };
                let runtime = match self.launch.local_max_runtime {
                    Some(seconds) => seconds.to_string(),
                    None if names_runtime(template) => bail!("{RUNTIME_UNSET}"),
                    None => String::new(),
                };
                let values = [
                    ("{prompt}", text(&files.prompt)),
                    // The run's report file: settlement reads a local
                    // run's closing message from the same file it reads a
                    // hosted run's report from.
                    ("{message}", text(&files.report)),
                    ("{name}", files.name.clone()),
                    ("{effort}", effort.to_owned()),
                    ("{script}", text(&files.script)),
                    ("{runtime}", runtime),
                    (
                        "{resume}",
                        files
                            .resume
                            .map(|node| format!("{node:x}"))
                            .unwrap_or_default(),
                    ),
                    ("{brief}", text(&files.brief)),
                    ("{spawner}", files.spawner.clone()),
                ];
                let argv = template
                    .iter()
                    .map(|word| {
                        values
                            .iter()
                            .fold(word.clone(), |word, (key, value)| word.replace(key, value))
                    })
                    .collect();
                // The executor may write the message file; its stdout goes to
                // the unit's log. No file, or an empty one, is no message.
                AgentLine {
                    argv,
                    env: Vec::new(),
                    secrets: Vec::new(),
                    stdout_is_report: false,
                }
            }
            Provider::Auto => bail!(
                "{} is a policy, not an agent: it is resolved before a command line is built",
                provider.name()
            ),
        })
    }

    /// Whether an agy launch of `spawn` continues the conversation of its
    /// latest agy run. Only when that run recorded its conversation
    /// (`session/<id>`), ran in the same workdir (agy scopes conversations
    /// to it), its whole transcript in the zooid's home shows no summary and
    /// no full context, and no agy run that named the conversation was
    /// recorded at settlement as its context's end; otherwise the
    /// launch starts fresh into the cover, and the reason says which.
    fn agy_resume(&self, spawn: Id, workdir: &str, home: &Path) -> AgyResume {
        let fresh = |reason: String| AgyResume {
            conversation: None,
            start: None,
            reason,
        };
        let latest = self.observe(|facts, reader| {
            let mut runs = find!(
                (run: Id, started: IntervalValue),
                pattern!(facts, [{ ?run @
                    metadata::tag: KIND_RUN,
                    attrs::of: spawn,
                    attrs::provider: Provider::Agy.name(),
                    metadata::started_at: ?started,
                }])
            )
            .filter_map(|(run, started)| {
                let (from, _) = started.try_from_inline::<(Epoch, Epoch)>().ok()?;
                Some((from, run, started))
            })
            .collect::<Vec<_>>();
            runs.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
            Ok(runs
                .pop()
                .map(|(_, run, started)| run_view(facts, reader, run, started)))
        });
        let run = match latest {
            Ok(Some(run)) => run,
            Ok(None) => return fresh("fresh: no earlier agy run of this zooid".to_owned()),
            Err(error) => {
                return fresh(format!("fresh: reading earlier runs failed: {error:#}"));
            }
        };
        // A context ended on purpose, by a despawn or a rest, is not taken
        // up again: only one interrupted mid-context is (CC, 30 Nov: a
        // despawn is a goodbye, and nobody wanted a resume).
        if let Some(since) = run
            .started
            .and_then(|at| at.try_from_inline::<(Epoch, Epoch)>().ok())
            .map(|(from, _)| from)
        {
            match self.rested_since(spawn, since) {
                Ok(Some(rest)) => {
                    return fresh(format!(
                        "fresh: it was put at rest (declaration {rest:x}) after its latest agy \
                         run {:x} began, which ended that context",
                        run.id
                    ))
                }
                Ok(None) => {}
                Err(error) => {
                    return fresh(format!(
                        "fresh: whether it was put at rest since its latest agy run began is \
                         unknown: {error:#}"
                    ))
                }
            }
        }
        let conversations: Vec<&str> = run
            .source_locator
            .iter()
            .filter_map(|locator| locator.strip_prefix("session/"))
            .filter(|id| super::agy::plain_id(id))
            .collect();
        let conversation = match conversations.as_slice() {
            [one] => one.to_string(),
            [] => {
                return fresh(format!(
                    "fresh: the latest agy run {:x} recorded no conversation",
                    run.id
                ))
            }
            several => {
                return fresh(format!(
                    "fresh: the latest agy run {:x} recorded {} conversations, and nothing \
                     picks one",
                    run.id,
                    several.len()
                ))
            }
        };
        // A context that ended stays ended. Any agy run that named the
        // conversation and whose settlement recorded its context over then
        // decides, not today's reading of the transcript: a lowered growth
        // floor raised the old limit on 26 Nov 2026 and continued a
        // conversation that had ended (run 80ad63de, goal 25af8807). Over is
        // a summary ([`TAG_COMPACTED_RUN`]), a full context
        // ([`TAG_CONTEXT_FULL_RUN`]), its own end ([`TAG_LIMIT_ENDED_RUN`]),
        // or, before 5 Dec 2026, an occupancy recorded past the forecast
        // limit ([`attrs::life_occupancy`]). Without such a record the
        // transcript is read as below, and nothing is inferred from how runs
        // exited.
        let locator: TextHandle = format!("session/{conversation}").to_blob().get_handle();
        let ended = self.observe(|facts, _| {
            let mut ended = find!(
                (run: Id, started: IntervalValue),
                pattern!(facts, [{ ?run @
                    metadata::tag: KIND_RUN,
                    attrs::of: spawn,
                    attrs::provider: Provider::Agy.name(),
                    metadata::started_at: ?started,
                    crate::schemas::blockdag::source_projection::source_locator: locator,
                }])
            )
            .filter_map(|(run, started)| {
                let (from, _) = started.try_from_inline::<(Epoch, Epoch)>().ok()?;
                let tagged = |tag: Id| exists!(pattern!(facts, [{ run @ metadata::tag: tag }]));
                let why = if tagged(TAG_COMPACTED_RUN) {
                    "agy summarised it"
                } else if tagged(TAG_CONTEXT_FULL_RUN) {
                    "agy reported it full"
                } else if tagged(TAG_LIMIT_ENDED_RUN) {
                    "its context ended"
                } else if exists!(
                    (occupancy: Inline<inlineencodings::U256BE>),
                    pattern!(facts, [{ run @ attrs::life_occupancy: ?occupancy }])
                ) {
                    "its context was past the limit then kept"
                } else {
                    return None;
                };
                Some((from, run, why))
            })
            .collect::<Vec<_>>();
            ended.sort();
            Ok(ended.into_iter().next())
        });
        match ended {
            Ok(Some((_, ended, why))) => {
                return fresh(format!(
                    "fresh: conversation {conversation} ended its context: run {ended:x}'s \
                     settlement recorded that {why}, and a context that ended stays ended"
                ))
            }
            Ok(None) => {}
            Err(error) => {
                return fresh(format!(
                    "fresh: reading whether conversation {conversation} ended its context \
                     failed: {error:#}"
                ))
            }
        }
        if run.workdir.iter().all(|dir| dir != workdir) {
            return fresh(format!(
                "fresh: conversation {conversation} ran in {}, and agy scopes conversations to \
                 their workdir",
                run.workdir.join(", ")
            ));
        }
        // A transcript that ends inside a line was cut by a killed run.
        // Continuing it would put that line inside the conversation, which
        // could then never be archived whole.
        let start =
            match super::agy::transcript(home, &conversation).and_then(|path| {
                std::fs::read(&path).with_context(|| format!("read {}", path.display()))
            }) {
                Ok(bytes) if !bytes.is_empty() && !bytes.ends_with(b"\n") => {
                    return fresh(format!(
                    "fresh: conversation {conversation}'s transcript ends in an unfinished line \
                     ({} bytes after the last complete one), left by a run that was stopped \
                     while it wrote",
                    bytes.len() - bytes.iter().rposition(|&b| b == b'\n').map_or(0, |at| at + 1)
                ));
                }
                Ok(bytes) => bytes.len() as u64,
                Err(error) => {
                    return fresh(format!(
                        "fresh: conversation {conversation}'s transcript is unreadable: {error:#}"
                    ))
                }
            };
        // The whole conversation is read: a summary or a full context
        // anywhere in it, in this context's part or an earlier one, ended it.
        match super::agy::read_context_fill(home, Some(&conversation), 0) {
            Ok(Some(fill)) if fill.compacted => fresh(format!(
                "fresh: agy summarised conversation {conversation} (its transcript holds a \
                 CHECKPOINT, or a model call that read less context than the one before it), \
                 which ended its context"
            )),
            Ok(Some(fill)) if fill.context_full => fresh(format!(
                "fresh: agy reported conversation {conversation}'s context full, or could not \
                 summarise it, which ended its context"
            )),
            Ok(Some(fill)) => AgyResume {
                start: Some(start),
                reason: format!(
                    "continues conversation {conversation} at {} tokens; agy summarises it only \
                     when its window is full, which ends the context",
                    fill.occupancy
                ),
                conversation: Some(conversation),
            },
            Ok(None) => fresh(format!(
                "fresh: conversation {conversation} has no recorded model call in {}",
                home.display()
            )),
            Err(error) => fresh(format!(
                "fresh: conversation {conversation}'s transcript is unreadable: {error:#}"
            )),
        }
    }

    /// Whether the latest run that ran as `persona` left its context in the
    /// archive: ended, and, for an agent whose transcript settlement
    /// archives (agy, claude), with [`attrs::archive_imported`] recorded:
    /// the bytes an import accepted, or 0 for a context its settlement found
    /// affirmatively empty. A run with no conversation recorded is not
    /// enough, as a search that could not tell which conversation was its
    /// own records none either. No run is no previous context. `Err` says what
    /// is missing.
    fn previous_context_archived(&self, persona: Id) -> Result<std::result::Result<(), String>> {
        let latest = self.observe(|facts, reader| {
            let mut runs = find!(
                (run: Id, started: IntervalValue),
                pattern!(facts, [{ ?run @
                    metadata::tag: KIND_RUN,
                    attrs::persona: persona,
                    metadata::started_at: ?started,
                }])
            )
            .filter_map(|(run, started)| {
                let (from, _) = started.try_from_inline::<(Epoch, Epoch)>().ok()?;
                Some((from, run, started))
            })
            .collect::<Vec<_>>();
            runs.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
            Ok(runs
                .pop()
                .map(|(_, run, started)| run_view(facts, reader, run, started)))
        });
        let run = match latest {
            Ok(Some(run)) => run,
            Ok(None) => return Ok(Ok(())),
            Err(error) => return Err(error.context("reading its previous context failed")),
        };
        if !run.ended() {
            return Ok(Err(format!(
                "its previous run {:x} has no recorded end; settle it first (the settle line of \
                 its unit script)",
                run.id
            )));
        }
        let archived_here = run.provider.iter().any(|provider| {
            provider == Provider::Agy.name() || provider == Provider::Claude.name()
        });
        if !archived_here {
            // Its transcript is not archived at settlement: nothing to wait for.
            return Ok(Ok(()));
        }
        if run.archive_imported.is_empty() {
            let conversation = if run.source_locator.is_empty() {
                "none recorded".to_owned()
            } else {
                run.source_locator.join(", ")
            };
            return Ok(Err(format!(
                "its previous run {:x}'s conversation ({conversation}) is not in the archive \
                 yet{}; settling that run again retries it",
                run.id,
                run.archive_outcome
                    .last()
                    .map(|outcome| format!(" ({outcome})"))
                    .unwrap_or_default()
            )));
        }
        Ok(Ok(()))
    }

    /// The name for the zooid `spawn`. A zooid that has a stored name keeps
    /// it: a relaunch, a move or a group rename never renames it. A new one
    /// is named after the unique colony its spawner belongs to, or failing
    /// that the unique origin colony of the zooids the spawner ran as (task
    /// zooids are not colony members); otherwise it gets no prefix and the
    /// reason. Two stored names, from hosts that named it apart, refuse: the
    /// launch would have to pick one.
    ///
    /// A `given` name (`--name`) addresses someone already here; it never
    /// names someone new (decided 14 Dec 2026: "A name is a powerful thing that
    /// can carry a lot of implicit baggage and expectations"). That is the
    /// zooid holding it, or, while no zooid holds it, an active Relations
    /// persona labelled exactly with it: someone here who becomes a zooid
    /// under their own name (a window). Anything else refuses: a name
    /// another zooid holds, a name nobody holds, a zooid that has another
    /// name already.
    ///
    /// A name is one zooid: a new name another brief's zooid already holds
    /// refuses, since a second zooid on the same persona would make its
    /// runs, its rest and `zooid show` ambiguous.
    pub(super) fn naming(
        &self,
        spawn: Id,
        brief: TextHandle,
        spawner: Id,
        given: Option<&str>,
    ) -> Result<Naming> {
        let holders = |name: &str| -> Result<Vec<Id>> {
            let handle = super::text_handle(name);
            self.observe(|facts, _| {
                Ok(find!(
                    zooid: Id,
                    pattern!(facts, [{ ?zooid @ metadata::tag: KIND_SPAWN, attrs::name: handle }])
                )
                .collect())
            })
        };
        if let Some(given) = given {
            let holders = holders(given)?;
            if holders.is_empty() {
                if !self.active_persona_labelled(given)? {
                    return Err(super::no_zooid_named(given));
                }
                super::require_zooid_name(given)?;
                let stored = self.choose_name(spawn, brief, spawner)?;
                if !stored.fresh {
                    bail!(
                        "zooid {spawn:x} is named {}: a zooid is never renamed, so {given} \
                         refuses",
                        stored.name
                    );
                }
                return Ok(Naming {
                    name: given.to_owned(),
                    origin: None,
                    fresh: true,
                    unprefixed: None,
                });
            }
            if let Some(other) = holders.iter().find(|holder| **holder != spawn) {
                bail!(
                    "{given} is already the name of zooid {other:x}, from another brief: a name \
                     stays one zooid. Run that zooid's own brief, or, to change that zooid's \
                     brief, record it first with `zooid brief {given} --brief FILE`"
                );
            }
        }
        let naming = self.choose_name(spawn, brief, spawner)?;
        if !naming.fresh {
            return Ok(naming);
        }
        if let Some(other) = holders(&naming.name)?
            .into_iter()
            .find(|other| *other != spawn)
        {
            bail!(
                "{} is already the name of zooid {other:x}, from another brief: a name stays \
                 one zooid. A new zooid's name comes from its brief, so this brief needs a change; \
                 or, to change that zooid's brief, record it with `zooid brief {} --brief FILE`",
                naming.name,
                naming.name
            );
        }
        Ok(naming)
    }

    /// Whether an active Relations persona is labelled exactly `name`: by its
    /// label, not an alias or an id, and not retired.
    pub(super) fn active_persona_labelled(&self, name: &str) -> Result<bool> {
        if name.trim().is_empty() {
            return Ok(false);
        }
        let relations = Relations::with_storage(self.storage.clone());
        match relations.person_state(name)? {
            Some(state) if !state.retired => Ok(relations.label(state.person)? == name),
            _ => Ok(false),
        }
    }

    /// The name [`Self::naming`] would give `spawn`, before it checks that
    /// no other zooid holds it.
    fn choose_name(&self, spawn: Id, brief: TextHandle, spawner: Id) -> Result<Naming> {
        let (names, inherited) = self.observe(|facts, reader| {
            let (names, missing) = stored_names(facts, reader, spawn);
            if !missing.is_empty() {
                bail!(
                    "zooid {spawn:x} has a name whose text is not here yet ({}); try again \
                     once it has synced",
                    super::handle_text(missing[0])
                );
            }
            let inherited: std::collections::BTreeSet<Id> = find!(
                origin: Id,
                pattern!(facts, [
                    { _?run @ metadata::tag: KIND_RUN, attrs::of: _?parent, attrs::persona: spawner },
                    { _?parent @ attrs::origin_colony: ?origin }
                ])
            )
            .collect();
            Ok((names, inherited))
        })?;
        match names.as_slice() {
            [one] => {
                return Ok(Naming {
                    name: one.clone(),
                    origin: None,
                    fresh: false,
                    unprefixed: None,
                });
            }
            [] => {}
            several => bail!(
                "zooid {spawn:x} has {} names, from hosts that named it apart: {}. \
                 Nothing picks one; run it by its brief once the names are settled",
                several.len(),
                several.join(", ")
            ),
        }
        let relations = Relations::with_storage(self.storage.clone());
        let membership = relations.colonies_of(spawner)?;
        let unprefixed = |reason: String| Naming {
            name: super::name_for(brief),
            origin: None,
            fresh: true,
            unprefixed: Some(reason),
        };
        let (origin, label) = match membership.colonies.as_slice() {
            [(colony, label)] => (*colony, label.clone()),
            [] => match inherited.len() {
                1 => {
                    let colony = *inherited.iter().next().expect("one origin");
                    (colony, relations.colony_label(colony)?)
                }
                0 => {
                    return Ok(unprefixed(
                        "no colony prefix: the spawner is in no colony group, and no zooid it \
                         ran as has an origin colony"
                            .to_owned(),
                    ));
                }
                n => {
                    return Ok(unprefixed(format!(
                        "no colony prefix: the zooids the spawner ran as come from {n} colonies \
                         ({})",
                        inherited
                            .iter()
                            .map(|id| format!("{id:x}"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    )));
                }
            },
            several => {
                return Ok(unprefixed(format!(
                    "no colony prefix: the spawner is in {} colony groups ({})",
                    several.len(),
                    several
                        .iter()
                        .map(|(id, label)| match label {
                            Ok(label) => label.clone(),
                            Err(_) => format!("{id:x}"),
                        })
                        .collect::<Vec<_>>()
                        .join(", ")
                )));
            }
        };
        Ok(match label {
            Ok(label) => Naming {
                name: super::prefixed_name(Some(&label), brief),
                origin: Some(origin),
                fresh: true,
                unprefixed: None,
            },
            Err(reason) => Naming {
                origin: Some(origin),
                ..unprefixed(format!("no colony prefix: {reason}"))
            },
        })
    }

    fn launch(
        &self,
        brief: Brief,
        workdir: &Path,
        effort: &str,
        spawner_label: &str,
        provider: Provider,
        cover_wish: CoverWish,
        zooid: &ZooidWish,
    ) -> Result<Launched> {
        let mut wrote = false;
        let result = (|| -> Result<Launched> {
            if !super::EFFORTS.contains(&effort) {
                bail!(
                    "effort {:?} is not one of {}",
                    effort,
                    super::EFFORTS.join(", ")
                );
            }
            let workdir = std::fs::canonicalize(workdir)
                .with_context(|| format!("workdir {}", workdir.display()))?;
            if !workdir.is_dir() {
                bail!("workdir {} is not a directory", workdir.display());
            }
            let workdir_text = workdir
                .to_str()
                .ok_or_else(|| anyhow!("workdir {} is not UTF-8", workdir.display()))?
                .to_owned();
            super::require_unit_safe("workdir", &workdir_text)?;
            if let Some(percent) = cover_wish.percent {
                cover::check_percent(percent)?;
            }
            if cover_wish.window == Some(0) {
                bail!("--window 0 is not a context window");
            }
            let (provider, wanted_account, provider_reason) = match &zooid.provider_switch {
                Some(switch) => (
                    provider,
                    switch.to_account.clone(),
                    format!(
                        "switched from {} ({}): {}",
                        switch.from_provider, switch.error_reason, switch.choice_reason
                    ),
                ),
                None => {
                    let scheduled = zooid.declare.as_ref().is_some_and(|d| d.launch.scheduled);
                    let (provider, account, reason) = self.resolve_provider(provider, scheduled)?;
                    (provider, account.or_else(|| zooid.account.clone()), reason)
                }
            };
            let (mut spawn_fragment, mut spawn, brief_handle) = super::spawn_core(&brief.text)?;
            // A named zooid given another brief since it began runs that brief
            // as itself, not as the zooid the brief alone would name.
            if let Some(zooid) = self.rebriefed_zooid(brief_handle, zooid.name.as_deref())? {
                spawn = zooid;
                spawn_fragment = Fragment::empty();
                spawn_fragment.put::<blobencodings::UTF8String, _>(brief.text.clone());
            }
            let relations = Relations::with_storage(self.storage.clone());
            let spawner = match relations.person_state(spawner_label)? {
                Some(state) if !state.retired => state.person,
                Some(_) => bail!("spawner {spawner_label} is retired"),
                None => bail!("no persona matches spawner {spawner_label}"),
            };
            let naming = self.naming(spawn, brief_handle, spawner, zooid.name.as_deref())?;
            let name = naming.name.clone();
            self.require_current_brief(spawn, &name, brief_handle)?;
            if naming.fresh {
                spawn_fragment += super::name_fragment(spawn, &name, naming.origin);
            }
            let unit = super::unit_for(&name);
            // What the run records as its unit: the node's scope for a run a
            // node parents, which `zooid wait` reads. The bare unit stays what
            // a launcher starts and a launch's vacancy check reads.
            let recorded_unit = if self.launch.parent_owned {
                format!("{unit}.scope")
            } else {
                unit.clone()
            };
            // The login of the account chosen or carried over replaces the
            // host's default; an account with no login here runs on the default.
            let chosen_launch;
            let mut provider_reason = provider_reason;
            let login_for_offer = |account: Option<&str>| match account {
                Some(account) => self
                    .launch
                    .codex_auth
                    .iter()
                    .find(|login| {
                        login.is_file() && login_account(login).as_deref() == Some(account)
                    })
                    .cloned(),
                None => self
                    .launch
                    .codex_auth
                    .iter()
                    .find(|login| login.is_file() && login_account(login).is_none())
                    .or_else(|| self.launch.codex_auth.iter().find(|login| login.is_file()))
                    .cloned(),
            };
            // An account with no login here is not run on blindly: the default
            // login may be the spent one. This host's own codex logins are
            // scored as `auto` scores them, and the default runs only when none
            // has known headroom.
            let login = match wanted_account.filter(|_| provider == Provider::Codex) {
                Some(account) => match login_for_offer(Some(&account)) {
                    Some(login) => Some(login),
                    None => {
                        let short = &account[..account.len().min(8)];
                        let local: Vec<Offer> = self
                            .launch
                            .runnable_offers()
                            .into_iter()
                            .filter(|offer| offer.provider == Provider::Codex)
                            .collect();
                        let choice =
                            crate::quota::operations::Quota::with_storage(self.storage.clone())
                                .show()
                                .and_then(|view| choose_provider(&view, &local));
                        match choice {
                            Ok(choice) => {
                                provider_reason.push_str(&format!(
                                    "; account {short} has no codex login on this host, so {}",
                                    choice.reason.replacen("auto chose", "it chose", 1)
                                ));
                                login_for_offer(choice.account.as_deref())
                            }
                            Err(error) => {
                                provider_reason.push_str(&format!(
                                    "; account {short} has no codex login on this host, and no \
                                 login here has known headroom ({error:#}), so it runs on the \
                                 default login"
                                ));
                                self.launch
                                    .codex_auth
                                    .iter()
                                    .find(|login| login.is_file())
                                    .cloned()
                            }
                        }
                    }
                },
                None if provider == Provider::Codex => {
                    if zooid.provider_switch.is_some() {
                        login_for_offer(None)
                    } else {
                        self.launch
                            .codex_auth
                            .iter()
                            .find(|login| login.is_file())
                            .cloned()
                    }
                }
                None => None,
            };
            let launch = match login {
                Some(login) => {
                    let mut with_login = self.launch.clone();
                    with_login.codex_auth.retain(|other| *other != login);
                    with_login.codex_auth.insert(0, login);
                    chosen_launch = with_login;
                    &chosen_launch
                }
                None => &self.launch,
            };
            // The account the run's login draws on, whatever chose it.
            let account = match provider {
                Provider::Codex => launch
                    .codex_auth
                    .first()
                    .and_then(|login| login_account(login)),
                Provider::Claude => launch.claude_account(),
                _ => None,
            };
            let files = [
                ("prompt", launch.file(&name, "prompt")),
                ("script", launch.file(&name, "sh")),
                ("report", launch.file(&name, "report")),
                ("log", launch.file(&name, "log")),
                ("brief", launch.file(&name, "brief")),
            ];
            for (what, path) in &files {
                super::require_unit_safe(what, &path.display().to_string())?;
            }
            let [(_, prompt_path), (_, script_path), (_, report_path), (_, log_path), (_, brief_path)] =
                files;
            let mcp_config = launch.file(&name, "mcp.json");
            let settings = launch.file(&name, "settings.json");
            super::require_unit_safe("settings", &settings.display().to_string())?;
            let agy_home = launch.file(&name, "agy");
            super::require_unit_safe("agy home", &agy_home.display().to_string())?;
            if provider == Provider::Agy {
                if let Some(token) = &launch.agy_token {
                    if super::agy::resolve_token(token).is_none() {
                        bail!(
                        "agy is not logged in here: {} does not exist, so an agy zooid would be \
                         refused. Nothing was started; log in with the official CLI, or pass \
                         another --provider",
                        super::agy::missing_token_description(token)
                    );
                    }
                }
            }
            let faculties = if let Some(hosted) = &launch.hosted_mcp {
                hosted.validate()?;
                PathBuf::new()
            } else {
                let faculties = launch.faculties_binary()?;
                super::require_unit_safe("faculties binary", &faculties.display().to_string())?;
                faculties
            };
            let (model, model_unset) = launch.model_for(provider);
            if provider == Provider::Codex {
                if let Some(auth) = launch.codex_auth.first() {
                    if !auth.exists() {
                        bail!(
                            "codex is not logged in here: {} does not exist, so a codex zooid \
                         would be refused by the API. Nothing was started; run `codex login`, \
                         or pass --provider claude",
                            auth.display()
                        );
                    }
                }
            }
            let routes = self.pinned_routes()?;
            if let Some(env) = &launch.colony_env {
                let text = std::fs::read_to_string(env).with_context(|| {
                    format!(
                        "colony environment {} is unreadable; a zooid without it would write to \
                     private collections",
                        env.display()
                    )
                })?;
                let missing = super::missing_routes(&text, &routes);
                if !missing.is_empty() {
                    bail!(
                    "this launch resolved no route for {}, which {} names: it would record the \
                     run, and pin the zooid, to signer-private collections nobody else reads. \
                     Run it from a shell that has the colony routes (set -a; . {}; set +a).",
                    missing.join(", "),
                    env.display(),
                    env.display()
                );
                }
            }
            let pile = std::fs::canonicalize(self.storage.path())
                .with_context(|| format!("pile {}", self.storage.path().display()))?;
            // The key the launch itself signs with: resolved beside the pile as
            // given, as its Storage resolves it, never beside the pile's
            // canonical path. On sky the home pile is a symlink into
            // custody/, whose adjacent key the colony does not admit; deriving
            // the key from the canonical pile wrote that one into the script,
            // and the zooid's settlement failed hours after it had run (1 Dec).
            let key = crate::storage::signer_path(self.storage.path(), self.storage.key_path());
            let key =
                std::fs::canonicalize(&key).with_context(|| format!("key {}", key.display()))?;
            // Before anything is written: a run whose settlement cannot record
            // its end, or message its spawner, must not start.
            self.require_settlement_signer(&key)?;

            // Held until the run record is published (or the failed launch has
            // retired the persona), so a replayed settlement of an earlier run
            // either sees this run or waits for it.
            let _zooid_lock = self.zooid_lock(&name)?;
            // The name, decided again now that it is held: another brief's zooid
            // may have taken a new name, under this lock, while this one waited.
            let held = self.naming(spawn, brief_handle, spawner, zooid.name.as_deref())?;
            if held.name != name {
                bail!(
                    "{name} was this zooid's name when the launch began, and is {} now that its \
                 lock is held; nothing was started. Launch it again",
                    held.name
                );
            }
            // Its brief, decided again too: one recorded while this launch
            // waited is the brief its next run starts from.
            self.require_current_brief(spawn, &name, brief_handle)?;
            // Spawning is declaring (JP, 29 Nov): the zooid exists, then says
            // where it lives, then a context starts. The zooid's own facts go
            // first so its declaration is never about a zooid nobody can name,
            // and the declaration stands even if the start below fails.
            let (declaring, placement) = match &zooid.declare {
                Some(wish) => {
                    wrote = true;
                    self.publish(spawn_fragment.clone())?;
                    let (place, host_label) =
                        self.resolve_place(super::declaration::PlaceWish::Here)?;
                    let declared = self.declare_zooid(spawn, place, host_label, wish, spawner)?;
                    let placement = (declared.declaration, wish.launch.scheduled);
                    (Some(declared), Some(placement))
                }
                None => (None, self.standing_here(spawn)?),
            };
            let realises = placement.map(|(id, _)| id);
            let scheduled = placement.is_some_and(|(_, scheduled)| scheduled);
            if let Some(expected) = zooid.realising {
                if realises != Some(expected) {
                    let standing = self.standing_heads(spawn)?;
                    return Err(anyhow!(super::declaration::Refused(
                        super::Refusal::Changed { expected, standing }
                    )));
                }
                if zooid.first_only {
                    if let Some(run) = self.realised_by(spawn, expected)? {
                        return Err(anyhow!(super::declaration::Refused(
                            super::Refusal::AlreadyRealised { run }
                        )));
                    }
                }
            }
            if scheduled && !matches!(provider, Provider::Codex | Provider::Claude) {
                bail!(
                    "scheduled runs require claude or codex; resolved {}",
                    provider.name()
                );
            }
            if let Some(occurrence) = zooid.occurrence {
                // Again under the lock: a realiser that read the occurrence
                // pending may have waited here while another started it.
                let found = self
                    .occurrences(spawn)?
                    .into_iter()
                    .find(|o| o.id == occurrence)
                    .ok_or_else(|| anyhow!("occurrence {occurrence:x} is not {name}'s"))?;
                // The zooid still lives here (a move or a rest while this launch
                // waited refuses), and the turn is still this host's to run.
                if realises.is_none() {
                    return Err(anyhow!(super::declaration::Refused(
                        super::Refusal::NotPlacedHere(
                            "no one declaration places it here".to_owned()
                        )
                    )));
                }
                if let Some(refusal) =
                    super::declaration::occurrence_refusal(&found, self.local_host()?)
                {
                    return Err(anyhow!(super::declaration::Refused(refusal)));
                }
            }
            // A run a node parents runs until that node finishes it, and no
            // unit says so: while one has no end, nothing else of its zooid
            // starts, whichever configuration launches.
            if let Some(open) = self.unfinished_parented(Some(spawn))?.first() {
                bail!(
                "{name} is running: its run {:x} is parented by a node and has no recorded end. \
                 Its next context starts once that node has finished it.",
                open.run
            );
            }
            // Whether this launch made the persona live: only then does a launch
            // that never started retire it again. A launch adopts a live one: no
            // kind of zooid is special (JP, 29 Nov), so every persona outlives
            // its runs until the zooid rests.
            let mut revived = true;
            let persona = match relations.person_state(&name)? {
                Some(state) if !state.retired => {
                    // A persona is live between its contexts: what must not happen
                    // twice is the unit.
                    match self.launcher.state(&unit) {
                        Ok(unit_state) if !is_running(&unit_state) => {
                            revived = false;
                            state.person
                        }
                        Ok(unit_state) => bail!(
                        "{name} is running: unit {unit} is {unit_state}. Its next context starts \
                         once this one has ended and settled."
                    ),
                        Err(error) => bail!(
                        "whether {name}'s unit {unit} runs is unknown ({error:#}); nothing was \
                         started"
                    ),
                    }
                }
                Some(state) => {
                    // `Relations::unretire` loads its strict Rank9 view before
                    // `RelationsStorage::update` commits; an `IncompleteAttachedRead`
                    // from it is strictly pre-write, while any error after it
                    // returns `Ok` occurs post-write.
                    relations.unretire(&name)?;
                    wrote = true;
                    state.person
                }
                None => {
                    wrote = true;
                    relations
                        .add(
                            ProfileInput {
                                label: name.clone(),
                                affinities: vec!["zooid".to_owned()],
                                note: Some(format!(
                                    "Zooid spawned from brief {}.",
                                    super::handle_text(brief_handle)
                                )),
                                ..Default::default()
                            },
                            None,
                            &[],
                        )?
                        .person
                }
            };

            let mut started = false;
            let launched = (|| -> Result<Launched> {
                let about = brief.about.as_str();
                // With no semantic score available, both Memory and Knowledge can still
                // use the brief lexically. A failed device allocation can panic.
                let lexical = || WakeTint {
                    about: about.to_owned(),
                    scores: None,
                    ..Default::default()
                };
                let (mut tint, lexical_fallback) = if about.trim().is_empty() {
                    (lexical(), None)
                } else {
                    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        self.renderer.tint(&self.storage, about)
                    })) {
                        Ok(Ok(tint)) => {
                            let reason = (!tint.has_memory_scores()
                                && tint.knowledge_contents.is_none()
                                && !tint.diagnostics.is_empty())
                            .then(|| tint.diagnostics.join(", "));
                            (tint, reason)
                        }
                        Ok(Err(error)) => (lexical(), Some(format!("{error:#}"))),
                        Err(panic) => (
                            lexical(),
                            Some(format!("tint panicked: {}", panic_text(&*panic))),
                        ),
                    }
                };
                tint.keep_standing_beliefs = true;
                let tint = (!about.trim().is_empty()).then_some(&tint);
                // Which context this launch starts or continues ([`LocalContext`]).
                let context = match &self.launch.local {
                    Some(template) if provider == Provider::Local && names_resume(template) => {
                        self.local_context(&name, zooid.previous_context)?
                    }
                    _ => LocalContext {
                        starts_after: zooid.previous_context,
                        next_context: zooid.previous_context.is_some(),
                        ..LocalContext::default()
                    },
                };
                // A next context's wake prefers its own writing, for the whole context.
                let returning = if !context.next_context && zooid.realising.is_some() {
                    self.observe(|facts, _| {
                        Ok(exists!(pattern!(facts, [{ _?prior @
                            metadata::tag: KIND_RUN, attrs::of: spawn, attrs::persona: persona,
                            metadata::finished_at: _?end,
                        }])))
                    })?
                } else {
                    false
                };
                let preferred_author = (context.next_context || returning).then_some(persona);
                // A scheduled context exits after its reply. Ordinary Claude and agy
                // runs receive news between turns, as does Codex under a node.
                // Standalone Codex uses its single-turn exec path.
                let fed = !scheduled
                    && (matches!(provider, Provider::Agy | Provider::Claude)
                        || (provider == Provider::Codex && launch.parent_owned));
                // A fed Claude's feeder is told whose events it writes, and
                // where its context ends.
                let feed_args = if provider == Provider::Codex {
                    vec![
                        "--provider".into(),
                        "codex".into(),
                        "--context-percent".into(),
                        super::codex_feed::DEFAULT_CONTEXT_PERCENT.to_string(),
                    ]
                } else if provider == Provider::Claude {
                    vec![
                        "--provider".to_owned(),
                        Provider::Claude.name().to_owned(),
                        "--context-percent".to_owned(),
                        launch.claude_context_percent.to_string(),
                    ]
                } else {
                    Vec::new()
                };
                // Every agy run reads its wake by tools: agy cuts one user event
                // and non-fed agy takes its prompt as one `--print=` argument
                // (under Linux's per-arg limit), whereas a whole wake is several
                // times larger.
                let wake_by_files = provider == Provider::Agy;
                // A next context is told its predecessor: which run, where its
                // conversation is archived, how to read what of it has not
                // become memories or knowledge, when it lived, and where its
                // journal stopped. A local predecessor lived in Drive, whose
                // history is the zooid's own (`zooid/<name>`), so it is also
                // named by the node it ended at, which this context's archiving
                // does not move.
                let previous = match context.starts_after {
                    Some(previous) => Some(self.previous_context(
                        &name,
                        previous,
                        context.predecessor_end,
                        zooid.provider_switch.clone(),
                    )?),
                    None => None,
                };
                let preamble_for = |by_files| {
                    if scheduled {
                        super::scheduled_preamble(&name, spawner_label, by_files, previous.as_ref())
                    } else {
                        super::preamble(
                            &name,
                            spawner_label,
                            provider == Provider::Local,
                            fed,
                            by_files,
                            previous.as_ref(),
                        )
                    }
                };
                let preamble = preamble_for(wake_by_files);
                let assemble = |wake: &str| super::assemble_prompt(wake, &preamble, &brief.text);
                // A local executor reads its own wake: its first input is the rest.
                let first_input = (provider == Provider::Local)
                    .then(|| super::assemble_brief(&preamble, &brief.text));
                let (wake, prompt, cover) = self.size_cover(
                    provider,
                    model.as_deref(),
                    tint,
                    preferred_author,
                    cover_wish,
                    &assemble,
                )?;
                let resumes = context.resumes;
                // An agy zooid continues its own conversation until agy
                // summarises it or reports it full; a context that ended, or
                // none, starts fresh into the cover.
                let agy_resume = match provider {
                    Provider::Agy => self.agy_resume(spawn, &workdir_text, &agy_home),
                    _ => AgyResume::default(),
                };
                // A continued conversation is not fed the cover: the run records
                // none, so nothing claims it received one.
                let (prompt, cover) = match &agy_resume.conversation {
                    Some(conversation) => (
                        super::agy_resume_prompt(
                            &name,
                            spawner_label,
                            conversation,
                            previous.as_ref(),
                        ),
                        None,
                    ),
                    None => (prompt, cover),
                };
                // A fresh context that reads its wake by tools is first given who it
                // is, its brief and the wake's parts. The run records that first
                // input as its prompt, exactly as it was given, and the wake the
                // parts hold beside it.
                //
                // Claude's stream-json reader cut a large line at 65,381 characters.
                // Both Codex exec and app-server limit the first input to
                // 1,048,576 characters. Keep it inline whenever it fits:
                // a tool result may be clipped in context.
                let wake_by_files = wake_by_files
                    || (!wake.is_empty()
                        && match provider {
                            Provider::Codex => prompt.chars().count() > 1_048_576,
                            Provider::Claude => prompt.len() > 32_768,
                            _ => false,
                        });
                let preamble = if wake_by_files && provider != Provider::Agy {
                    preamble_for(true)
                } else {
                    preamble
                };
                let wake_dir = launch.wake_dir(&name);
                let (agent_input, wake_parts) =
                    if wake_by_files && agy_resume.conversation.is_none() && !wake.is_empty() {
                        let parts = super::wake_files::files(&wake_dir, &wake);
                        let reading = super::wake_files::reading(&parts, provider);
                        let input =
                            super::wake_files::first_input(&preamble, &brief.text, &reading);
                        (input, parts)
                    } else {
                        (prompt.clone(), Vec::new())
                    };
                if provider == Provider::Agy {
                    if agent_input.len() > super::wake_files::EVENT_BYTES {
                        bail!(
                            "{name}'s first input, who it is, the brief and how to read the \
                         wake, is {} bytes, more than the {} one user event is given: \
                         nothing was started. A shorter brief fits",
                            agent_input.len(),
                            super::wake_files::EVENT_BYTES
                        );
                    }
                    if !fed && agent_input.contains('\0') {
                        bail!(
                            "{name}'s first input contains a NUL byte, which cannot be passed \
                         as an agy --print argument: nothing was started"
                        );
                    }
                }
                let provider_reason = match provider {
                    Provider::Agy => format!("{provider_reason}; {}", agy_resume.reason),
                    _ => provider_reason.clone(),
                };
                // A zooid that goes on starts a fresh context only once its
                // previous context is archived: what it lived is in the archive
                // before a new context forgets it. It goes on when its persona is
                // live (adopted by this launch), and always when this is a next
                // context, whose first input names the predecessor's tail to read:
                // that tail must be archived even if the persona was revived. One
                // woken from rest by hand (a retired persona revived, no
                // predecessor named) starts fresh. No kind of zooid plays a part.
                if (!revived || zooid.previous_context.is_some())
                    && agy_resume.conversation.is_none()
                {
                    match self.previous_context_archived(persona) {
                        Ok(Ok(())) => {}
                        Ok(Err(why)) => bail!("{name}'s next context was not started: {why}"),
                        Err(error) => {
                            return Err(super::declaration::attest_prewrite_incomplete(
                                error,
                                wrote,
                                "checking whether its previous context is archived",
                            )
                            .context(format!("{name}'s next context was not started")));
                        }
                    }
                }
                wrote = true;
                let (run_fragment, run) = super::run_fragment(&RunFacts {
                    spawn,
                    started_at: crate::clock::point_now()?,
                    persona,
                    spawner,
                    unit: recorded_unit.clone(),
                    workdir: workdir_text.clone(),
                    effort: effort.to_owned(),
                    prompt: agent_input.clone(),
                    wake: (!wake_parts.is_empty()).then(|| wake.clone()),
                    provider: provider.name().to_owned(),
                    provider_reason: provider_reason.clone(),
                    account: account.clone(),
                    model: model.clone(),
                    model_unset: model_unset.clone(),
                    untinted: None,
                    resumes,
                    cover: cover.clone(),
                    resident: zooid.resident,
                    previous_context: context.starts_after,
                });
                let claude_session =
                    (provider == Provider::Claude).then(|| claude_session_for(run));
                let codex_home = if provider == Provider::Codex {
                    let home = hosted::codex_home(&launch.state_dir, &name, run);
                    super::require_unit_safe("codex home", &home.display().to_string())?;
                    home
                } else {
                    PathBuf::new()
                };
                let text = |path: &Path| path.display().to_string();
                let vibe_home = if provider == Provider::Mistral {
                    std::fs::create_dir_all(&launch.state_dir)?;
                    let state = std::fs::canonicalize(&launch.state_dir)?;
                    let home = state.join(format!("{name}.{run:x}.vibe"));
                    let path = home.to_str().context("Vibe home is not UTF-8")?;
                    super::require_unit_safe("vibe home", path)?;
                    home
                } else {
                    PathBuf::new()
                };
                let vibe_out = vibe_home.join("output");
                let usage_path =
                    (provider == Provider::Mistral).then(|| vibe_out.join("export.json"));
                let mut agent = self.agent(
                    provider,
                    effort,
                    &RunFiles {
                        name: name.clone(),
                        workdir: workdir.clone(),
                        script: script_path.clone(),
                        prompt: prompt_path.clone(),
                        report: report_path.clone(),
                        mcp_config: mcp_config.clone(),
                        settings: settings.clone(),
                        codex_home: codex_home.clone(),
                        vibe_home: vibe_home.clone(),
                        vibe_out: vibe_out.clone(),
                        agy_home: agy_home.clone(),
                        agy_conversation: agy_resume.conversation.clone(),
                        resume: resumes,
                        brief: brief_path.clone(),
                        spawner: spawner_label.to_owned(),
                        fed,
                        claude_session: claude_session.clone(),
                    },
                )?;
                if let Some(input) = &first_input {
                    // Local executors read their own wake. Bind the hosted cue to
                    // the exact file and its text, including on a resumed run.
                    let handle = super::handle_text(super::text_handle(input));
                    let scope = if let Some(workspace) = self.storage.selected_workspace() {
                        Some(serde_json::Value::String(format!("{:x}", workspace.id)))
                    } else {
                        self.storage.collection_routes().map(|routes| {
                            let descriptors = routes
                                .iter()
                                .map(|(role, root)| {
                                    (
                                        format!("{role:x}"),
                                        serde_json::Value::String(hex::encode(root.raw)),
                                    )
                                })
                                .collect();
                            serde_json::Value::Object(descriptors)
                        })
                    };
                    agent.env.push((
                        "SPAWN_BRIEF_TOPIC".to_owned(),
                        serde_json::to_string(&(&brief_path, handle, about, scope))?,
                    ));
                    // Whose writing the executor's own wake prefers, the same
                    // author this launch's wake was rendered with.
                    if let Some(author) = preferred_author {
                        agent
                            .env
                            .push(("SPAWN_PREFERRED_AUTHOR".to_owned(), format!("{author:x}")));
                    }
                    // The journal budget the run records, so what the executor's
                    // wake selection is given is what the run says it was sized at.
                    if let Some(cover) = &cover {
                        agent.env.push((
                            "SPAWN_MEMORY_CHARS".to_owned(),
                            cover.memory_budget.to_string(),
                        ));
                    }
                }
                let (hosted_mcp_parts, hosted_mcp_extra_parts) = match &launch.hosted_mcp {
                    Some(hosted) => {
                        let cred = hosted.credential_path(&name, run);
                        let cred_text = text(&cred);
                        super::require_shell_path("hosted MCP credential", &cred_text)?;
                        let mut extra = Vec::with_capacity(hosted.extra_servers.len());
                        for server in &hosted.extra_servers {
                            let extra_cred = hosted.server_credential_path(&name, run, server);
                            let extra_cred_text = text(&extra_cred);
                            super::require_shell_path("hosted MCP credential", &extra_cred_text)?;
                            extra.push((server.clone(), extra_cred_text));
                        }
                        (
                            Some((text(&hosted.program), cred_text, hosted.url.clone())),
                            extra,
                        )
                    }
                    None => (None, Vec::new()),
                };
                let hosted_mcp_extra_refs: Vec<(&str, &str)> = hosted_mcp_extra_parts
                    .iter()
                    .map(|(server, cred)| (server.as_str(), cred.as_str()))
                    .collect();
                let extra_server_names: Vec<&str> = hosted_mcp_extra_parts
                    .iter()
                    .map(|(server, _)| server.as_str())
                    .collect();
                let script = super::unit_script(&ScriptFacts {
                    name: &name,
                    run,
                    pile: &text(&pile),
                    key: &text(&key),
                    path: &launch.path,
                    next_path: &launch.next_context_path(),
                    colony_env: launch.colony_env.as_deref().map(text).as_deref(),
                    routes: &routes,
                    agent: &agent.argv,
                    agent_env: &agent.env,
                    agent_secrets: &agent.secrets,
                    secrets: &launch.secrets,
                    usage: usage_path.as_deref().map(text).as_deref(),
                    stdout_is_report: agent.stdout_is_report,
                    prompt: &text(&prompt_path),
                    report: &text(&report_path),
                    log: &text(&log_path),
                    spawn: &launch.spawn,
                    spawn_args: &launch.spawn_args,
                    faculties: &text(&faculties),
                    home: (provider == Provider::Agy)
                        .then(|| text(&launch.real_home))
                        .as_deref(),
                    feed: fed,
                    feed_args: &feed_args,
                    parent_input: launch.parent_owned,
                    prompt_arg: (provider == Provider::Agy && !fed).then_some("--print="),
                    hosted_mcp: hosted_mcp_parts
                        .as_ref()
                        .map(|(p, c, u)| (p.as_str(), c.as_str(), u.as_str())),
                    hosted_mcp_extra: &hosted_mcp_extra_refs,
                });
                std::fs::create_dir_all(&launch.state_dir)
                    .with_context(|| format!("create {}", launch.state_dir.display()))?;
                match provider {
                    Provider::Codex => codex_home_for_run(
                        &codex_home,
                        launch.codex_auth.first().map(PathBuf::as_path),
                        &codex_mcp_config_with_servers(&script_path, &extra_server_names),
                    )?,
                    Provider::Mistral => vibe_home_for_run(
                        &vibe_home,
                        &vibe_config_with_servers(
                            &script_path,
                            &launch.mistral_model,
                            vibe_thinking(effort),
                            &extra_server_names,
                        ),
                    )?,
                    Provider::Claude => {
                        std::fs::write(
                            &mcp_config,
                            claude_mcp_config_with_servers(&script_path, &extra_server_names),
                        )
                        .with_context(|| format!("write {}", mcp_config.display()))?;
                        // News for fed runs arrives through the feeder. A scheduled
                        // turn also needs no inbox hooks.
                        std::fs::write(&settings, "{}\n")
                            .with_context(|| format!("write {}", settings.display()))?;
                    }
                    Provider::Agy => {
                        super::agy::prepare_home(
                            &agy_home,
                            &launch.real_home,
                            launch.agy_token.as_deref(),
                            &super::agy::mcp_config_with_servers(&script_path, &extra_server_names),
                            // The hooks judge only this context's part of a
                            // continued conversation: a summary before it began
                            // must not end it at once.
                            &super::agy::hooks_config(
                                &script_path,
                                fed,
                                agy_resume
                                    .conversation
                                    .as_ref()
                                    .and(agy_resume.start)
                                    .unwrap_or(0),
                            ),
                        )?;
                        std::fs::write(&settings, super::agy::settings(&workdir))
                            .with_context(|| format!("write {}", settings.display()))?;
                    }
                    // The executor's own configuration is the host's.
                    Provider::Local => {}
                    Provider::Auto => bail!("{} reached the launch unresolved", provider.name()),
                }
                if !wake_parts.is_empty() {
                    super::wake_files::write(&wake_dir, &wake_parts)?;
                }
                std::fs::write(&prompt_path, &agent_input)?;
                if let Some(first_input) = &first_input {
                    std::fs::write(&brief_path, first_input)?;
                }
                std::fs::write(&script_path, script)?;
                match std::fs::remove_file(&report_path) {
                    Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                        return Err(error).context("remove the previous report");
                    }
                    _ => {}
                }
                // A node-owned run is committed before any process exists: the
                // node starts the child once its record is published.
                let child = if launch.parent_owned {
                    if provider == Provider::Local {
                        bail!(
                            "a node does not parent a local run yet: its unit's cgroup delegation \
                         and runtime limit have no node-owned counterpart. Nothing was started"
                        );
                    }
                    Some(parent::ChildSpec {
                        name: name.clone(),
                        run,
                        unit: recorded_unit.clone(),
                        program: PathBuf::from("/bin/bash"),
                        args: vec![text(&script_path)],
                        workdir: workdir.clone(),
                        log: log_path.clone(),
                        fed,
                        provider,
                        grace: INPUT_CLOSED_GRACE,
                        memory_max: launch.memory_max.clone(),
                    })
                } else {
                    self.launcher.start(&UnitSpec {
                        unit: unit.clone(),
                        workdir: workdir.clone(),
                        script: script_path.clone(),
                        log: log_path.clone(),
                        memory_max: match (provider, &launch.local_memory_max) {
                            (Provider::Local, Some(limit)) => limit.clone(),
                            _ => launch.memory_max.clone(),
                        },
                        runtime_max: (provider == Provider::Local)
                            .then_some(launch.local_max_runtime)
                            .flatten(),
                        interrupt: provider == Provider::Local,
                    })?;
                    started = true;
                    None
                };
                let mut record = spawn_fragment;
                if child.is_some() {
                    let host = self.local_host()?;
                    record += entity! { ExclusiveId::force_ref(&run) @
                        metadata::tag: TAG_PARENT_OWNED_RUN,
                        attrs::host: host,
                    };
                }
                record += run_fragment;
                // The brief this run started from: its zooid's brief may change
                // later, and this run keeps the one it was given.
                record += entity! { ExclusiveId::force_ref(&run) @ attrs::brief: brief_handle };
                if provider == Provider::Mistral {
                    let home = record.put::<blobencodings::UTF8String, _>(text(&vibe_home));
                    record += entity! { ExclusiveId::force_ref(&run) @ attrs::vibe_home: home };
                }
                if let (Some(conversation), Some(start)) =
                    (&agy_resume.conversation, agy_resume.start)
                {
                    // A continued conversation is the run's from launch: a later
                    // settlement never has to find it in the home.
                    let locator = record
                        .put::<blobencodings::UTF8String, _>(format!("session/{conversation}"));
                    record += entity! { ExclusiveId::force_ref(&run) @
                        crate::schemas::blockdag::source_projection::source_locator: locator,
                        attrs::archive_start: start,
                    };
                }
                if let Some(session) = &claude_session {
                    // Claude's session is the run's from launch, as a continued
                    // agy conversation is: settlement finds its transcript by it.
                    let locator =
                        record.put::<blobencodings::UTF8String, _>(format!("session/{session}"));
                    record += entity! { ExclusiveId::force_ref(&run) @
                        crate::schemas::blockdag::source_projection::source_locator: locator,
                    };
                }
                if let Some(build) = &launch.own_build {
                    let build = record.put::<blobencodings::UTF8String, _>(build.clone());
                    record += entity! { ExclusiveId::force_ref(&run) @ attrs::launched_by: build };
                }
                if let Some(why) = &lexical_fallback {
                    record += entity! { ExclusiveId::force_ref(&run) @ attrs::lexical_fallback: why.clone() };
                }
                if let Some(end) = context.predecessor_end {
                    record +=
                        entity! { ExclusiveId::force_ref(&run) @ attrs::predecessor_end: end };
                }
                if let Some((goal, revision)) = &brief.goal {
                    record += super::goal_fragment(spawn, *goal, revision);
                }
                if let Some(declaration) = realises {
                    record += super::declaration::realises_fragment(run, declaration);
                }
                if let Some(occurrence) = zooid.occurrence {
                    record += super::occurrence::started_fragment(run, occurrence);
                }
                match &child {
                    Some(_) => {
                        self.publish(record).context(
                            "the node-owned run's record was not published; nothing was started",
                        )?;
                        // Committed: from here the run is the node's to finish.
                        started = true;
                    }
                    None => self.publish(record).with_context(|| {
                        format!("{unit} is running, but its spawn record was not published")
                    })?,
                }
                let mut warnings = Vec::new();
                let mut goal_note = None;
                if let Some((goal, revision)) = &brief.goal {
                    let note = format!(
                    "spawned {name} run {run:x} from goal revision {}. `zooid show {name}` reads \
                     it; the goal's status is {name}'s to move.",
                    revision
                        .iter()
                        .map(|id| format!("{id:x}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                );
                    match Goals::with_storage(self.storage.clone()).note(
                        &format!("{goal:x}"),
                        &note,
                        NoteOptions {
                            persona: Some(&name),
                            ..Default::default()
                        },
                    ) {
                        Ok(added) => {
                            goal_note = Some(added.note);
                            if let Err(error) = self.publish(super::run_annotation(
                                run,
                                None,
                                None,
                                Some(added.note),
                            )) {
                                warnings.push(format!(
                                    "the goal note {:x} was added, but recording it on the run \
                                 failed: {error:#}",
                                    added.note
                                ));
                            }
                        }
                        Err(error) => warnings.push(format!(
                            "{unit} is running, but noting the launch on goal {goal:x} failed: \
                         {error:#}"
                        )),
                    }
                }
                Ok(Launched {
                    name: name.clone(),
                    spawn,
                    run,
                    persona,
                    brief: brief_handle,
                    unit: recorded_unit.clone(),
                    report: report_path.clone(),
                    log: log_path.clone(),
                    prompt_chars: agent_input.chars().count(),
                    provider,
                    provider_reason: provider_reason.clone(),
                    model: model.clone(),
                    model_unset: model_unset.clone(),
                    untinted: None,
                    lexical_fallback,
                    resumes,
                    agy_resume: agy_resume.clone(),
                    cover,
                    unprefixed: naming.unprefixed.clone(),
                    goal_note,
                    declaring: declaring.clone(),
                    realises,
                    occurrence: zooid.occurrence,
                    warnings,
                    child,
                })
            })();
            if launched.is_err() && !started && revived {
                // Nothing runs under this persona; leave the brief relaunchable.
                // A persona that was live before this launch stays as it was.
                if let Err(error) = relations.retire(&name) {
                    return launched.map_err(|launch| {
                        launch.context(format!("retiring {name} afterwards also failed: {error:#}"))
                    });
                }
            }
            launched
        })();
        result.map_err(|error| {
            super::declaration::attest_prewrite_incomplete(
                error,
                wrote,
                "preparing a zooid context",
            )
        })
    }

    /// Record a run's end, tell the spawner, and then retire the zooid's
    /// persona. Safe to run again: what an earlier settlement recorded is not
    /// recorded twice. A step that fails is recorded on the run; while the
    /// spawner has not been messaged the persona stays live, so a repeated
    /// settlement can still message as the zooid.
    pub fn settle(&self, request: &SettleRequest) -> Result<Settled> {
        let run = request.run;
        // The zooid's lock on this host, held for the whole settlement: two
        // settlements of one run never act on each other's stale reads, and
        // a launch in progress holds it until its run record is published,
        // so a newer run is either seen here or waits. When it cannot be
        // taken nothing is read, sent, archived or retired: without it two
        // replays could both message. Only why is recorded, so settling
        // again settles it whole.
        let lock = match self.zooid_lock(&request.name) {
            Ok(lock) => lock,
            Err(error) => {
                let why = format!("not settled: {}'s lock could not be taken", request.name);
                let error = error.context(why.clone());
                return Err(
                    match self.publish(super::run_annotation(run, None, Some(&why), None)) {
                        Ok(()) => error,
                        Err(record) => error
                            .context(format!("also: record the settlement failure: {record:#}")),
                    },
                );
            }
        };
        let claude_session = claude_session_for(run);
        let claude_locator = format!("session/{claude_session}");
        let (
            already_ended,
            earlier_message,
            local,
            agent,
            resumed_at,
            bound_claude_session,
            stopped_unexited,
        ) = self.observe_after_write(|facts, reader| {
                Ok((
                find!(at: IntervalValue, pattern!(facts, [{ run @ metadata::finished_at: ?at }]))
                    .next()
                    .is_some(),
                find!(id: Id, pattern!(facts, [{ run @ attrs::message: ?id }])).next(),
                exists!(pattern!(facts, [{ run @ attrs::provider: Provider::Local.name() }])),
                // The agent and model the run record names, for reading what
                // the provider reported about the run.
                (
                    find!(handle: TextHandle, pattern!(facts, [{ run @ attrs::provider: ?handle }]))
                        .next()
                        .and_then(|handle| read_text(reader, handle)),
                    find!(handle: TextHandle, pattern!(facts, [{ run @ attrs::model: ?handle }]))
                        .next()
                        .and_then(|handle| read_text(reader, handle)),
                ),
                find!(
                    count: Inline<inlineencodings::U256BE>,
                    pattern!(facts, [{ run @ attrs::archive_start: ?count }])
                )
                .next()
                .and_then(|count| count.try_from_inline::<u64>().ok()),
                exists!(pattern!(facts, [{ run @
                    crate::schemas::blockdag::source_projection::source_locator: claude_locator.as_str(),
                }])),
                // Its feeder had it stopped after its input closed: the
                // tag comes before the stop.
                exists!(pattern!(facts, [{ run @ metadata::tag: TAG_STOPPED_UNEXITED_RUN }])),
            ))
            })?;
        let (agent, agent_model) = agent;
        let mut failures = Vec::new();
        // Runs of the same zooid that started after this one; `None` when
        // that is unknown. Then the persona is not retired, and an archive
        // boundary not recorded yet is not recorded now.
        let newer = match self.newer_runs(run) {
            Ok(newer) => Some(newer),
            Err(error) => {
                failures.push(error.context("look for a newer run of the zooid"));
                None
            }
        };
        // The report and usage files are the zooid's, not the run's: a newer
        // run's launch replaced them. A first settlement that comes after
        // one (a missed settlement recovered by hand) reads neither; its end
        // is still recorded. While that is unknown it records nothing but
        // why, so settling again settles it whole.
        if newer.is_none() && !already_ended {
            let why = format!(
                "not settled: whether a newer run of {} replaced its report is unknown",
                request.name
            );
            if let Err(error) = self.publish(super::run_annotation(run, None, Some(&why), None)) {
                failures.push(error.context("record the settlement failure"));
            }
            let mut failures = failures.into_iter();
            let first = failures.next().unwrap_or_else(|| anyhow!("{why}"));
            return Err(failures.fold(first.context(why), |error, next| {
                error.context(format!("also: {next:#}"))
            }));
        }
        let files_are_others = match newer.as_deref() {
            Some([later, ..]) => Some(format!(
                "not reading {}'s report or usage: run {:x} of the same zooid started after \
                 this one and its launch replaced those files",
                request.name, later.id
            )),
            _ => None,
        };
        if let (false, Some(why)) = (already_ended, &files_are_others) {
            if let Err(error) = self.publish(super::run_annotation(run, None, Some(why), None)) {
                failures.push(error.context("record the settlement failure"));
            }
        }
        let request = &SettleRequest {
            report: request
                .report
                .clone()
                .filter(|_| files_are_others.is_none()),
            usage: request.usage.clone().filter(|_| files_are_others.is_none()),
            ..request.clone()
        };
        // A hosted run's report or a local run's closing message. Either is
        // optional: no file, or an empty one, records none. A positive
        // capacity result is end evidence and adds no closing report.
        let mut report_handle = None;
        if !already_ended {
            let mut reported = Reported::default();
            let mut claude_capacity = false;
            let mut claude_provider_err: Option<String> = None;
            let report = match &request.report {
                Some(path) => match std::fs::read(path) {
                    Ok(bytes) if bytes.is_empty() => None,
                    Ok(bytes) => {
                        claude_capacity = agent.as_deref() == Some(Provider::Claude.name())
                            && bound_claude_session
                            && hosted::claude_context_limit(
                                &bytes,
                                &claude_session,
                                &request.exit,
                                stopped_unexited,
                            );
                        if !claude_capacity
                            && agent.as_deref() == Some(Provider::Claude.name())
                            && bound_claude_session
                        {
                            claude_provider_err = hosted::claude_provider_error(
                                &bytes,
                                &claude_session,
                                &request.exit,
                                stopped_unexited,
                            );
                        }
                        let report = self.read_report(
                            &bytes,
                            agent.as_deref(),
                            agent_model.as_deref(),
                            &mut reported,
                        );
                        if claude_capacity {
                            None
                        } else {
                            report
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                    Err(error) => {
                        return Err(error).with_context(|| format!("read {}", path.display()));
                    }
                },
                None => None,
            };
            let usage = match &request.usage {
                Some(path) => match std::fs::read_to_string(path)
                    .with_context(|| format!("read {}", path.display()))
                    .and_then(|text| super::vibe_usage(&text))
                {
                    Ok(usage) => Some(usage),
                    Err(error) => {
                        let why = format!("record the run's usage: {error:#}");
                        if let Err(record) =
                            self.publish(super::run_annotation(run, None, Some(&why), None))
                        {
                            failures.push(record.context("record the settlement failure"));
                        }
                        failures.push(error.context("record the run's usage"));
                        None
                    }
                },
                None => None,
            };
            let usage = usage.or_else(|| reported.usage.clone());
            if agent.as_deref() == Some(Provider::Agy.name()) {
                // The first call's input, as agy itself counted it in the
                // conversation's transcript: what the cover cost. A run that
                // continued the conversation counts its own first call, the
                // first after the bytes the transcript held at its launch.
                // The conversation its result named; without a result
                // (a context can end with no result event), the one the run
                // continued, or the one conversation of the zooid that
                // changed since the run started, as the feeder reads it.
                let home = self.launch.file(&request.name, "agy");
                let conversation = reported
                    .source_locator
                    .as_deref()
                    .and_then(|locator| locator.strip_prefix("session/"))
                    .map(str::to_owned)
                    .or_else(|| match self.run_started(run) {
                        Ok(Some((started, continued, _))) => {
                            conversation_of(&home, continued.as_deref(), started)
                        }
                        _ => None,
                    });
                // Whether the context ended, read from the run's own part
                // of the conversation: an observation, never what the hooks
                // enforced. A part of a continued conversation is judged
                // alone, so a summary before the run began ends nothing
                // here (the resume would not have continued it).
                let mut compacted = false;
                let mut context_full = reported.context_full;
                let mut evidence = super::agy::TurnEvidence::default();
                if let Some(conversation) = conversation.as_deref() {
                    if let Ok(path) = super::agy::transcript(&home, conversation) {
                        if let Ok(text) = std::fs::read_to_string(&path) {
                            let own = super::agy::own_part(&text, resumed_at.unwrap_or(0));
                            reported.first_call_input_tokens = super::agy::calls(own.lines())
                                .first()
                                .map(|call| call.occupancy);
                            if let Some(fill) = super::agy::context_fill(own.lines()) {
                                compacted = fill.compacted;
                                context_full |= fill.context_full;
                            }
                            // What it shows of how its turns ended: the
                            // hook's terminate, and background tasks that had
                            // not reported back (agy waits for them, so they
                            // can keep it from exiting).
                            evidence = super::agy::turn_evidence(own.lines());
                        }
                    }
                }
                if compacted || context_full {
                    let mut observed = Fragment::empty();
                    if evidence.hook_ended_turn {
                        observed += entity! { ExclusiveId::force_ref(&run) @
                            metadata::tag: TAG_HOOK_ENDED_TURN_RUN,
                        };
                    }
                    if !evidence.unfinished_tasks.is_empty() {
                        observed += entity! { ExclusiveId::force_ref(&run) @
                            metadata::tag: TAG_TASK_UNFINISHED_RUN,
                        };
                    }
                    if compacted {
                        observed += entity! { ExclusiveId::force_ref(&run) @
                            metadata::tag: TAG_COMPACTED_RUN,
                        };
                    }
                    if context_full {
                        observed += entity! { ExclusiveId::force_ref(&run) @
                            metadata::tag: TAG_CONTEXT_FULL_RUN,
                        };
                    }
                    // The hook or agy itself ended it: the marker or agy's
                    // own report in its result, and an exit, not a kill.
                    // [`ended_by_its_limit`] reads it.
                    if reported.limit_marker
                        && request.exit.code.is_some()
                        && request.exit.signal.is_none()
                    {
                        observed += entity! { ExclusiveId::force_ref(&run) @
                            metadata::tag: TAG_LIMIT_ENDED_RUN,
                        };
                    }
                    if let Err(error) = self.publish(observed) {
                        failures.push(error.context("record that the context ended"));
                    }
                }
            }
            let (mut fragment, handle) = super::settlement_fragment(
                run,
                crate::clock::point_now()?,
                &request.exit,
                report.as_deref(),
                usage.as_ref(),
                &reported,
            );
            if claude_capacity {
                fragment += entity! { ExclusiveId::force_ref(&run) @
                    metadata::tag: TAG_LIMIT_ENDED_RUN,
                };
            }
            let agy_provider_err = if agent.as_deref() == Some(Provider::Agy.name())
                && !reported.limit_marker
                && !reported.context_full
                && request.exit.signal.is_none()
                && !request
                    .exit
                    .result
                    .as_deref()
                    .is_some_and(|r| r == super::TIMEOUT_RESULT)
            {
                reported.provider_error.clone()
            } else {
                None
            };
            if let Some(reason) = claude_provider_err.or(agy_provider_err) {
                let reason_h = fragment.put::<blobencodings::UTF8String, _>(reason);
                fragment += entity! { ExclusiveId::force_ref(&run) @
                    metadata::tag: TAG_PROVIDER_ERROR_RUN,
                    attrs::provider_error: reason_h,
                };
            }
            report_handle = handle;
            if let Err(error) = self.publish(fragment) {
                failures.push(error.context("record the run's end"));
            }
        }
        let read_run = || {
            self.observe_after_write(|facts, reader| {
                let started = find!(
                    at: IntervalValue,
                    pattern!(facts, [{ run @ metadata::started_at: ?at }])
                )
                .next();
                Ok(started.map(|started| run_view(facts, reader, run, started)))
            })
        };
        let recorded = read_run();
        // The run's conversation goes into the archive as it ends, whatever
        // the end: a failure is its own line, never the run's result.
        let archived = match (agent.as_deref(), &recorded) {
            (Some(agent), Ok(Some(view))) => {
                let (sentence, lost) =
                    self.archive_run(&request.name, agent, view, newer.as_deref());
                failures.extend(lost);
                sentence
            }
            _ => String::new(),
        };
        // The notice and the waiter use the archive evidence from this
        // settlement, including a successful retry of a previously missing
        // source. An already archived run has its evidence in the first read.
        let recorded = if matches!(&recorded, Ok(Some(view)) if view.archive_imported.is_empty()) {
            read_run()
        } else {
            recorded
        };
        let (spawner, end, clean, report) = match &recorded {
            Ok(Some(view)) => (
                view.spawner.first().copied(),
                describe_end(view),
                ended_clean(view, local),
                view.report.first().copied().or(report_handle),
            ),
            Ok(None) => (
                None,
                request.exit.describe(),
                request.exit.clean(local),
                report_handle,
            ),
            Err(error) => {
                failures.push(anyhow!("read the run back: {error:#}"));
                (
                    None,
                    request.exit.describe(),
                    request.exit.clean(local),
                    report_handle,
                )
            }
        };
        // A retry that completes an archive can make the context due after its
        // notice has already gone. The fixed-name waiter and next-context's
        // zooid lock still admit at most one successor.
        let next_context = match &recorded {
            Ok(Some(view))
                if earlier_message.is_none()
                    || (ended_by_its_limit(view) && !view.archive_imported.is_empty()) =>
            {
                self.start_next_context(&request.name, run)
            }
            _ => String::new(),
        };
        let mut message = earlier_message;
        if message.is_none() {
            let sent = match spawner {
                Some(spawner) => {
                    let context = match &recorded {
                        Ok(Some(view)) => {
                            let summarised = if view.compacted {
                                " Its provider summarised its conversation, so that context \
                                 ended."
                            } else if view.context_full {
                                " Its provider reported its context full, or could not summarise \
                                 it, so that context ended."
                            } else {
                                ""
                            };
                            match (view.context_occupancy.first(), view.context_limit.first()) {
                                (Some(occupancy), Some(limit)) => {
                                    let relation = if occupancy > limit {
                                        "past its"
                                    } else {
                                        "with a"
                                    };
                                    format!(
                                        " At its end its context held {occupancy} tokens, \
                                         {relation} context limit of {limit}.{summarised}"
                                    )
                                }
                                _ => summarised.to_owned(),
                            }
                        }
                        _ => String::new(),
                    };
                    let at_limit = matches!(&recorded, Ok(Some(view)) if
                            !view.context_occupancy.is_empty() || view.limit_ended
                                || view.compacted || view.context_full);
                    let despawned = match &recorded {
                        Ok(Some(view)) => self.despawn_text(&request.name, view),
                        _ => String::new(),
                    };
                    let text = format!(
                        "{} finished, {end}, {}. `zooid show {} --run {run:x}` reads it.{context}\
                         {despawned}{next_context}{}{archived}",
                        request.name,
                        lifecycle_text(local, report, clean, at_limit),
                        request.name,
                        self.unread_note(&request.name)
                    );
                    crate::message::Message::with_storage(self.storage.clone())
                        .send(&crate::message::SendOptions {
                            from: &request.name,
                            to: &format!("{spawner:x}"),
                            text: &text,
                        })
                        .map(|sent| sent.id)
                        .context("message the spawner")
                }
                None => Err(anyhow!("run {run:x} names no spawner to message")),
            };
            match sent {
                Ok(id) => {
                    message = Some(id);
                    if let Err(error) =
                        self.publish(super::run_annotation(run, Some(id), None, None))
                    {
                        failures.push(error.context(format!(
                            "message {id:x} was sent, but recording it on the run failed"
                        )));
                    }
                }
                Err(error) => {
                    let why = format!("{error:#}");
                    if let Err(record) =
                        self.publish(super::run_annotation(run, None, Some(&why), None))
                    {
                        failures.push(record.context("record the settlement failure"));
                    }
                    failures.push(error.context(format!(
                        "{} stays live so that settling again can message",
                        request.name
                    )));
                }
            }
        }
        // A persona outlives each run until its zooid rests: settlement
        // retires it only when the zooid's one standing declaration is at
        // rest (`zooid despawn`, whoever said it). No kind of zooid decides
        // it, and one whose declarations cannot be read is not retired.
        let resident = !self.show_after_write(&request.name).is_ok_and(|view| {
            match view.declared.heads.as_slice() {
                [head] => matches!(head.single_place(), Ok(super::Place::Rest)),
                _ => false,
            }
        });
        // A replayed settlement (to retry its archive import, say) must not
        // retire a persona that a newer run of the same zooid revived; one
        // that cannot tell does not retire it either.
        match newer.as_deref() {
            _ if resident => {}
            None => {
                let why = format!(
                    "not retiring {}: whether a newer run of the same zooid started is unknown",
                    request.name
                );
                let _ = self.publish(super::run_annotation(run, None, Some(&why), None));
            }
            Some([newer, ..]) => {
                let why = format!(
                    "not retiring {}: run {:x} of the same zooid started after this one",
                    request.name, newer.id
                );
                let _ = self.publish(super::run_annotation(run, None, Some(&why), None));
            }
            Some([]) if message.is_some() => {
                if let Err(error) =
                    Relations::with_storage(self.storage.clone()).retire(&request.name)
                {
                    let why = format!("retire {}: {error:#}", request.name);
                    // Best effort: the failure itself is returned either way.
                    let _ = self.publish(super::run_annotation(run, None, Some(&why), None));
                    failures.push(error.context(format!("retire {}", request.name)));
                }
            }
            Some([]) => {}
        }
        drop(lock);
        let mut failures = failures.into_iter();
        match failures.next() {
            None => Ok(Settled {
                run,
                report,
                message,
                already_ended,
                already_messaged: earlier_message.is_some(),
            }),
            Some(first) => Err(failures.fold(first, |error, next| {
                error.context(format!("also: {next:#}"))
            })),
        }
    }

    /// A report file's text. A claude run's stdout is its result object:
    /// the report is the `result` text, as the text format printed it, and
    /// the window the CLI reported and the first call's input tokens (from
    /// the session transcript) go into `reported`. Bytes that are not a
    /// result object (a crash, partial output, a run started before the
    /// JSON format) are recorded as they are, as is a result with no text.
    /// An empty `result` is no report, as empty text output always was; the
    /// window and first-call tokens are still kept.
    fn read_report(
        &self,
        bytes: &[u8],
        agent: Option<&str>,
        model: Option<&str>,
        reported: &mut Reported,
    ) -> Option<String> {
        let raw = || String::from_utf8_lossy(bytes).into_owned();
        if agent == Some(Provider::Agy.name()) {
            let Some(result) = super::agy::agy_result(bytes) else {
                return Some(raw());
            };
            // The archive names an agy conversation `session/<id>`, the id
            // its brain directory has.
            reported.source_locator = result
                .conversation_id
                .as_ref()
                .map(|conversation| format!("session/{conversation}"));
            if result.usage != super::Usage::default() {
                reported.usage = Some(result.usage.clone());
            }
            if super::agy::ended_by_limit(&result) {
                // The hook ended the context, or agy reported it full: the
                // marker or agy's report is the context's end, not the
                // zooid's last reply.
                reported.limit_marker = true;
                reported.context_full = super::agy::result_context_full(&result);
                return None;
            }
            reported.provider_error = super::agy::result_provider_error(&result);
            return match (result.response, result.error) {
                (Some(text), _) if !text.is_empty() => Some(text),
                (_, Some(error)) => Some(format!(
                    "agy ended with status {} and no reply: {error}",
                    result.status.as_deref().unwrap_or("unknown")
                )),
                _ => None,
            };
        }
        if agent == Some(Provider::Codex.name()) {
            let text = raw();
            if let Some(thread) =
                text.lines().find_map(|line| {
                    match super::codex_feed::stream_start(line.as_bytes()) {
                        super::agy::StreamStart::Init(thread) => Some(thread),
                        _ => None,
                    }
                })
            {
                reported.source_locator = Some(format!("session/{thread}"));
                return super::codex_feed::last_reply(&text);
            }
        }
        if agent != Some(Provider::Claude.name()) {
            return Some(raw());
        }
        let Some(result) = cover::claude_result(bytes, model) else {
            // Events that say nothing (it ended before its first turn) are
            // no reply; anything else is kept as the evidence it is.
            let text = raw();
            return (!super::claude_feed::said_nothing(&text)).then_some(text);
        };
        reported.context_window = result.context_window;
        reported.first_call_input_tokens = result
            .session_id
            .as_deref()
            .and_then(|session| self.claude_first_call(session));
        // The archive names an imported Claude Code session `session/<id>`.
        reported.source_locator = result
            .session_id
            .as_deref()
            .filter(|session| !session.is_empty() && !session.contains(['/', '.']))
            .map(|session| format!("session/{session}"));
        match result.report {
            Some(text) if text.is_empty() => None,
            Some(text) => Some(text),
            None => Some(raw()),
        }
    }

    /// The first model call's input tokens in claude's transcript of a
    /// session: `<projects>/<any project>/<session>.jsonl`.
    fn claude_first_call(&self, session: &str) -> Option<u64> {
        self.claude_session_file(session)
            .and_then(|path| std::fs::File::open(path).ok())
            .and_then(|file| {
                use std::io::BufRead as _;
                cover::claude_first_call(
                    std::io::BufReader::new(file).lines().map_while(Result::ok),
                )
            })
    }

    /// A claude session's transcript, searched in every project under
    /// claude's projects: `Ok(None)` only when each was read and none holds
    /// it, or there are no projects; a directory that could not be read is
    /// an error. `Ok(None)` is what is there now, not that the session was
    /// empty ([`lived`]).
    fn claude_session_search(&self, session: &str) -> Result<Option<PathBuf>> {
        if session.is_empty() || session.contains(['/', '.']) {
            bail!("{session:?} is not a session id");
        }
        let projects = self
            .launch
            .claude_projects
            .as_ref()
            .ok_or_else(|| anyhow!("no claude projects directory is configured"))?;
        let entries = match std::fs::read_dir(projects) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(error).with_context(|| format!("read {}", projects.display()))
            }
        };
        for entry in entries {
            let entry = entry.with_context(|| format!("read {}", projects.display()))?;
            let path = entry.path().join(format!("{session}.jsonl"));
            match std::fs::metadata(&path) {
                Ok(metadata) if metadata.is_file() => return Ok(Some(path)),
                Ok(_) => {}
                // An entry that isn't a directory (a stray .DS_Store) is no project.
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ) => {}
                Err(error) => {
                    return Err(error).with_context(|| format!("read {}", path.display()))
                }
            }
        }
        Ok(None)
    }

    /// A claude session's transcript: `<projects>/<any project>/<session>.jsonl`.
    fn claude_session_file(&self, session: &str) -> Option<PathBuf> {
        super::claude_feed::session_file(self.launch.claude_projects.as_ref()?, session)
    }

    /// Every spawn, by name, over every foundation or refused.
    pub fn list(&self) -> Result<Vec<SpawnView>> {
        self.observe(|facts, reader| spawns_in(facts, reader))
    }

    /// [`Self::list`] over what is here, for `zooid list`: a zooid held only
    /// in a foundation that is away is not in it, and the note says so.
    pub fn list_read(&self) -> Result<crate::storage::Noted<Vec<SpawnView>>> {
        observe_scope_read(
            &self.storage,
            DEFAULT_SCOPE_ID,
            "Spawn",
            |facts, reader, _| spawns_in(facts, reader),
        )
    }

    /// The notice's sentence for a context its zooid despawned during: who
    /// said it and the report, when one was given; nothing otherwise.
    fn despawn_text(&self, name: &str, run: &RunView) -> String {
        let Some((since, _)) = run
            .started
            .and_then(|at| at.try_from_inline::<(Epoch, Epoch)>().ok())
        else {
            return String::new();
        };
        let Ok(view) = self.show_after_write(name) else {
            return String::new();
        };
        let Some(head) = view.declared.despawned_since(since) else {
            return String::new();
        };
        let who = if head
            .author
            .iter()
            .any(|author| run.persona.contains(author))
        {
            "by its own word".to_owned()
        } else {
            format!("by {}", ids(&head.author))
        };
        let report = match head.report.as_slice() {
            [] => "with no report.".to_owned(),
            [report] => format!("with its report:\n{report}\n"),
            several => format!(
                "with {} reports:\n{}\n",
                several.len(),
                several.join("\n---\n")
            ),
        };
        format!(" It despawned {who} (declaration {:x}), {report}", head.id)
    }

    /// One spawn by its name, over every foundation or refused: declaring
    /// decides on the heads this reads.
    /// Start the waiter for `name`'s next context when its ended context `run` is
    /// due one ([`next_context_due`]). Returns the sentence the spawner is told:
    /// that it follows, or why not. A resident whose context ended before its
    /// limit, failed or was told to rest is reported, never restarted.
    fn start_next_context(&self, name: &str, run: Id) -> String {
        let due = (|| -> Result<std::result::Result<Option<WaiterSpec>, String>> {
            let host = self.local_host()?;
            let view = self.show_after_write(name)?;
            Ok(next_context_due(&view, run, host).and_then(|context| {
                if context.parent_owned {
                    // Its node prepares and starts it ([`parent`]).
                    return Ok(None);
                }
                match context.workdir.as_slice() {
                    [workdir] => Ok(Some(WaiterSpec {
                        unit: super::next_context_unit_for(name),
                        workdir: PathBuf::from(workdir),
                        script: self.launch.file(name, "sh"),
                        log: self.launch.file(name, "log"),
                    })),
                    _ => Err(format!(
                        "run {run:x} records {} working directories",
                        context.workdir.len()
                    )),
                }
            }))
        })();
        match due {
            Ok(Ok(None)) => {
                " Its next context is due; the node that parented this one starts it.".to_owned()
            }
            Ok(Ok(Some(waiter))) => match self.launcher.start_waiter(&waiter) {
                Ok(()) => format!(
                    " Its next context starts by itself once this unit is gone (unit {}).",
                    waiter.unit
                ),
                Err(error) => {
                    format!(" Its next context was not started: the waiter refused ({error:#}).")
                }
            },
            Ok(Err(why)) => format!(" Its next context does not start by itself: {why}."),
            Err(error) => {
                format!(
                    " Its next context was not started: whether it is due is unknown ({error:#})."
                )
            }
        }
    }

    /// An addressed listener can wait for capacity because its work is a
    /// durable Message. Never turn an unknown quota into a speculative run.
    pub(super) fn demand_offer(&self, view: &SpawnView, head: Id) -> Result<Choice> {
        let quota = crate::quota::operations::Quota::with_storage(self.storage.clone()).show()?;
        let excluded = demand_excluded_offers(view, head);
        let available: Vec<_> = self
            .launch
            .runnable_offers()
            .into_iter()
            .filter(|offer| {
                offer_headroom(&quota, offer)
                    .0
                    .is_some_and(|left| left > 0.0)
            })
            .collect();
        if excluded.is_empty() {
            if let Ok(choice) = choose_provider(&quota, &available) {
                return Ok(choice);
            }
        }
        choose_fallback_provider(&quota, &available, &excluded)
    }

    /// Resolve `Provider::Auto` for a `scheduled: true` declaration, which
    /// requires `claude` or `codex` (one-shot non-fed turns).
    pub(super) fn scheduled_auto_offer(&self) -> Result<Choice> {
        let quota = crate::quota::operations::Quota::with_storage(self.storage.clone())
            .show()
            .context("--provider auto reads the quota faculty")?;
        let offers: Vec<Offer> = self
            .launch
            .runnable_offers()
            .into_iter()
            .filter(|offer| matches!(offer.provider, Provider::Claude | Provider::Codex))
            .collect();
        choose_provider(&quota, &offers)
    }

    /// `zooid next-context`, the waiter's work: once `name`'s unit is gone
    /// (waiting at most `wait`, reading it every `poll`), start its next context
    /// after `after` if that context is still due one ([`next_context_due`]),
    /// directly on this host, as its launch started the ended one, with its stored
    /// brief, provider, effort, working directory and spawner. A context after
    /// `after` that already started is left alone. Whatever stops it is
    /// messaged to the spawner once per unchanged blocker, from the zooid, and
    /// returned.
    pub(super) fn try_next_context(
        &self,
        name: &str,
        after: Id,
        wait: Duration,
        poll: Duration,
    ) -> std::result::Result<NextContext, NextContextFailure> {
        let prepared =
            (|| -> std::result::Result<std::result::Result<RunRequest, Id>, NextContextFailure> {
                let unit = super::unit_for(name);
                let deadline = std::time::Instant::now() + wait;
                // A node's run has no unit: its end is recorded once its parent
                // reaped it ([`Self::finish`]), and the end is what is waited for.
                let parented = self
                    .show_after_write(name)?
                    .runs
                    .iter()
                    .any(|context| context.id == after && context.parent_owned);
                while !parented {
                    let state = self.launcher.state(&unit);
                    if matches!(&state, Ok(state) if !is_running(state)) {
                        break;
                    }
                    if std::time::Instant::now() >= deadline {
                        let msg = match state {
                            Ok(state) => format!(
                                "its unit {unit} is still {state} after {} seconds",
                                wait.as_secs()
                            ),
                            Err(error) => format!(
                            "whether its unit {unit} runs is unknown after {} seconds ({error:#})",
                            wait.as_secs()
                        ),
                        };
                        return Err(anyhow!(msg).into());
                    }
                    std::thread::sleep(poll);
                }
                let view = self.show_after_write(name)?;
                if let Some(newer) = view
                    .runs
                    .iter()
                    .skip_while(|context| context.id != after)
                    .nth(1)
                {
                    return Ok(Err(newer.id));
                }
                let (context, cause) =
                    next_context_due_with_cause(&view, after, self.local_host()?)
                        .map_err(|why| anyhow!(why))?;
                let one = |what: &str, values: &[String]| match values {
                    [value] => Ok(value.clone()),
                    _ => Err(anyhow!("run {after:x} records {} {what}", values.len())),
                };
                let spawner = match context.spawner.as_slice() {
                    [spawner] => Relations::with_storage(self.storage.clone()).label(*spawner)?,
                    several => {
                        return Err(
                            anyhow!("run {after:x} records {} spawners", several.len()).into()
                        )
                    }
                };
                // Its brief now: a brief recorded since it began replaces the first.
                let brief = view.briefed.current_text.clone().ok_or_else(|| {
                    anyhow!(
                        "its brief {} is not here",
                        super::handle_text(view.briefed.current)
                    )
                })?;
                let (next_provider, provider_switch, account) = match cause {
                    NextContextCause::LimitReached
                    | NextContextCause::HostStopped
                    | NextContextCause::Lost => (
                        Provider::parse(&one("providers", &context.provider)?)?,
                        None,
                        // The account it drew on, when its run recorded exactly one.
                        match context.account.as_slice() {
                            [account] => Some(account.clone()),
                            _ => None,
                        },
                    ),
                    NextContextCause::ProviderError {
                        failed_provider,
                        reason,
                        excluded,
                    } => {
                        let quota_view =
                            crate::quota::operations::Quota::with_storage(self.storage.clone())
                                .show()
                                .context("provider-error rollover reads the quota faculty")?;
                        let (runnable, skipped) = self.launch.runnable_offers_with_skipped();
                        let choice = choose_fallback_provider(&quota_view, &runnable, &excluded)
                            .map_err(|error| {
                                let detail = if skipped.is_empty() {
                                    error
                                } else {
                                    anyhow!(
                                        "{error:#}; skipped on this host: {}",
                                        skipped.join("; ")
                                    )
                                };
                                NextContextFailure {
                                    error: detail,
                                    blocker_key: Some(fallback_blocker_key(
                                        &runnable, &excluded, &skipped,
                                    )),
                                }
                            })?;
                        (
                            choice.provider,
                            Some(super::ProviderSwitch {
                                from_provider: failed_provider.name().to_owned(),
                                error_reason: reason,
                                to_provider: choice.provider.name().to_owned(),
                                choice_reason: choice.reason,
                                to_account: choice.account,
                            }),
                            None,
                        )
                    }
                };
                Ok(Ok(RunRequest {
                    brief,
                    workdir: PathBuf::from(one("working directories", &context.workdir)?),
                    effort: one("efforts", &context.effort)?,
                    spawner,
                    provider: next_provider,
                    cover: inherited_cover(context, next_provider)?,
                    zooid: ZooidWish {
                        name: Some(name.to_owned()),
                        // The predecessor's historical flag, carried as it was;
                        // no lifecycle decision reads it.
                        resident: context.resident,
                        previous_context: Some(after),
                        declare: None,
                        realising: None,
                        first_only: false,
                        occurrence: None,
                        provider_switch,
                        account,
                    },
                }))
            })()
            .map_err(|mut failure| {
                failure.error = super::declaration::attest_prewrite_incomplete(
                    failure.error,
                    false,
                    "preparing a zooid's next context",
                );
                failure
            })?;
        match prepared {
            Ok(request) => Ok(NextContext::Started(self.run(&request)?)),
            Err(newer) => Ok(NextContext::AlreadyStarted(newer)),
        }
    }

    pub(super) fn report_next_context_failure(
        &self,
        name: &str,
        after: Id,
        failure: NextContextFailure,
    ) -> anyhow::Error {
        let error = failure
            .error
            .context(format!("{name}'s next context was not started"));
        let blocker_key = failure.blocker_key.unwrap_or_else(|| format!("{error:#}"));
        match self.notify_next_context_error_with_key(name, after, &error, &blocker_key) {
            Ok(_) => error,
            Err(message) => error.context(format!("also: message the spawner: {message:#}")),
        }
    }

    /// Record at most one failure notice in Message for a next-context error
    /// that remained unresolved after any caller-side pre-write retries.
    pub fn notify_next_context_error(
        &self,
        name: &str,
        after: Id,
        error: &anyhow::Error,
    ) -> Result<bool> {
        let blocker_key = format!("{error:#}");
        self.notify_next_context_error_with_key(name, after, error, &blocker_key)
    }

    fn notify_next_context_error_with_key(
        &self,
        name: &str,
        after: Id,
        error: &anyhow::Error,
        blocker_key: &str,
    ) -> Result<bool> {
        self.show_after_write(name)
            .ok()
            .and_then(|view| view.runs.into_iter().find(|context| context.id == after))
            .and_then(|context| context.spawner.first().copied())
            .ok_or_else(|| anyhow!("run {after:x} names no spawner to message"))
            .and_then(|spawner| {
                let host = self.local_host()?;
                self.notify_next_context_failure(
                    name,
                    after,
                    host,
                    spawner,
                    &format!("{error:#}."),
                    blocker_key,
                )
            })
    }

    pub fn next_context(
        &self,
        name: &str,
        after: Id,
        wait: Duration,
        poll: Duration,
    ) -> Result<NextContext> {
        self.try_next_context(name, after, wait, poll)
            .map_err(|failure| self.report_next_context_failure(name, after, failure))
    }

    /// Record at most one failure notice in Message per `(after, host, spawner, blocker_key)`.
    /// Repeated placement passes on the same ended run and unchanged blocker stay silent
    /// and write nothing, while a changed blocker sends one fresh notice and recovery
    /// starts normally on the next pass once a runnable offer appears.
    fn notify_next_context_failure(
        &self,
        name: &str,
        after: Id,
        host: HostKey,
        spawner: Id,
        text: &str,
        blocker_key: &str,
    ) -> Result<bool> {
        use crate::schemas::{
            message::{local, DEFAULT_SCOPE_ID as MESSAGE, KIND_MESSAGE_ID},
            relations::DEFAULT_SCOPE_ID as RELATIONS,
        };
        let blocker_handle = super::text_handle(blocker_key);
        let to_hex = format!("{spawner:x}");
        self.storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let rel_root =
                self.storage
                    .open_collection_read_as(writer.store(), RELATIONS, &node, runtime)?;
            let (rel_reader, relations) =
                scope_facts(writer, runtime, rel_root, "next-context relations")?;
            let from_id = crate::message::resolve_person(&rel_reader, &relations, name)?
                .require_unique("active person", name)?;
            let recipient = crate::message::resolve_recipient(&rel_reader, &relations, &to_hex)?
                .require_unique(&to_hex)?;
            let to_id = match recipient {
                crate::message::Recipient::Person(id)
                | crate::message::Recipient::Group { anchor: id, .. } => id,
            };
            let msg_root =
                self.storage
                    .open_collection_write_as(writer.store(), MESSAGE, &node, runtime)?;
            let (_, messages) =
                match scope_facts(writer, runtime, msg_root, "next-context failure notice") {
                    Ok(pair) => pair,
                    Err(error)
                        if error
                            .chain()
                            .any(|cause| cause.is::<crate::storage::IncompleteAttachedRead>()) =>
                    {
                        // Avoid duplicate sends while a Message foundation is away;
                        // the next complete pass will check and notify once if still blocked.
                        return Ok(false);
                    }
                    Err(error) => return Err(error),
                };
            let already_told = find!(
                id: Id,
                pattern!(&messages, [{ ?id @
                    metadata::tag: KIND_MESSAGE_ID,
                    local::to: to_id,
                    attrs::previous_life: after,
                    attrs::host: host,
                    attrs::reason: blocker_handle,
                }])
            )
            .next()
            .is_some();
            if already_told {
                return Ok(false);
            }
            let (mut fragment, message_id) = crate::message::message_fragment(
                from_id,
                &recipient,
                text,
                crate::clock::point_now()?,
            );
            let reason_handle =
                fragment.put::<blobencodings::UTF8String, _>(blocker_key.to_owned());
            fragment += entity! { ExclusiveId::force_ref(&message_id) @
                attrs::previous_life: after,
                attrs::host: host,
                attrs::reason: reason_handle,
            };
            fragment.describe_with(entity! { metadata::description: "local message" });
            writer.commit(msg_root, fragment)?;
            writer.ensure_downstream(msg_root)?;
            writer.store().flush()?;
            Ok(true)
        })
    }

    pub fn show(&self, name: &str) -> Result<SpawnView> {
        self.observe(|facts, reader| show_in(facts, reader, name))
    }

    /// [`Self::show`] over what is here, for `zooid show`.
    pub fn show_read(&self, name: &str) -> Result<crate::storage::Noted<SpawnView>> {
        observe_scope_read(
            &self.storage,
            DEFAULT_SCOPE_ID,
            "Spawn",
            |facts, reader, _| show_in(facts, reader, name),
        )
    }
}

/// The spawn named `name` in `facts`.
fn show_in<R: BlobStoreGet + ?Sized>(
    facts: &FactArchive,
    reader: &R,
    name: &str,
) -> Result<SpawnView> {
    let name_handle = super::text_handle(name.trim());
    let found = find!(
        (spawn: Id, brief: TextHandle),
        pattern!(facts, [{ ?spawn @
            metadata::tag: KIND_SPAWN,
            attrs::name: name_handle,
            attrs::brief: ?brief,
        }])
    )
    .collect::<Vec<_>>();
    match found.as_slice() {
        [] => bail!("no spawn is named {name}"),
        [(spawn, brief)] => spawn_view(facts, reader, *spawn, *brief),
        several => bail!(
            "{} briefs share the name {name}: {}",
            several.len(),
            several
                .iter()
                .map(|(spawn, _)| format!("{spawn:x}"))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

impl Spawn {
    /// The unit's state, as the launcher reads it.
    pub fn unit_state(&self, unit: &str) -> Result<String> {
        self.launcher.state(unit)
    }

    /// Block until the latest run's unit has ended, polling the launcher;
    /// the pile is not held while waiting. Returns the spawn afterwards.
    pub fn wait(&self, name: &str, poll: Duration) -> Result<SpawnView> {
        let view = self.show(name)?;
        let unit = view
            .runs
            .last()
            .and_then(|run| run.unit.first().cloned())
            .ok_or_else(|| anyhow!("{name} has no recorded run to wait for"))?;
        while is_running(&self.launcher.state(&unit)?) {
            std::thread::sleep(poll);
        }
        self.show(name)
    }

    /// Import an ended run's conversation into the archive, from where its
    /// provider keeps it, whatever the end: the seam every provider shares,
    /// each saying where its transcript is and which importer reads it
    /// ([`Self::run_transcript`]). Only the run's own part is imported
    /// ([`Self::archive_part`]), so importing again adds nothing. The outcome
    /// is recorded on the run whatever the message path, and a failure also
    /// as a settlement failure; neither changes its exit or result. Returns
    /// the sentence for the spawner, which says archived only when the
    /// import succeeded.
    fn archive_run(
        &self,
        name: &str,
        agent: &str,
        view: &RunView,
        newer: Option<&[RunView]>,
    ) -> (String, Option<anyhow::Error>) {
        let outcome = match self.run_transcript(name, agent, view, newer) {
            Located::Outside => return (String::new(), None),
            // A search that found no transcript says what is there now; a
            // reply, or bytes a settlement bound, say the context was not empty.
            Located::Nothing(why) => {
                let agy_home = (agent == Provider::Agy.name()).then(|| self.launch.agy_home(name));
                match lived(view, agy_home.as_deref()) {
                    Some(evidence) => Err(format!(
                        "{why} But {evidence}, so its transcript is missing, not empty: nothing \
                         was recorded as archived, and settling again retries it."
                    )),
                    // Affirmatively nothing: the context is whole in the archive, at 0.
                    None => match self.publish(
                        entity! { ExclusiveId::force_ref(&view.id) @ attrs::archive_imported: 0u64 }
                            .into(),
                    ) {
                        Ok(()) => Ok(why),
                        Err(error) => Err(format!(
                            "{why} Recording that failed ({error:#}); settling again records it."
                        )),
                    },
                }
            }
            Located::Refused(why) => Err(why),
            Located::Found(found) => self.archive_part(view, newer, &found),
            Located::Vibe => self
                .archive_vibe_run(view)
                .map_err(|error| format!("{error:#}")),
        };
        let (mut sentence, failed) = match outcome {
            Ok(sentence) => (sentence, false),
            Err(sentence) => (sentence, true),
        };
        let mut fragment = Fragment::empty();
        let text = fragment.put::<blobencodings::UTF8String, _>(sentence.clone());
        fragment += entity! { ExclusiveId::force_ref(&view.id) @ attrs::archive_outcome: text };
        if failed {
            fragment += super::run_annotation(view.id, None, Some(&sentence), None);
        }
        // A lost outcome is the settlement's failure, so it is seen even
        // when no message carries the sentence; the run's exit is untouched.
        let lost = self.publish(fragment).err().map(|error| {
            sentence.push_str(&format!(" (Recording this on the run failed: {error:#}.)"));
            error.context(format!("record the archive outcome of {name}"))
        });
        (format!(" {sentence}"), lost)
    }

    fn archive_vibe_run(&self, view: &RunView) -> Result<String> {
        use crate::archive_vibe::{self, RunCapture};

        let [home] = view.vibe_home.as_slice() else {
            bail!(
                "Vibe archive coverage is missing: the run has no unambiguous launch home. \
                 Scheduled ingestion can still discover native transcripts."
            );
        };
        let home = Path::new(home);
        if !home.is_absolute() {
            bail!("Vibe archive coverage is missing: the recorded launch home is not absolute");
        }
        let output = home.join("output");
        let discovered = archive_vibe::launched_session(&output, home)
            .context("Identifying the Vibe launch's session failed")?;
        let session = match view.source_locator.as_slice() {
            [] => {
                let session = discovered
                    .as_deref()
                    .context("Vibe archive coverage is missing: the launch left no session UUID")?;
                let mut bound = Fragment::empty();
                let locator =
                    bound.put::<blobencodings::UTF8String, _>(format!("session/{session}"));
                bound += entity! { ExclusiveId::force_ref(&view.id) @
                    crate::schemas::blockdag::source_projection::source_locator: locator,
                };
                self.publish(bound)
                    .context("Record this run's Vibe session")?;
                session.to_owned()
            }
            [locator] => locator
                .strip_prefix("session/")
                .context("The recorded Vibe locator is not a session")?
                .to_owned(),
            _ => bail!("Vibe archive coverage is missing: this run records multiple locators"),
        };
        if discovered.as_deref().is_some_and(|id| id != session) {
            bail!("The Vibe launch home no longer identifies the recorded session {session}");
        }

        let mut pieces = Vec::new();
        let input = archive_vibe::project_run_inputs(&output, home, &session, |piece| {
            pieces.push(piece);
            Ok(())
        })
        .with_context(|| format!("Reading Vibe session {session} for Archive failed"))?
        .with_context(|| {
            format!("Vibe archive coverage is missing: session {session} has no readable source")
        })?;
        let summary = &input.summary;
        let capture = &input.capture;
        let coverage = summary.coverage();
        if coverage == "missing" {
            bail!(
                "Vibe archive coverage is missing: session {session} yielded no archive pieces \
                 (export outcome: {}).",
                summary.export_outcome.as_deref().unwrap_or("unavailable"),
            );
        }

        let run = view.id;
        let mut held = self.observe(|facts, reader| {
            find!(
                handle: TextHandle,
                pattern!(facts, [{ run @ attrs::vibe_archive_capture: ?handle }])
            )
            .map(|handle| {
                let text = reader
                    .get::<View<str>, _>(handle)
                    .context("Read the recorded Vibe capture")?;
                serde_json::from_str::<RunCapture>(&text)
                    .context("Decode the recorded Vibe capture")
            })
            .collect::<Result<Vec<_>>>()
        })?;
        held.sort_by_key(|receipt| receipt.complete);
        let mut binding = Fragment::empty();
        let differs = || {
            anyhow!(
                "The Vibe source for session {session} differs from the recorded run inputs. \
             Nothing was archived by this attempt."
            )
        };
        let matches_initial = |receipt: &RunCapture, end: u64, digest: DigestValue| {
            let hash = blake3::Hash::from_hex(&receipt.documents)
                .context("Decode the Vibe document digest")?;
            Ok::<_, anyhow::Error>(receipt.bytes == end && Inline::new(*hash.as_bytes()) == digest)
        };
        let mut legacy = None;
        if held.is_empty() {
            match (view.archive_end.as_slice(), view.archive_digest.as_slice()) {
                ([], []) => {
                    let hash = blake3::Hash::from_hex(&capture.documents)?;
                    let digest: DigestValue = Inline::new(*hash.as_bytes());
                    binding += entity! { ExclusiveId::force_ref(&run) @
                        attrs::archive_end: capture.bytes,
                        attrs::archive_digest: digest,
                    };
                }
                ([end], [digest]) if matches_initial(capture, *end, *digest)? => {}
                ([end], [digest]) if capture.complete && view.archive_imported.is_empty() => {
                    // The old document digest supplies no journal boundary.
                    // Recover it only by reading a native capture that still
                    // reproduces the exact documents previously bound.
                    let prior = archive_vibe::project_native_inputs(home, &session, |_| Ok(()))?
                        .ok_or_else(differs)?;
                    if !matches_initial(&prior.capture, *end, *digest)? {
                        return Err(differs());
                    }
                    legacy = Some(prior.capture);
                }
                _ => return Err(differs()),
            }
        }
        let record = match held.as_slice() {
            [] => match legacy.as_ref() {
                Some(prior) if input.extends(prior) => true,
                Some(_) => return Err(differs()),
                None => true,
            },
            [initial] if capture == initial => false,
            [initial] if !initial.complete && capture.complete && input.extends(initial) => true,
            [initial, complete]
                if !initial.complete && complete.complete && capture == complete =>
            {
                false
            }
            _ => return Err(differs()),
        };
        if record {
            for receipt in legacy.iter().chain(std::iter::once(capture)) {
                let text =
                    binding.put::<blobencodings::UTF8String, _>(serde_json::to_string(receipt)?);
                binding +=
                    entity! { ExclusiveId::force_ref(&run) @ attrs::vibe_archive_capture: text };
            }
            self.publish(binding)
                .context("Bind the Vibe capture to this run")?;
        }
        let published = crate::archive::Archive::with_storage(self.storage.clone())
            .publish_projected_unit(pieces)
            .with_context(|| format!("Archiving Vibe session {session} failed"))?;
        // Vibe stores partial evidence too. The resident archive gate
        // currently applies to Claude and Agy.
        if capture.complete {
            self.publish(
                entity! { ExclusiveId::force_ref(&run) @ attrs::archive_imported: capture.bytes }
                    .into(),
            )
            .context("Record the completed Vibe archive import")?;
        }
        let export_note = if input.unsupported_export {
            " The export metadata is unsupported; coverage is from the native journal."
        } else {
            ""
        };
        Ok(format!(
            "Vibe session {session} was archived with {coverage} coverage ({} pieces; export \
             outcome: {}; first missing sequence: {}; trailing bytes held: {}).{export_note}",
            published.pieces,
            summary.export_outcome.as_deref().unwrap_or("unavailable"),
            summary
                .missing_sequence
                .map_or_else(|| "none".to_owned(), |n| n.to_string()),
            summary.trailing_bytes_held,
        ))
    }

    /// Import the run's own part of its conversation's transcript.
    ///
    /// The part is bound once, before anything is imported: the bytes
    /// through the last complete line, their digest, and the unfinished
    /// tail withheld after them. A replay imports exactly those bytes while
    /// the file still begins with them, and refuses otherwise, so what a
    /// later run appended never goes in under this one. A complete line
    /// that does not parse is damage and fails the import; an unfinished
    /// last line is not, and is only withheld.
    ///
    /// No boundary is bound while a newer run continues the same
    /// conversation (its end is then not this run's), nor while whether one
    /// started is unknown.
    fn archive_part(
        &self,
        view: &RunView,
        newer: Option<&[RunView]>,
        found: &RunTranscript,
    ) -> std::result::Result<String, String> {
        let conversation = &found.conversation;
        let bytes = crate::archive_source::read_file(&found.path).map_err(|error| {
            format!(
                "Reading the transcript of its conversation {conversation} failed ({error:#}); \
                 nothing was archived, and settling again retries it."
            )
        })?;
        let digest_of =
            |part: &[u8]| -> DigestValue { Inline::new(*blake3::hash(part).as_bytes()) };
        let (end, withheld) = match (view.archive_end.as_slice(), view.archive_digest.as_slice()) {
            ([end], [digest]) => {
                let part = usize::try_from(*end)
                    .ok()
                    .and_then(|end| bytes.as_ref().get(..end));
                if part.is_none_or(|part| digest_of(part) != *digest) {
                    return Err(format!(
                        "The transcript of its conversation {conversation} no longer begins with \
                         the {end} bytes recorded as this run's part, so nothing was archived."
                    ));
                }
                (*end, view.archive_withheld.first().copied().unwrap_or(0))
            }
            ([], []) => {
                let Some(newer) = newer else {
                    return Err(format!(
                        "Whether a newer run of the zooid started is unknown, so this run's part \
                         of its conversation {conversation} was not bound and nothing was \
                         archived; settling again retries it."
                    ));
                };
                let locator = format!("session/{conversation}");
                if let Some(later) = newer
                    .iter()
                    .find(|run| run.source_locator.contains(&locator))
                {
                    return Ok(format!(
                        "Run {:x} of the same zooid continues its conversation {conversation}, \
                         and this run's end in it was never recorded, so nothing was archived \
                         for this run; that run's settlement archives the conversation.",
                        later.id
                    ));
                }
                let end = bytes
                    .iter()
                    .rposition(|&byte| byte == b'\n')
                    .map_or(0, |at| at + 1);
                let withheld = (bytes.len() - end) as u64;
                if end == 0
                    && view.limit_ended
                    && found.source == crate::archive::ImportSource::ClaudeCode
                {
                    return Err("The Claude capacity result has no complete transcript record to archive yet.".to_owned());
                }
                let end = end as u64;
                let digest = digest_of(&bytes.as_ref()[..end as usize]);
                let bound = entity! { ExclusiveId::force_ref(&view.id) @
                    attrs::archive_end: end,
                    attrs::archive_digest: digest,
                    attrs::archive_withheld?: (withheld > 0).then_some(withheld),
                };
                self.publish(bound.into()).map_err(|error| {
                    format!(
                        "Recording this run's part of its conversation {conversation} failed \
                         ({error:#}); nothing was archived, and settling again retries it."
                    )
                })?;
                (end, withheld)
            }
            (ends, digests) => {
                return Err(format!(
                    "It recorded {} archive ends and {} digests for its conversation \
                     {conversation}, so nothing was archived.",
                    ends.len(),
                    digests.len()
                ))
            }
        };
        let tail = if withheld > 0 {
            format!(
                " An unfinished last line of {withheld} bytes was withheld: the run stopped \
                 while it was written."
            )
        } else {
            String::new()
        };
        // What the archive holds is recorded only once it holds it: a fresh
        // context of a resident waits for this.
        let imported_fact = |end: u64, codex_capacity: bool, codex_provider_err: Option<&str>| {
            let mut frag = Fragment::empty();
            let err_h = codex_provider_err
                .map(|reason| frag.put::<blobencodings::UTF8String, _>(reason.to_owned()));
            frag += entity! { ExclusiveId::force_ref(&view.id) @
                attrs::archive_imported: end,
                metadata::tag?: codex_capacity.then_some(TAG_LIMIT_ENDED_RUN),
                metadata::tag?: codex_provider_err.map(|_| TAG_PROVIDER_ERROR_RUN),
                attrs::provider_error?: err_h,
            };
            self.publish(frag).map_err(|error| {
                format!(
                    "Its conversation {conversation} was archived, but recording that failed \
                         ({error:#}); settling again records it."
                )
            })
        };
        if end == 0 {
            imported_fact(0, false, None)?;
            return Ok(format!(
                "Its conversation {conversation} has no complete line to archive.{tail}"
            ));
        }
        let imported = (|| -> Result<usize> {
            let source_name = found
                .path
                .to_str()
                .ok_or_else(|| anyhow!("{} is not UTF-8", found.path.display()))?
                .to_owned();
            let receipt = crate::archive::Archive::with_storage(self.storage.clone()).import(
                found.source,
                &source_name,
                bytes.slice(..end as usize),
                &std::collections::BTreeMap::new(),
            )?;
            Ok(receipt.publication.pieces)
        })();
        // Pieces are what the import staged; the same bytes again stage the
        // same pieces, which add nothing new.
        match imported {
            Ok(pieces) => {
                let codex_capacity = found.source == crate::archive::ImportSource::Codex
                    && hosted_end_exit(view)
                    && pieces > 0
                    && withheld == 0
                    && hosted::codex_context_limit(&bytes.as_ref()[..end as usize]);
                let codex_provider_err = if !codex_capacity
                    && found.source == crate::archive::ImportSource::Codex
                    && hosted_end_exit(view)
                    && withheld == 0
                {
                    hosted::codex_provider_error(&bytes.as_ref()[..end as usize])
                } else {
                    None
                };
                imported_fact(end, codex_capacity, codex_provider_err.as_deref())?;
                Ok(format!(
                    "Its conversation {conversation} was archived ({pieces} pieces, {end} bytes).{tail}"
                ))
            }
            Err(error) => Err(format!(
                "Archiving its conversation {conversation} failed ({error:#}); settling again \
                 retries it.{tail}"
            )),
        }
    }

    /// The runs of the same zooid that started after `run`, oldest first.
    fn newer_runs(&self, run: Id) -> Result<Vec<RunView>> {
        self.observe_after_write(|facts, reader| {
            let start = |at: IntervalValue| {
                at.try_from_inline::<(Epoch, Epoch)>()
                    .ok()
                    .map(|(from, _)| from)
            };
            let found = find!(
                (spawn: Id, started: IntervalValue),
                pattern!(facts, [{ run @ attrs::of: ?spawn, metadata::started_at: ?started }])
            )
            .collect::<Vec<_>>();
            let [(spawn, started)] = found.as_slice() else {
                bail!(
                    "run {run:x} records {} spawn and start pairs, so which runs are newer \
                     cannot be told",
                    found.len()
                );
            };
            let this = start(*started)
                .ok_or_else(|| anyhow!("run {run:x}'s start time is not an interval"))?;
            let mut newer = find!(
                (other: Id, at: IntervalValue),
                pattern!(facts, [{ ?other @
                    metadata::tag: KIND_RUN,
                    attrs::of: *spawn,
                    metadata::started_at: ?at,
                }])
            )
            .filter_map(|(other, at)| {
                let from = start(at)?;
                (other != run && from > this).then_some((from, other, at))
            })
            .collect::<Vec<_>>();
            newer.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
            Ok(newer
                .into_iter()
                .map(|(_, other, at)| run_view(facts, reader, other, at))
                .collect())
        })
    }

    /// Where a provider keeps an ended run's transcript, and the importer
    /// that reads it.
    ///
    /// - agy: `transcript_full.jsonl` of the run's conversation in the
    ///   zooid's own home: the one its result named, or that its launch
    ///   continued. A run that recorded none (killed before its result) is
    ///   matched once, at its first archive attempt and only while no newer
    ///   run of the zooid exists, to the one conversation in its home that
    ///   changed after it started; several, or a newer run, choose none.
    ///   The match is recorded on the run before anything is read, so a
    ///   replay never looks again.
    /// - claude: the session file of the run's `session/<id>` under
    ///   claude's projects.
    /// - mistral: uses the launch's Vibe home and a multi-document reader
    ///   ([`Self::archive_vibe_run`]).
    /// - codex: the top-level exec rollout in this run's own CODEX_HOME.
    /// - local: Drive archives as it lives.
    fn run_transcript(
        &self,
        name: &str,
        agent: &str,
        view: &RunView,
        newer: Option<&[RunView]>,
    ) -> Located {
        if agent == Provider::Mistral.name() {
            return Located::Vibe;
        }
        if agent == Provider::Codex.name() {
            return self.codex_run_transcript(name, view);
        }
        let sessions: Vec<&str> = view
            .source_locator
            .iter()
            .filter_map(|locator| locator.strip_prefix("session/"))
            .collect();
        if sessions.len() > 1 {
            return Located::Refused(format!(
                "It recorded {} conversations, so none was archived at settlement.",
                sessions.len()
            ));
        }
        let session = sessions.first().map(|id| id.to_string());
        if agent == Provider::Claude.name() {
            // No session is not no conversation: a run launched before spawn
            // chose claude's session, and killed before its result, may have
            // lived turns no search here can find.
            let Some(session) = session else {
                return Located::Refused(
                    "It recorded no session, so whether it wrote a conversation cannot be told \
                     and nothing was archived at settlement; ingest-sessions reads claude's \
                     projects."
                        .to_owned(),
                );
            };
            return match self.claude_session_search(&session) {
                Ok(Some(path)) => Located::Found(RunTranscript {
                    conversation: session,
                    path,
                    source: crate::archive::ImportSource::ClaudeCode,
                }),
                // Its session was chosen at launch, and no project under
                // claude's projects holds it: claude wrote none, unless the
                // run says otherwise ([`Self::archive_run`]).
                Ok(None) => Located::Nothing(format!(
                    "Its session {session} has no transcript under claude's projects."
                )),
                Err(error) => Located::Refused(format!(
                    "Looking for its session {session} under claude's projects failed \
                     ({error:#}); settling again retries it."
                )),
            };
        }
        if agent != Provider::Agy.name() {
            return Located::Outside;
        }
        let home = self.launch.agy_home(name);
        let conversation = match session {
            Some(id) => id,
            None => match self.match_agy_conversation(&home, view, newer) {
                Ok(id) => id,
                Err(located) => return located,
            },
        };
        let path = match super::agy::transcript(&home, &conversation) {
            Ok(path) => path,
            Err(error) => return Located::Refused(format!("{error:#}")),
        };
        if !path.is_file() {
            return Located::Refused(format!(
                "Its conversation {conversation} has no transcript in {} to archive.",
                home.display()
            ));
        }
        Located::Found(RunTranscript {
            conversation,
            path,
            source: crate::archive::ImportSource::Agy,
        })
    }

    fn codex_run_transcript(&self, name: &str, view: &RunView) -> Located {
        let home = hosted::codex_home(&self.launch.state_dir, name, view.id);
        let locate = || -> Result<Located> {
            // Old launches shared a home and carry no exact run binding.
            if !home.try_exists().context("inspect this run's Codex home")? {
                return Ok(Located::Outside);
            }
            let bound = match view.source_locator.as_slice() {
                [] => None,
                [locator] => Some(
                    locator
                        .strip_prefix("session/")
                        .context("invalid Codex source locator")?,
                ),
                _ => bail!("the Codex run has several source locators"),
            };
            let Some(rollout) = hosted::codex_rollout_for(&home, bound)? else {
                return Ok(if view.source_locator.is_empty() {
                    Located::Nothing("Its own Codex home contains no exec rollout.".to_owned())
                } else {
                    Located::Refused("Its bound Codex rollout could not be found.".to_owned())
                });
            };
            let locator = format!("session/{}", rollout.session);
            match view.source_locator.as_slice() {
                [] => {
                    let mut fragment = Fragment::empty();
                    let text = fragment.put::<blobencodings::UTF8String, _>(locator);
                    fragment += entity! { ExclusiveId::force_ref(&view.id) @
                        crate::schemas::blockdag::source_projection::source_locator: text,
                    };
                    self.publish(fragment)
                        .context("record this run's Codex session")?;
                }
                [held] if held == &locator => {}
                _ => bail!("the Codex rollout differs from this run's recorded session"),
            }
            Ok(Located::Found(RunTranscript {
                conversation: rollout.session,
                path: rollout.path,
                source: crate::archive::ImportSource::Codex,
            }))
        };
        locate().unwrap_or_else(|error| {
            Located::Refused(format!(
                "Locating the run's Codex rollout failed ({error:#}); settling again retries it."
            ))
        })
    }

    /// The conversation of an agy run that recorded none, from its home,
    /// recorded on the run as its `session/<id>` ([`Self::run_transcript`]).
    fn match_agy_conversation(
        &self,
        home: &Path,
        view: &RunView,
        newer: Option<&[RunView]>,
    ) -> std::result::Result<String, Located> {
        match newer {
            None => {
                return Err(Located::Refused(
                    "It recorded no conversation, and whether a newer run of the zooid started \
                     is unknown, so none was chosen from its home; settling again retries it."
                        .to_owned(),
                ))
            }
            Some([later, ..]) => {
                return Err(Located::Refused(format!(
                    "It recorded no conversation, and run {:x} of the same zooid started after \
                     it, so which conversation in the home was its own cannot be told; none \
                     was archived at settlement.",
                    later.id
                )))
            }
            Some([]) => {}
        }
        // Only a search that found nothing is final; a failed one is retried.
        if view
            .archive_outcome
            .iter()
            .any(|outcome| outcome == NO_CONVERSATION)
        {
            return Err(Located::Refused(
                "It recorded no conversation, and its first search of its home found none, so \
                 none is chosen now."
                    .to_owned(),
            ));
        }
        let started = view
            .started
            .and_then(|at| at.try_from_inline::<(Epoch, Epoch)>().ok())
            .map(|(from, _)| from)
            .ok_or_else(|| Located::Refused("Its start time is unreadable.".to_owned()))?;
        let changed = super::agy::conversations_changed_since(home, |modified| {
            modified
                .duration_since(std::time::UNIX_EPOCH)
                .is_ok_and(|at| Epoch::from_unix_seconds(at.as_secs_f64()) >= started)
        })
        .map_err(|error| {
            Located::Refused(format!(
                "Reading the conversations in {} failed ({error:#}); settling again retries it.",
                home.display()
            ))
        })?;
        let conversation = match changed.as_slice() {
            [] => return Err(Located::Nothing(NO_CONVERSATION.to_owned())),
            [one] => one.clone(),
            several => {
                return Err(Located::Refused(format!(
                    "{} conversations in its home changed during the run ({}), so none was \
                     chosen.",
                    several.len(),
                    several.join(", ")
                )))
            }
        };
        let mut fragment = Fragment::empty();
        let locator =
            fragment.put::<blobencodings::UTF8String, _>(format!("session/{conversation}"));
        fragment += entity! { ExclusiveId::force_ref(&view.id) @
            crate::schemas::blockdag::source_projection::source_locator: locator,
        };
        self.publish(fragment).map_err(|error| {
            Located::Refused(format!(
                "Recording that its conversation is {conversation} failed ({error:#}); nothing \
                 was archived, and settling again retries it."
            ))
        })?;
        Ok(conversation)
    }

    /// The messages addressed to the zooid that it has not acknowledged,
    /// named in its settle message so the spawner sees what may be unhandled
    /// instead of assuming it was. It says unacknowledged, not unread: a fed
    /// zooid is shown its news as it arrives, and a context can end at its limit
    /// before it could acknowledge one it read. An inbox that cannot be read
    /// is said so, not reported as empty.
    fn unread_note(&self, name: &str) -> String {
        match self.unread(name) {
            Ok(unread) => {
                let labels: Vec<String> = unread
                    .entries
                    .iter()
                    .map(|entry| format!("{:x} from {}", entry.id, entry.from_label))
                    .collect();
                let partial_view = !unread.notes.is_empty();
                let mut text = if labels.is_empty() {
                    String::new()
                } else {
                    match (unread.truncated, partial_view) {
                        (true, false) => format!(
                            " It left at least {} message(s) sent to it unacknowledged (newest {} \
                             shown): {}.",
                            labels.len().saturating_add(1),
                            labels.len(),
                            labels.join(", ")
                        ),
                        (true, true) => format!(
                            " In the available records, it left at least {} message(s) sent to it \
                             unacknowledged (newest {} shown): {}.",
                            labels.len().saturating_add(1),
                            labels.len(),
                            labels.join(", ")
                        ),
                        (false, false) => format!(
                            " It left {} message(s) sent to it unacknowledged: {}.",
                            labels.len(),
                            labels.join(", ")
                        ),
                        (false, true) => format!(
                            " In the available records, it left {} message(s) sent to it \
                             unacknowledged: {}.",
                            labels.len(),
                            labels.join(", ")
                        ),
                    }
                };
                if !unread.notes.is_empty() {
                    let _ = write!(
                        text,
                        " Its inbox read at settle was partial ({}).",
                        unread.notes.join("; ")
                    );
                }
                text
            }
            Err(error) => format!(" Its inbox could not be read at settle: {error:#}."),
        }
    }

    /// The incoming messages addressed to `name` that it has not
    /// acknowledged: the one query settlement and the inbox hooks share.
    fn unread(&self, name: &str) -> Result<UnreadInbox> {
        let mut options = crate::message::ListOptions::new(name);
        options.unread = true;
        options.limit = 50;
        let list = crate::message::Message::with_storage(self.storage.clone()).list(&options)?;
        Ok(UnreadInbox {
            entries: list
                .entries
                .into_iter()
                .filter(|entry| entry.incoming)
                .collect(),
            truncated: list.truncated,
            notes: list.notes,
        })
    }

    /// Answer one of a running claude zooid's inbox hooks: what its unit
    /// script prints as `inbox stop` or `inbox post`. Showing a message never
    /// acknowledges it; the zooid does that itself.
    ///
    /// Stop blocks the end once while anything is unread, naming every
    /// message, and lets the zooid end when it is already continuing from a
    /// Stop block. Post is throttled per run: it reads the inbox at most once
    /// per [`INBOX_POST_INTERVAL_SECS`], under an exclusive lock on the run's
    /// inbox state file so parallel tool calls take turns, and shows only
    /// messages it has not shown this run. A throttled post opens no pile.
    pub fn inbox(&self, request: &InboxRequest) -> InboxAnswer {
        match request.hook {
            InboxHook::Stop => {
                if request.stop_hook_active {
                    return InboxAnswer::default();
                }
                match self.unread(&request.name) {
                    Ok(unread) if unread.entries.is_empty() && unread.notes.is_empty() => {
                        InboxAnswer::default()
                    }
                    Ok(unread) if unread.entries.is_empty() => {
                        let summary = unread.notes.join("; ");
                        InboxAnswer {
                            output: Some(serde_json::json!({
                                "decision": "block",
                                "reason": format!(
                                    "Before you finish: your inbox read ({}) was partial \
                                     ({summary}). Messages sent to you while you worked may be in \
                                     the missing foundation(s). Check with `message_list` (reader \
                                     {}, unread true) if you can, and say in your report if the \
                                     inbox remained partial. This hook stops you only once: your \
                                     next reply ends the run and becomes your report, so give the \
                                     whole report again.",
                                    request.name, request.name
                                ),
                            })),
                            warning: Some(format!("zooid inbox: partial read: {summary}")),
                        }
                    }
                    Ok(unread) => {
                        let warning = (!unread.notes.is_empty()).then(|| {
                            format!("zooid inbox: partial read: {}", unread.notes.join("; "))
                        });
                        InboxAnswer {
                            output: Some(serde_json::json!({
                                "decision": "block",
                                "reason": stop_reason(&request.name, &unread),
                            })),
                            warning,
                        }
                    }
                    Err(error) => inbox_failure(InboxHook::Stop, &error),
                }
            }
            InboxHook::Post => match self.post(request) {
                Ok(answer) => answer,
                Err(error) => inbox_failure(InboxHook::Post, &error),
            },
        }
    }

    /// The zooid's own lock on this host (`<state>/<name>.lock`, never
    /// unlinked). Launch holds it from the persona check until the run
    /// record is published; settlement from reading the zooid's newer runs
    /// until the retire is decided. A launch on another host is not covered.
    pub(super) fn zooid_lock(&self, name: &str) -> Result<std::fs::File> {
        std::fs::create_dir_all(&self.launch.state_dir)
            .with_context(|| format!("create {}", self.launch.state_dir.display()))?;
        let path = self.launch.file(name, "lock");
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .with_context(|| format!("open {}", path.display()))?;
        file.lock()
            .with_context(|| format!("lock {}", path.display()))?;
        Ok(file)
    }

    /// A fed resident's input, written to `out` (the agent's stdin): its
    /// prompt as the first user event, then each read of its news that
    /// holds something not yet delivered, as one user event between turns.
    /// An event holds as many items as fit in one ([`feed_text`]); the rest
    /// stay undelivered, and the next read derives them again: an unread
    /// message is still there, other news as it is by then.
    ///
    /// Delivered is kept in the run's inbox state, the file the inbox hooks
    /// keep what they showed in, under the same lock: an item the
    /// PreInvocation hook showed is not fed again, nor one fed here shown
    /// there. An item is recorded as delivered only once its event was
    /// written whole and flushed; an event cut, unwritten or not flushed
    /// leaves its items undelivered, to be shown again if they are still
    /// news (a message at least once: a second showing is cheap, a lost one
    /// is not). The lock is not held while
    /// writing, as the agent's own hook may wait for it: a hook and the
    /// feeder that read the same new item at once can both show it.
    ///
    /// The run's first read of news waits for the run's record (the launch
    /// starts the unit before it publishes it). It takes what is already
    /// there as the context's past, except unread messages and items that
    /// happened after the run started. Nothing is acknowledged and no
    /// receipt is written.
    ///
    /// Before every read the context is checked: once the conversation is past
    /// its limit, or the zooid despawned after the run started, the feeder
    /// ends, closing the agent's input, and sends nothing more. A failed
    /// write means the agent is gone. A failed read is logged and tried
    /// again at the next one.
    ///
    /// The feeder holds one store for its context, as a long-lived MCP server
    /// does: an open of a live pile costs seconds and takes its lock, and a
    /// held store still sees what other processes write. The run's start
    /// and the conversation it continues are read once, when its record is
    /// here. For claimed runs, `out` must be an unbuffered sink whose `write`
    /// reports positive progress before any `BrokenPipe` (not `LineWriter`).
    pub fn feed(&self, request: &FeedRequest, out: &mut dyn std::io::Write) -> Result<FeedEnd> {
        self.storage.scope(|storage| {
            let held = Spawn {
                storage: storage.clone(),
                ..self.clone()
            };
            held.feed_held(request, out, None, None)
        })
    }

    /// [`Self::feed`] for a parent that holds the agent's input (contract
    /// v0, [`parent`]): it also ends once `stop` is set, which the parent
    /// sets when its child ended or it is going, within a tenth of a second
    /// of any wait. A claimed feeder then fences its run's custody before
    /// it returns, so nothing of the run is handed off afterwards.
    pub fn feed_until(
        &self,
        request: &FeedRequest,
        out: &mut dyn std::io::Write,
        stop: &std::sync::atomic::AtomicBool,
    ) -> Result<FeedEnd> {
        self.storage.scope(|storage| {
            let held = Spawn {
                storage: storage.clone(),
                ..self.clone()
            };
            held.feed_held(request, out, Some(stop), None)
        })
    }

    /// [`Self::feed_until`] that also tells `observe` the conversation the
    /// run's own agy names in its `init` event, the first event a fed agy
    /// writes, before any turn's result. Only a claimed feeder tells, and only
    /// an `init` it read while its run held custody; never once it is stopped.
    /// Custody may have ended by the time `observe` runs, so this is an
    /// observation, not a grant: the node fences its own bind and retirement.
    pub fn feed_until_observed(
        &self,
        request: &FeedRequest,
        out: &mut dyn std::io::Write,
        stop: &std::sync::atomic::AtomicBool,
        observe: &mut ConversationObserver<'_>,
    ) -> Result<FeedEnd> {
        self.storage.scope(|storage| {
            let held = Spawn {
                storage: storage.clone(),
                ..self.clone()
            };
            held.feed_held(request, out, Some(stop), Some(observe))
        })
    }

    fn feed_held(
        &self,
        request: &FeedRequest,
        out: &mut dyn std::io::Write,
        stop: Option<&std::sync::atomic::AtomicBool>,
        mut observe: Option<&mut ConversationObserver<'_>>,
    ) -> Result<FeedEnd> {
        if request.provider == Provider::Codex {
            return self.feed_claimed_codex(request, out, stop, observe);
        }
        let stopping = || stop.is_some_and(|stop| stop.load(std::sync::atomic::Ordering::SeqCst));
        let prompt_path = self.launch.file(&request.name, "prompt");
        let prompt = std::fs::read_to_string(&prompt_path)
            .with_context(|| format!("read {}", prompt_path.display()))?;
        let claude = request.provider == Provider::Claude;
        if !send_as(request.provider, out, &prompt) {
            return Ok(FeedEnd::AgentGone);
        }
        // The prompt is the first write: its turn is the first to end.
        let mut claude = claude.then(|| {
            let session = claude_session_for(request.run);
            ClaudeFeed {
                report: super::claude_feed::ReportReader::new(
                    self.launch.file(&request.name, "report"),
                    session.clone(),
                ),
                session,
                written_at: 0,
                steered: false,
                told_held: None,
                quota: Default::default(),
            }
        });
        let home = self.launch.agy_home(&request.name);
        let handoff = request
            .claimed
            .then(|| super::handoff::Handoff::new(&self.launch.state_dir, &request.name));
        let mut in_custody = false;
        // Only a claimed feeder with an observer reads its run's report.
        let mut init = (handoff.is_some() && observe.is_some())
            .then(|| InitReader::new(self.launch.file(&request.name, "report"), request.provider));
        let mut started = None;
        let mut unread_cutoff = None;
        let mut despawn_watch = crate::storage::ScopeWatch::default();
        let mut round = 0u64;
        loop {
            if stopping() {
                if let Some(handoff) = &handoff {
                    handoff.close(request.run).with_context(|| {
                        format!("zooid feed {}: fencing the run's custody", request.name)
                    })?;
                }
                return Ok(FeedEnd::Stopped);
            }
            if started.is_none() {
                match self.run_started(request.run) {
                    Ok(found) => {
                        if let Some((run_start, _, _)) = &found {
                            unread_cutoff = match self.unread_cutoff(request.run, *run_start) {
                                Ok(cutoff) => Some(cutoff),
                                Err(error) => {
                                    eprintln!(
                                        "zooid feed {}: reading unread cutoff failed: {error:#}",
                                        request.name
                                    );
                                    Some(*run_start)
                                }
                            };
                        }
                        started = found;
                    }
                    Err(error) => eprintln!(
                        "zooid feed {}: reading the run's start failed: {error:#}",
                        request.name
                    ),
                }
            }
            if let Some((started, continued, from)) = &started {
                let started = *started;
                let unread_cutoff = unread_cutoff.unwrap_or(started);
                if let (Some(handoff), false) = (&handoff, in_custody) {
                    match handoff.open(request.run, *from) {
                        Ok(()) => {
                            in_custody = true;
                            if request.provider == Provider::Agy {
                                if let Err(error) = handoff.recover_clipped_hook(request.run, &home)
                                {
                                    eprintln!(
                                        "zooid feed {}: predecessor hook remains held: {error:#}",
                                        request.name
                                    );
                                }
                            }
                        }
                        Err(error) => eprintln!(
                            "zooid feed {}: taking the run's custody of its offers failed: \
                             {error:#}",
                            request.name
                        ),
                    }
                }
                if let (Some(handoff), true, Some(reader), Some(observe)) =
                    (&handoff, in_custody, init.as_mut(), observe.as_deref_mut())
                {
                    // A Claude run's conversation is its own session, which
                    // its launch chose.
                    let expected = match &claude {
                        Some(claude) => Some(claude.session.as_str()),
                        None => continued.as_deref(),
                    };
                    if !stopping() && self.observe_init(request, handoff, reader, expected, observe)
                    {
                        init = None;
                    }
                }
                // Custody ends with the context, its despawn or its agent:
                // nothing of this run is handed off afterwards.
                let end_custody = || {
                    if let Some(handoff) = &handoff {
                        if let Err(error) = handoff.close(request.run) {
                            eprintln!(
                                "zooid feed {}: ending the run's custody failed: {error:#}",
                                request.name
                            );
                        }
                    }
                };
                if claude.is_none()
                    && self.context_over(&home, continued.as_deref(), started, *from)
                {
                    end_custody();
                    // Running out of context is no goodbye: the input
                    // closes and nothing is asked for. A turn under way is
                    // ended by the hooks; a context summarised or reported
                    // full as a turn ended simply ends here. agy exits once its input
                    // is closed and no background task of its runs; one that
                    // does not is stopped ([`Spawn::outlive_input`]).
                    return Ok(FeedEnd::ContextOver);
                }
                // A zooid that despawned during this context, by its own word or
                // its spawner's, is fed nothing more: its input closes, its
                // turn ends, and no next context starts.
                match self.despawned_since_watched(&request.name, started, &mut despawn_watch) {
                    Ok(Some(_)) => {
                        end_custody();
                        return Ok(FeedEnd::Despawned);
                    }
                    Ok(None) => {}
                    Err(error) => eprintln!(
                        "zooid feed {}: reading whether it despawned failed: {error:#}",
                        request.name
                    ),
                }
                if let (Some(handoff), Some(claude)) = (&handoff, claude.as_mut()) {
                    // The node delivers to a Claude, judged by its session's
                    // transcript ([`super::handoff::claude_turn`]).
                    if let Some(end) = self.feed_claimed_claude(request, handoff, claude, out) {
                        end_custody();
                        return Ok(end);
                    }
                } else if let Some(handoff) = &handoff {
                    // The node delivers: an offer goes in only between turns.
                    let mut gone = false;
                    if let Err(error) = handoff.hand_off_stdin(request.run, |text| {
                        send_stdin_as(Provider::Agy, out, text).inspect_err(|_| gone = true)
                    }) {
                        eprintln!(
                            "zooid feed {}: handing an offer to the agent failed: {error:#}",
                            request.name
                        );
                    }
                    if gone {
                        end_custody();
                        return Ok(FeedEnd::AgentGone);
                    }
                } else if let Some(claude) = claude.as_mut() {
                    if let Some(end) =
                        self.feed_claude(request, started, unread_cutoff, claude, out)?
                    {
                        return Ok(end);
                    }
                } else {
                    match self.news.news(&self.storage, &request.name) {
                        Ok(items) => {
                            let new = self.undelivered(
                                &request.name,
                                request.run,
                                started,
                                unread_cutoff,
                                items,
                            )?;
                            if !new.is_empty() {
                                let (text, held) = feed_text(&request.name, &new);
                                let new = &new[..held];
                                if !send(out, &text) {
                                    eprintln!(
                                        "zooid feed {}: an event was not written whole; its {} \
                                     item(s) stay undelivered",
                                        request.name,
                                        ids_text(new)
                                    );
                                    return Ok(FeedEnd::AgentGone);
                                }
                                let ids: Vec<Id> = new.iter().map(|item| item.id).collect();
                                self.delivered(&request.name, request.run, &ids)?;
                            }
                        }
                        Err(error) => eprintln!(
                            "zooid feed {}: reading news failed: {error:#}",
                            request.name
                        ),
                    }
                }
            }
            round += 1;
            if request.rounds.is_some_and(|rounds| round >= rounds) {
                return Ok(FeedEnd::Rounds);
            }
            let deadline = std::time::Instant::now() + request.interval;
            loop {
                let now = std::time::Instant::now();
                if now >= deadline || stopping() {
                    break;
                }
                std::thread::sleep((deadline - now).min(Duration::from_millis(100)));
            }
        }
    }

    /// Fast path for `feed_held` and `feed_claimed_codex`'s 1-second despawn
    /// check: skips `acquire_facts` and `show_in` when the exact `Spawn` and
    /// canonical Rank9 records, proofs, and blobs observed by the last
    /// `Ok(None)` check are unchanged (even while unrelated blobs land in the
    /// pile).
    ///
    /// Reads the stored canonical Rank9 view directly rather than failing on
    /// transient unindexed foundations in a shared multi-role collection:
    /// despawn is monotone, so an already-indexed despawn is
    /// observed immediately even while an unrelated commit awaits indexing,
    /// and `ObservedStore` records the canonical Rank9 handle so the watch
    /// invalidates as soon as background maintenance indexes any pending
    /// foundation.
    pub(super) fn despawned_since_watched(
        &self,
        name: &str,
        since: hifitime::Epoch,
        watch: &mut crate::storage::ScopeWatch,
    ) -> Result<Option<Id>> {
        use triblespace::core::collection::observed_store::ObservedStore;
        let unchanged = self.storage.with_authored(|authored, _| {
            let host = authored.key().id().host();
            let sampled = authored.store().snapshot()?;
            Ok(watch.is_unchanged(&sampled, host))
        })?;
        if unchanged {
            return Ok(None);
        }
        watch.clear();
        let (found, sampled, host, deps, can_cache) =
            self.storage.with_authored(|authored, runtime| {
                let node = authored.key().id();
                let host = node.host();
                let source = self.storage.open_collection_read_as(
                    authored.store(),
                    DEFAULT_SCOPE_ID,
                    &node,
                    runtime,
                )?;
                let sampled = authored.store().snapshot()?;
                let observed = ObservedStore::new(sampled.clone());
                let reader = AcquiringReader::new(observed.clone(), Arc::clone(runtime));
                let (facts, can_cache) =
                    match crate::storage::stored_canonical_facts(&reader, source)
                        .context("read Spawn Rank9 collection")?
                    {
                        Some(attached) => (
                            attached
                                .view::<FactArchive>()
                                .context("read Spawn Rank9 collection")?,
                            true,
                        ),
                        None => (
                            crate::storage::empty_facts()?,
                            source
                                .admitted(&reader)
                                .context("resolve Spawn admitted foundations")?
                                .is_empty(),
                        ),
                    };
                let found = show_in(&facts, &reader, name)?
                    .declared
                    .despawned_since(since)
                    .map(|head| head.id);
                Ok((found, sampled, host, observed.dependencies(), can_cache))
            })?;
        if found.is_none() && can_cache {
            watch.record_dependencies(sampled, host, deps);
        }
        Ok(found)
    }

    /// Record the quota readings a fed Claude's report holds that are due
    /// ([`super::claude_feed::QuotaWatch`]), as observations of the account
    /// named in [`LaunchConfig::claude_quota_account`]. Nothing here stops
    /// or fails the feed: without an account nothing is recorded, and a
    /// failed record is told and tried again on the next change, or an
    /// hour later.
    fn record_claude_quota(
        &self,
        name: &str,
        watch: &mut super::claude_feed::QuotaWatch,
        latest: &[super::claude_feed::RateLimit],
    ) {
        let Some(account_file) = &self.launch.claude_quota_account else {
            return;
        };
        if latest.is_empty() {
            return;
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_secs() as i64);
        let due = watch.due(latest, now);
        if due.is_empty() {
            return;
        }
        let account = match std::fs::read_to_string(account_file) {
            Ok(text) => text.trim().to_owned(),
            Err(_) => return,
        };
        if account.is_empty() {
            return;
        }
        watch.mark(&due);
        let host = match crate::quota::local_host() {
            Ok(host) => host,
            Err(error) => {
                eprintln!("zooid feed {name}: no host name for the Claude quota: {error:#}");
                return;
            }
        };
        let quota = crate::quota::Quota::with_storage(self.storage.clone());
        for (reading, observed_at) in due {
            let observation = crate::quota::Observation {
                provider: crate::schemas::quota::PROVIDER_CLAUDE,
                account: account.clone(),
                window_secs: reading.window_secs,
                used_percent: reading.used_percent,
                resets_at: reading.resets_at,
                observed_at,
                host: host.clone(),
                bucket: None,
            };
            if let Err(error) = quota.record(observation) {
                eprintln!(
                    "zooid feed {name}: recording a Claude quota reading ({} s window) failed: \
                     {error:#}",
                    reading.window_secs
                );
            }
        }
    }

    /// Quota comes from the same provider report whoever delivers the news.
    fn read_claude_report(
        &self,
        name: &str,
        claude: &mut ClaudeFeed,
    ) -> Option<super::claude_feed::Turns> {
        let turns = match claude.report.advance() {
            Ok(turns) => turns.clone(),
            Err(error) => {
                eprintln!("zooid feed {name}: reading the run's report failed: {error:#}");
                return None;
            }
        };
        self.record_claude_quota(name, &mut claude.quota, claude.report.rate_limits());
        Some(turns)
    }

    /// One read of a fed Claude ([`super::claude_feed`]). Nothing is written
    /// while a turn is under way: a turn has ended once a `result` follows
    /// the last write. Then the offer in flight, if any, is delivered if the
    /// session's transcript shows it presented, and held otherwise; a held
    /// offer lets nothing more in. A context past its share of the window,
    /// or compacted, ends here, between turns. Otherwise the news not yet
    /// delivered goes in as one event, the offer in flight. `Some` is the
    /// feeder's end.
    fn feed_claude(
        &self,
        request: &FeedRequest,
        started: Epoch,
        unread_cutoff: Epoch,
        claude: &mut ClaudeFeed,
        out: &mut dyn std::io::Write,
    ) -> Result<Option<FeedEnd>> {
        let (name, run) = (&request.name, request.run);
        let Some(turns) = self.read_claude_report(name, claude) else {
            return Ok(None);
        };
        if !turns.idle_since(claude.written_at) {
            return Ok(None);
        }
        let transcript = self.claude_session_file(&claude.session);
        let mut held = false;
        if let Some(offer) = self.with_inbox_state(name, run, |state| state.offer.clone())? {
            // A failed turn is no delivery: the CLI writes the news and an
            // API error to the transcript, and no answer. Its offer stays
            // undelivered, and the input closes below.
            let shown = !turns.failed
                && match &transcript {
                    Some(path) => {
                        super::claude_feed::presented(path, offer.transcript_at, &offer.nonce)
                            .unwrap_or_else(|error| {
                                eprintln!(
                            "zooid feed {name}: reading the session's transcript failed: {error:#}"
                        );
                                false
                            })
                    }
                    None => false,
                };
            if shown {
                self.with_inbox_state(name, run, |state| {
                    for id in &offer.ids {
                        if !state.shown.contains(id) {
                            state.shown.push(*id);
                        }
                    }
                    state.offer = None;
                    state.unseen = 0;
                })?;
                claude.told_held = None;
            } else if turns.failed {
                // Not delivered, and not offered again: the input closes
                // below, and it stays undelivered.
            } else if !offer.ended {
                // The CLI can write its result to stdout before the turn's
                // lines reach the session's transcript: the next read
                // decides, so a late file does not bring the news twice.
                self.with_inbox_state(name, run, |state| {
                    if let Some(offer) = state.offer.as_mut() {
                        offer.ended = true;
                    }
                })?;
                return Ok(None);
            } else {
                // Its turn ended, and nothing shows it was read: it is not
                // delivered. Offered again it may come twice, which is cheap;
                // lost, it is not. After MAX_UNSEEN_OFFERS such turns in a
                // row the feeder holds it: a transcript it cannot read must
                // not turn news into turns without end.
                let unseen = self.with_inbox_state(name, run, |state| {
                    if state.unseen < MAX_UNSEEN_OFFERS {
                        state.unseen += 1;
                        if state.unseen < MAX_UNSEEN_OFFERS {
                            state.offer = None;
                        }
                    }
                    state.unseen
                })?;
                if unseen < MAX_UNSEEN_OFFERS {
                    eprintln!(
                        "zooid feed {name}: the turn after news {} ended, and session {}'s \
                         transcript does not show it presented; its {} item(s) are offered again",
                        offer.nonce,
                        claude.session,
                        offer.ids.len()
                    );
                } else {
                    held = true;
                    if claude.told_held.as_deref() != Some(offer.nonce.as_str()) {
                        eprintln!(
                            "zooid feed {name}: {unseen} news turns in a row ended with nothing \
                             in session {}'s transcript showing them presented; news {} and its \
                             {} item(s) stay held, not delivered, and nothing more is written \
                             until the transcript shows it",
                            claude.session,
                            offer.nonce,
                            offer.ids.len()
                        );
                        claude.told_held = Some(offer.nonce.clone());
                    }
                }
            }
        }
        if turns.failed {
            eprintln!(
                "zooid feed {name}: its turn ended in an error result; its input closes, so it \
                 ends as an unfed run does"
            );
            return Ok(Some(FeedEnd::TurnFailed));
        }
        if turns.over(request.context_percent) {
            // Running out of context is no goodbye, as for agy: the input
            // closes after a completed turn, and the next context starts by
            // itself once settlement reads what is recorded here
            // ([`reached_its_limit`]).
            // Recorded first: closed with nothing recorded, its run would
            // settle as a plain end, and a standing zooid would rest with no
            // next context. Nothing more is written while it is not.
            if let Err(error) = self.record_claude_end(run, &turns, request.context_percent) {
                eprintln!(
                    "zooid feed {name}: recording the context's end failed: {error:#}; its \
                     input stays open, and the next read tries again"
                );
                return Ok(None);
            }
            return Ok(Some(FeedEnd::ContextOver));
        }
        if held {
            return Ok(None);
        }
        let items = match self.news.news(&self.storage, name) {
            Ok(items) => items,
            Err(error) => {
                eprintln!("zooid feed {name}: reading news failed: {error:#}");
                return Ok(None);
            }
        };
        let new = self.undelivered(name, run, started, unread_cutoff, items)?;
        if new.is_empty() {
            return Ok(None);
        }
        let (text, count) = feed_text(name, &new);
        let ids: Vec<Id> = new[..count].iter().map(|item| item.id).collect();
        let nonce = format!("news {:x}", *ufoid());
        let text = format!("[{nonce}]\n{text}");
        let written_at = claude.report.position();
        let transcript_at = super::claude_feed::transcript_len(transcript.as_deref());
        self.with_inbox_state(name, run, |state| {
            state.offer = Some(ClaudeOffer {
                ids,
                nonce,
                transcript_at,
                ended: false,
            })
        })?;
        if !send_as(Provider::Claude, out, &text) {
            eprintln!(
                "zooid feed {name}: an event was not written whole; its {} item(s) stay \
                 undelivered",
                ids_text(&new[..count])
            );
            return Ok(Some(FeedEnd::AgentGone));
        }
        claude.written_at = written_at;
        Ok(None)
    }

    /// One read of a claimed fed Claude: the node delivers, and its lookup
    /// judges what was presented ([`super::handoff::claude_turn`]); this
    /// feeder reads no news and settles nothing. Its turns are read from its
    /// report, and the sidecar is stamped idle or not from them, since a fed
    /// Claude has no Stop hook. Between turns, a failed turn or a context
    /// past its share ends the feeder, as unclaimed. The offer prepared for
    /// the run, if any, goes in as one event, with where its session's
    /// transcript stood just before: one in flight at a time, as the sidecar
    /// holds one. It goes in mid-turn too ([`super::handoff::Handoff::steer_stdin_from`]):
    /// the CLI gives it to the model once the running tool ends, between two
    /// steps, and never cuts into one (goal 9757224f; JP, 14 Dec: hear news
    /// as the old windows did, "only if that method doesn't interrupt your
    /// thinking"). One the CLI still holds queued is no turn ended, whatever
    /// result follows its write ([`ClaudeFeed::steered`]). `Some` is the
    /// feeder's end; the caller ends the run's custody.
    fn feed_claimed_claude(
        &self,
        request: &FeedRequest,
        handoff: &super::handoff::Handoff,
        claude: &mut ClaudeFeed,
        out: &mut dyn std::io::Write,
    ) -> Option<FeedEnd> {
        let (name, run) = (&request.name, request.run);
        let turns = self.read_claude_report(name, claude)?;
        let transcript = self.claude_session_file(&claude.session);
        if claude.steered {
            claude.steered = !self.claude_took_in(name, run, handoff, transcript.as_deref());
        }
        let idle = turns.idle_since(claude.written_at) && !claude.steered;
        if let Err(error) = handoff.stopped(run, idle) {
            eprintln!("zooid feed {name}: stamping whether its agent is idle failed: {error:#}");
            return None;
        }
        if idle && turns.failed {
            eprintln!(
                "zooid feed {name}: its turn ended in an error result; its input closes, so it \
                 ends as an unfed run does"
            );
            return Some(FeedEnd::TurnFailed);
        }
        if idle && turns.over(request.context_percent) {
            if let Err(error) = self.record_claude_end(run, &turns, request.context_percent) {
                eprintln!(
                    "zooid feed {name}: recording the context's end failed: {error:#}; its \
                     input stays open, and the next read tries again"
                );
                return None;
            }
            return Some(FeedEnd::ContextOver);
        }
        let from = super::claude_feed::transcript_len(transcript.as_deref());
        let written_at = claude.report.position();
        let mut gone = false;
        let write =
            |text: &str| send_stdin_as(Provider::Claude, out, text).inspect_err(|_| gone = true);
        // Mid-turn only once the run's own `init` is read: the CLI has
        // started this run, and the prompt, written first, is its first input.
        let handed = if idle {
            handoff.hand_off_stdin_from(run, from, write)
        } else if turns.started {
            handoff.steer_stdin_from(run, from, write)
        } else {
            Ok(false)
        };
        match handed {
            Ok(true) => {
                claude.written_at = written_at;
                claude.steered = !idle;
            }
            Ok(false) => {}
            Err(error) => {
                eprintln!("zooid feed {name}: handing an offer to the agent failed: {error:#}")
            }
        }
        gone.then_some(FeedEnd::AgentGone)
    }

    /// Whether the offer this feeder steered into `run` mid-turn is taken in
    /// by now: the session's transcript holds it ([`super::claude_feed::taken_in`]),
    /// or the offer is no longer that one handed off (the node's lookup
    /// accepted it). A session with no transcript to be found has no record
    /// to wait for: its turns are judged from the report alone, as before
    /// mid-turn writes. An unreadable sidecar or a failed read shows nothing
    /// yet, and the next read tries again.
    fn claude_took_in(
        &self,
        name: &str,
        run: Id,
        handoff: &super::handoff::Handoff,
        transcript: Option<&std::path::Path>,
    ) -> bool {
        let offer = match handoff.offer() {
            Ok(offer) => offer,
            Err(error) => {
                eprintln!("zooid feed {name}: reading its offer failed: {error:#}");
                return false;
            }
        };
        let Some(offer) = offer.filter(|offer| {
            offer.run == run
                && offer.state == super::handoff::OfferState::Handing(super::handoff::Path::Stdin)
        }) else {
            return true;
        };
        let Some(transcript) = transcript else {
            return true;
        };
        super::claude_feed::taken_in(
            transcript,
            offer.from,
            &super::handoff::delivery_line(offer.delivery),
        )
        .unwrap_or_else(|error| {
            eprintln!("zooid feed {name}: reading the session's transcript failed: {error:#}");
            false
        })
    }

    /// Record on `run` where a fed Claude's context ended: the last call's
    /// context and the share of the window it was past
    /// ([`attrs::life_occupancy`], [`attrs::life_limit`]), and a compaction
    /// ([`TAG_COMPACTED_RUN`]). [`reached_its_limit`] reads them.
    fn record_claude_end(
        &self,
        run: Id,
        turns: &super::claude_feed::Turns,
        percent: u8,
    ) -> Result<()> {
        self.record_context_end(run, turns.compacted, turns.occupancy, turns.window, percent)
    }

    fn record_context_end(
        &self,
        run: Id,
        compacted: bool,
        occupancy: u64,
        window: Option<u64>,
        percent: u8,
    ) -> Result<()> {
        let mut end = Fragment::empty();
        if compacted {
            end += entity! { ExclusiveId::force_ref(&run) @
                metadata::tag: TAG_COMPACTED_RUN,
            };
        }
        if let Some(window) = window {
            let limit =
                u64::try_from(u128::from(window) * u128::from(percent) / 100).unwrap_or(u64::MAX);
            if occupancy > limit || compacted {
                end += entity! { ExclusiveId::force_ref(&run) @
                    attrs::life_occupancy: occupancy,
                    attrs::life_limit: limit,
                };
            }
        }
        self.publish(end)
    }

    /// Read the run's report for agy's `init` while the run holds custody,
    /// and tell `observe` the conversation it names. A run that continues a
    /// conversation is told only that one. True once nothing more is to be
    /// done: the node was told and bound it, or it is never to be told.
    fn observe_init(
        &self,
        request: &FeedRequest,
        handoff: &super::handoff::Handoff,
        reader: &mut InitReader,
        continued: Option<&str>,
        observe: &mut ConversationObserver<'_>,
    ) -> bool {
        let (name, run) = (&request.name, request.run);
        let conversation = match handoff.while_in_custody(run, || reader.advance()) {
            Ok(Some(InitRead::Named(conversation))) => conversation,
            Ok(Some(InitRead::Waiting) | None) => return false,
            Ok(Some(InitRead::Never(why))) => {
                eprintln!("zooid feed {name}: run {run:x} is left unbound: {why}");
                return true;
            }
            Err(error) => {
                eprintln!("zooid feed {name}: reading the run's init failed: {error:#}");
                return false;
            }
        };
        if let Some(expected) = continued {
            if conversation != expected {
                eprintln!(
                    "zooid feed {name}: run {run:x} continues conversation {expected}, but its \
                     agent named {conversation}; it is left unbound"
                );
                return true;
            }
        }
        match observe(run, &conversation) {
            Ok(()) => true,
            Err(error) => {
                eprintln!(
                    "zooid feed {name}: the node did not bind run {run:x} to {conversation}: \
                     {error:#}; it is told again on the next read"
                );
                false
            }
        }
    }

    /// Watch an agent whose input this feeder has closed at the context
    /// limit.
    /// The agent should end once its turn under way does; if it is still
    /// there when its grace is over, it is not ending (run e790ebeb wrote
    /// empty error steps for 40 hours). Then the run is tagged
    /// [`TAG_STOPPED_UNEXITED_RUN`] first, and only then is its unit's stop
    /// asked for: however fast the stop ends the agent, settlement finds the
    /// tag, and the end is not read as clean. A failed tag still stops the
    /// unit, and the error says so: an agent that keeps spinning costs more
    /// than an end described without the reason, and agy's interrupted
    /// result is not read as the limit hook's end either way
    /// ([`super::agy::ended_by_limit`]).
    pub fn outlive_input(&self, watch: &AgentWatch) -> Result<AgentEnd> {
        let deadline = std::time::Instant::now() + watch.grace;
        loop {
            if !process_alive(watch.agent) {
                return Ok(AgentEnd::Exited);
            }
            let now = std::time::Instant::now();
            if now >= deadline {
                break;
            }
            std::thread::sleep(watch.poll.min(deadline - now));
        }
        let recorded = self.publish(entity! { ExclusiveId::force_ref(&watch.run) @
            metadata::tag: TAG_STOPPED_UNEXITED_RUN,
        });
        let unit = super::unit_for(&watch.name);
        let stopped = self.launcher.stop(&unit);
        match (recorded, stopped) {
            (Ok(()), Ok(())) => Ok(AgentEnd::Stopped),
            (Err(error), Ok(())) => Err(error.context(format!(
                "{unit}'s stop was asked for, its agent still there {} seconds after its \
                 input closed, but recording why failed",
                watch.grace.as_secs()
            ))),
            (recorded, Err(error)) => {
                let error = error.context(format!(
                    "{}'s agent is still there {} seconds after its input closed, and \
                     stopping {unit} failed",
                    watch.name,
                    watch.grace.as_secs()
                ));
                Err(match recorded {
                    Ok(()) => error,
                    Err(record) => error.context(format!("also: record why: {record:#}")),
                })
            }
        }
    }

    /// When `run` started, the conversation it continues, and the byte of
    /// that conversation's transcript its own part starts at (0 for a fresh
    /// one), once its record is here; `None` before. All are in the launch's
    /// record: a continued conversation is recorded on the run as it
    /// launches.
    fn run_started(&self, run: Id) -> Result<Option<(Epoch, Option<String>, u64)>> {
        self.observe(|facts, reader| {
            let started = find!(
                at: IntervalValue,
                pattern!(facts, [{ run @ metadata::started_at: ?at }])
            )
            .filter_map(|at| at.try_from_inline::<(Epoch, Epoch)>().ok())
            .map(|(from, _)| from)
            .next();
            let Some(started) = started else {
                return Ok(None);
            };
            let continued = find!(
                handle: TextHandle,
                pattern!(facts, [{
                    run @ crate::schemas::blockdag::source_projection::source_locator: ?handle
                }])
            )
            .filter_map(|handle| read_text(reader, handle))
            .filter_map(|locator| locator.strip_prefix("session/").map(str::to_owned))
            .next();
            let from = find!(
                count: Inline<inlineencodings::U256BE>,
                pattern!(facts, [{ run @ attrs::archive_start: ?count }])
            )
            .find_map(|count| count.try_from_inline::<u64>().ok())
            .unwrap_or(0);
            Ok(Some((started, continued, from)))
        })
    }

    /// Whether the run's own part of its conversation ([`conversation_of`]),
    /// from byte `from` on, shows its context over: summarised, or reported
    /// full. None found, or several, is not over.
    fn context_over(
        &self,
        home: &Path,
        continued: Option<&str>,
        started: Epoch,
        from: u64,
    ) -> bool {
        let Some(conversation) = conversation_of(home, continued, started) else {
            return false;
        };
        matches!(
            super::agy::read_context_fill(home, Some(&conversation), from),
            Ok(Some(fill)) if fill.over()
        )
    }

    /// The run's inbox state under its lock, changed by `change` and written
    /// back.
    fn with_inbox_state<T>(
        &self,
        name: &str,
        run: Id,
        change: impl FnOnce(&mut InboxState) -> T,
    ) -> Result<T> {
        let path = self.launch.file(name, "inbox.json");
        std::fs::create_dir_all(&self.launch.state_dir)
            .with_context(|| format!("create {}", self.launch.state_dir.display()))?;
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .with_context(|| format!("open the inbox state {}", path.display()))?;
        file.lock()
            .with_context(|| format!("lock {}", path.display()))?;
        let mut text = String::new();
        std::io::Read::read_to_string(&mut file, &mut text)
            .with_context(|| format!("read {}", path.display()))?;
        let mut state = InboxState::parse(&text).unwrap_or_default();
        if state.run != Some(run) {
            state = InboxState {
                run: Some(run),
                ..Default::default()
            };
        }
        let value = change(&mut state);
        use std::io::{Seek as _, Write as _};
        file.set_len(0)?;
        file.seek(std::io::SeekFrom::Start(0))?;
        file.write_all(state.render().as_bytes())
            .with_context(|| format!("write {}", path.display()))?;
        Ok(value)
    }

    /// Oldest timestamp an unread message must have to be delivered on `run`'s
    /// first feeder read instead of treated as historical backlog:
    /// - When `run` follows a `previous_life` with a recorded `finished_at`,
    ///   the earliest such end time clamped to `started` (messages from the
    ///   rollover gap `[prev_end, started]` still arrive live, clock skew
    ///   cannot hide messages arriving at or after `started`, and earlier
    ///   unacknowledged backlog is already surfaced in `previous_context_text`
    ///   without flooding the feeder).
    /// - Otherwise, the earliest recorded `started_at` across all runs of `run`'s
    ///   persona (for a resident's first life, `started` itself), so pre-life
    ///   unread messages from weeks or months earlier never flood a fresh resident.
    fn unread_cutoff(&self, run: Id, started: Epoch) -> Result<Epoch> {
        self.observe(|facts, _| {
            let prev_end = find!(
                at: IntervalValue,
                pattern!(facts, [
                    { run @ attrs::previous_life: _?prev },
                    { _?prev @ metadata::finished_at: ?at }
                ])
            )
            .filter_map(|at| at.try_from_inline::<(Epoch, Epoch)>().ok())
            .map(|(from, _)| from)
            .min();
            if let Some(prev_end) = prev_end {
                return Ok(prev_end.min(started));
            }
            let first_started = find!(
                at: IntervalValue,
                pattern!(facts, [
                    { run @ attrs::persona: _?persona },
                    { _?other @
                        metadata::tag: KIND_RUN,
                        attrs::persona: _?persona,
                        metadata::started_at: ?at
                    }
                ])
            )
            .filter_map(|at| at.try_from_inline::<(Epoch, Epoch)>().ok())
            .map(|(from, _)| from)
            .min()
            .map_or(started, |earliest| earliest.min(started));
            Ok(first_started)
        })
    }

    /// The items not yet delivered to `name` in `run`, not recorded as
    /// delivered yet ([`Self::delivered`] does that once they are sent).
    /// The run's first feeder read records what is the context's past as
    /// delivered: non-message news not after `started`, and unread messages
    /// strictly older than `unread_cutoff` (the previous life's end, or the
    /// resident's first life's start). Undated unread messages stay deliverable.
    /// A feeder started again in the same run does not take a past again.
    fn undelivered(
        &self,
        name: &str,
        run: Id,
        started: Epoch,
        unread_cutoff: Epoch,
        items: Vec<NewsItem>,
    ) -> Result<Vec<NewsItem>> {
        self.with_inbox_state(name, run, |state| {
            let first = !state.fed;
            state.fed = true;
            let mut new = Vec::new();
            for item in items {
                if state.shown.contains(&item.id) {
                    continue;
                }
                let past = if item.unread_message {
                    item.at.is_some_and(|at| at < unread_cutoff)
                } else {
                    item.at.is_none_or(|at| at < started)
                };
                if first && past {
                    state.shown.push(item.id);
                    continue;
                }
                new.push(item);
            }
            new
        })
    }

    /// Record `ids` as delivered to `name` in `run`.
    fn delivered(&self, name: &str, run: Id, ids: &[Id]) -> Result<()> {
        self.with_inbox_state(name, run, |state| {
            for id in ids {
                if !state.shown.contains(id) {
                    state.shown.push(*id);
                }
            }
        })
    }

    fn post(&self, request: &InboxRequest) -> Result<InboxAnswer> {
        let path = self.launch.file(&request.name, "inbox.json");
        std::fs::create_dir_all(&self.launch.state_dir)
            .with_context(|| format!("create {}", self.launch.state_dir.display()))?;
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .with_context(|| format!("open the inbox state {}", path.display()))?;
        // Never unlinked, so every hook of the run locks the same inode.
        file.lock()
            .with_context(|| format!("lock {}", path.display()))?;
        let mut text = String::new();
        std::io::Read::read_to_string(&mut file, &mut text)
            .with_context(|| format!("read {}", path.display()))?;
        let mut warning = None;
        let mut state = if text.trim().is_empty() {
            InboxState::default()
        } else {
            InboxState::parse(&text).unwrap_or_else(|error| {
                warning = Some(format!(
                    "{} was unreadable ({error:#}); starting this run's inbox state afresh",
                    path.display()
                ));
                InboxState::default()
            })
        };
        if state.run != Some(request.run) {
            // An earlier run of the same name: nothing it showed was shown here.
            state = InboxState {
                run: Some(request.run),
                ..Default::default()
            };
        }
        if let Some(checked) = state.checked_at {
            if checked <= request.now && request.now - checked < INBOX_POST_INTERVAL_SECS {
                return Ok(InboxAnswer {
                    output: None,
                    warning,
                });
            }
        }
        // Stamped before reading, so a failing read is throttled too and
        // never costs every tool call a pile open.
        state.checked_at = Some(request.now);
        let write = |file: &mut std::fs::File, state: &InboxState| -> Result<()> {
            use std::io::{Seek as _, Write as _};
            file.set_len(0)?;
            file.seek(std::io::SeekFrom::Start(0))?;
            file.write_all(state.render().as_bytes())?;
            Ok(())
        };
        write(&mut file, &state).with_context(|| format!("write {}", path.display()))?;
        let unread = self.unread(&request.name)?;
        let mut push_warning = |msg: String| match &mut warning {
            Some(existing) => {
                existing.push_str("; ");
                existing.push_str(&msg);
            }
            None => warning = Some(msg),
        };
        if !unread.notes.is_empty() {
            push_warning(format!(
                "zooid inbox: partial read: {}",
                unread.notes.join("; ")
            ));
        }
        if unread.truncated {
            push_warning(format!(
                "zooid inbox: more than {} unread message(s); older unacknowledged messages \
                 beyond the newest {} were not checked",
                unread.entries.len(),
                unread.entries.len()
            ));
        }
        let window = unread.entries.len();
        let new: Vec<_> = unread
            .entries
            .into_iter()
            .filter(|entry| !state.shown.contains(&entry.id))
            .collect();
        if new.is_empty() {
            let output = if unread.truncated || !unread.notes.is_empty() {
                let mut notice = String::new();
                if unread.truncated {
                    if unread.notes.is_empty() {
                        let _ = write!(
                            notice,
                            "At least {} unread message(s) for {} remain in total; the newest \
                             {window} were already shown and at least one older message lies \
                             outside this page — check `message_list` (reader {}, unread true, \
                             limit 0 or a larger limit).",
                            window.saturating_add(1),
                            request.name,
                            request.name
                        );
                    } else {
                        let _ = write!(
                            notice,
                            "In the available records, at least {} unread message(s) for {} \
                             remain in total; the newest {window} were already shown and at least \
                             one older message lies outside this page — check `message_list` \
                             (reader {}, unread true, limit 0 or a larger limit).",
                            window.saturating_add(1),
                            request.name,
                            request.name
                        );
                    }
                }
                if !unread.notes.is_empty() {
                    if !notice.is_empty() {
                        notice.push('\n');
                    }
                    let _ = write!(
                        notice,
                        "Your inbox read ({}) was partial ({}); no new resident messages were \
                         shown, and unread message(s) may sit in the missing foundation(s).",
                        request.name,
                        unread.notes.join("; ")
                    );
                }
                Some(serde_json::json!({
                    "hookSpecificOutput": {
                        "hookEventName": "PostToolUse",
                        "additionalContext": notice,
                    }
                }))
            } else {
                None
            };
            return Ok(InboxAnswer { output, warning });
        }
        state.shown.extend(new.iter().map(|entry| entry.id));
        write(&mut file, &state).with_context(|| format!("write {}", path.display()))?;
        Ok(InboxAnswer {
            output: Some(serde_json::json!({
                "hookSpecificOutput": {
                    "hookEventName": "PostToolUse",
                    "additionalContext": post_context(
                        &request.name,
                        &new,
                        unread.truncated,
                        window,
                        &unread.notes,
                    ),
                }
            })),
            warning,
        })
    }

    fn observe<T>(
        &self,
        read: impl FnOnce(&FactArchive, &AcquiringReader<FacultySnapshot>) -> Result<T>,
    ) -> Result<T> {
        observe_scope(
            &self.storage,
            DEFAULT_SCOPE_ID,
            "Spawn",
            |facts, reader, _| read(facts, reader),
        )
    }

    /// Where the zooid `name`'s archived history ends, for a local run that
    /// continues it: read from the archive collection's own facts
    /// ([`super::continuation::zooid_tail`]). `None` when no context names
    /// it; an archive that cannot say refuses.
    /// Which context a local launch of `name` starts or continues
    /// ([`LocalContext`]). Where the zooid's history ends is read from the
    /// archive; a lookup that refuses fails the launch rather than starting
    /// the zooid fresh.
    fn local_context(&self, name: &str, previous_context: Option<Id>) -> Result<LocalContext> {
        let tail = self.continuation(name)?;
        if let Some(after) = previous_context {
            return Ok(LocalContext {
                starts_after: Some(after),
                resumes: None,
                predecessor_end: tail,
                next_context: true,
            });
        }
        let Some(tail) = tail else {
            return Ok(LocalContext::default());
        };
        // The run that started the context this one relaunches: the newest
        // run, back past the runs that resumed it.
        let view = self.show(name)?;
        let start = view.runs.iter().rev().find(|run| run.resumes.is_empty());
        let after = start.and_then(|run| run.previous_context.first().copied());
        let end = start.and_then(|run| run.predecessor_end.first().copied());
        Ok(match after {
            Some(after) if end == Some(tail) => LocalContext {
                starts_after: Some(after),
                resumes: None,
                predecessor_end: Some(tail),
                next_context: true,
            },
            Some(_) => LocalContext {
                resumes: Some(tail),
                next_context: true,
                ..LocalContext::default()
            },
            None => LocalContext {
                resumes: Some(tail),
                ..LocalContext::default()
            },
        })
    }

    /// What a next context of `name` is told about the context that ended with
    /// run `previous` ([`super::PreviousContext`]). `tail` is where a native
    /// predecessor's history ended when this context began.
    fn previous_context(
        &self,
        name: &str,
        previous: Id,
        tail: Option<Id>,
        provider_switch: Option<super::ProviderSwitch>,
    ) -> Result<super::PreviousContext> {
        let view = self.show(name)?;
        let run = view.runs.iter().find(|context| context.id == previous);
        let local =
            run.is_some_and(|context| context.provider.iter().any(|p| p == Provider::Local.name()));
        let locators = match run {
            Some(_) if local => vec![format!("zooid/{name}")],
            Some(context) => context.source_locator.clone(),
            None => Vec::new(),
        };
        let tail = tail.filter(|_| local);
        let lived = context_span(&view, previous);
        let journal = match (run, lived) {
            (None, _) => super::JournalStop::Unknown(format!("run {previous:x} is not here")),
            (Some(_), None) => super::JournalStop::Unknown(
                "the run records no start, so its context has no range".to_owned(),
            ),
            (Some(context), Some(lived)) => match context.persona.as_slice() {
                [persona] => self
                    .journal_stop(*persona, lived, &locators, tail)
                    .unwrap_or_else(|error| super::JournalStop::Unknown(format!("{error:#}"))),
                personas => super::JournalStop::Unknown(format!(
                    "the run records {} personas",
                    personas.len()
                )),
            },
        };
        let waiting = match self.unread(name) {
            Ok(mut unread) => {
                // The list is newest first; told oldest first.
                unread.entries.reverse();
                super::Waiting::Messages {
                    messages: unread
                        .entries
                        .iter()
                        .map(|message| {
                            let text = match &message.body {
                                crate::message::MessageText::Text(text) => text.as_str(),
                                _ => "(no text here)",
                            };
                            super::WaitingMessage::new(message.id, &message.from_label, text)
                        })
                        .collect(),
                    truncated: unread.truncated,
                    notes: unread.notes,
                }
            }
            Err(error) => super::Waiting::Unknown(format!("{error:#}")),
        };
        Ok(super::PreviousContext {
            name: name.to_owned(),
            run: previous,
            locators,
            tail,
            lived,
            journal,
            // Told only when that is why it ended: a stopped run that had
            // already reached its limit, or ended on a provider error, is
            // told that instead.
            host_stopped: provider_switch.is_none()
                && run.is_some_and(|context| {
                    context.parent_stopped
                        && !(ended_clean(context, local) && reached_its_limit(context).is_ok())
                }),
            waiting,
            provider_switch,
        })
    }

    /// The newest memory `persona` wrote whose range lies in `lived`, and the
    /// first node of the context's conversation after it: read by query, where
    /// the section is composed. The conversation is the first of `locators`
    /// the archive holds, or a native context's history back from `tail`.
    fn journal_stop(
        &self,
        persona: Id,
        lived: (i128, i128),
        locators: &[String],
        tail: Option<Id>,
    ) -> Result<super::JournalStop> {
        use crate::schemas::archive::archive as authored;
        use crate::schemas::memory::ctx;
        let newest = observe_scope(
            &self.storage,
            crate::schemas::memory::DEFAULT_SCOPE_ID,
            "Memory",
            |facts, _, _| {
                Ok(find!(
                    (chunk: Id, start: (i128, i128), end: (i128, i128)),
                    pattern!(facts, [{ ?chunk @
                        ctx::start_at: ?start,
                        ctx::end_at: ?end,
                        authored::author: persona,
                    }])
                )
                .filter(|(_, (from, _), (_, to))| *from >= lived.0 && *to <= lived.1)
                .map(|(chunk, (from, _), (_, to))| (to, from, chunk))
                .max())
            },
        )
        .context("read the predecessor's memories")?;
        let Some((to, from, memory)) = newest else {
            return Ok(super::JournalStop::None);
        };
        let nodes = observe_scope(
            &self.storage,
            crate::schemas::blockdag::DEFAULT_SCOPE_ID,
            "Archive",
            |facts, _, _| {
                if let Some(tail) = tail {
                    return crate::archive::timed_ancestry(facts, tail);
                }
                for locator in locators {
                    if let Some(nodes) = crate::archive::timed_conversation(facts, locator)? {
                        return Ok(nodes);
                    }
                }
                Ok(Vec::new())
            },
        )
        .context("read the predecessor's conversation")?;
        let next = nodes.into_iter().find_map(|(node, at)| {
            at.filter(|(lower, _)| *lower > to)
                .map(|(lower, _)| (node, Some(lower)))
        });
        Ok(super::JournalStop::Memory {
            memory,
            range: (from, to),
            next,
        })
    }

    /// Where the zooid `name`'s archived history ends, past the ends its
    /// next contexts began after ([`super::continuation::zooid_tail_past`]):
    /// a next context's own, fresh history is its continuation, never a tail
    /// competing with its predecessor's.
    pub fn continuation(&self, name: &str) -> Result<Option<Id>> {
        let ended = self.observe(|facts, _| {
            let name_handle = super::text_handle(name.trim());
            let spawns: Vec<Id> = find!(
                spawn: Id,
                pattern!(facts, [{ ?spawn @ metadata::tag: KIND_SPAWN, attrs::name: name_handle }])
            )
            .collect();
            Ok(spawns
                .into_iter()
                .flat_map(|spawn| predecessor_ends(facts, spawn))
                .collect::<Vec<_>>())
        })?;
        observe_scope(
            &self.storage,
            crate::schemas::blockdag::DEFAULT_SCOPE_ID,
            "Archive",
            |facts, _, _| super::continuation::zooid_tail_past(facts, name, &ended),
        )
        .with_context(|| format!("find where zooid {name}'s archived history ends"))
    }

    /// Refuse a launch whose unit script would carry `key` when that key is
    /// not admitted to write the Spawn and Message collections settlement
    /// records into: the same check every write of theirs makes, made before
    /// any persona, lock, script or unit exists rather than hours later.
    fn require_settlement_signer(&self, key: &Path) -> Result<()> {
        let node = crate::storage::NodeKey::load(self.storage.path(), Some(key))?;
        let named = match &node {
            crate::storage::NodeKey::Legacy(signer) => {
                hex::encode_upper(signer.verifying_key().to_bytes())
            }
            crate::storage::NodeKey::Keyed(keyed) => hex::encode_upper(keyed.handle().raw),
        };
        let id = node.id();
        self.storage
            .with_authored(|owner, runtime| {
                // Check the script's resolved key, even if the storage path
                // has changed since the script's key was selected.
                let mut writer = crate::storage::Authored::new(owner.store(), &node);
                for (scope, label) in [
                    (DEFAULT_SCOPE_ID, "Spawn"),
                    (crate::schemas::message::DEFAULT_SCOPE_ID, "Message"),
                ] {
                    self.storage
                        .open_collection_write_as(writer.store(), scope, &id, runtime)
                        .and_then(|root| writer.preflight_write(root, runtime))
                        .with_context(|| format!("check WRITE on the {label} collection"))?;
                }
                Ok(())
            })
            .with_context(|| {
                format!(
                    "the unit script would sign with {} (key {named}), so the zooid's \
                     settlement could not record its run. Nothing was started; set \
                     TRIBLESPACE_KEY to a key admitted to write Spawn and Message",
                    key.display(),
                )
            })
    }

    /// Owning-caller strict Spawn observation for write-side lifecycle paths
    /// (`settle`, `start_next_context`, `next_context`): runs a pure read
    /// first, and if a freshly committed or synced foundation in a shared
    /// collection has not been indexed yet, performs one bounded durable
    /// `prepare_fact_indexes` pass on `Spawn` before retrying the strict read
    /// once. Ordinary reads (`show`, `list`, `observe`) stay completely free
    /// of maintenance.
    fn observe_after_write<T>(
        &self,
        mut read: impl FnMut(&FactArchive, &AcquiringReader<FacultySnapshot>) -> Result<T>,
    ) -> Result<T> {
        const SETTLE_PREPARE_SOURCE_BYTES: u64 = 16 * 1024 * 1024;
        match self.observe(|facts, reader| read(facts, reader)) {
            Ok(value) => Ok(value),
            Err(error)
                if error
                    .chain()
                    .any(|cause| cause.is::<crate::storage::IncompleteAttachedRead>()) =>
            {
                self.storage.with_authored(|writer, runtime| {
                    let node = writer.key().id();
                    let source = self.storage.open_collection_read_as(
                        writer.store(),
                        DEFAULT_SCOPE_ID,
                        &node,
                        runtime,
                    )?;
                    let _ = writer.prepare_fact_indexes(
                        source,
                        triblespace::core::budget::Budget::SourceBytes(SETTLE_PREPARE_SOURCE_BYTES),
                    )?;
                    triblespace::core::repo::StorageFlush::flush(writer.store())?;
                    Ok(())
                })?;
                self.observe(|facts, reader| read(facts, reader))
            }
            Err(error) => Err(error),
        }
    }

    fn show_after_write(&self, name: &str) -> Result<SpawnView> {
        self.observe_after_write(|facts, reader| show_in(facts, reader, name))
    }

    /// Spawn writes through the keyed writer: as the node, legacy or keyed,
    /// never with a key of its own.
    pub(super) fn publish(&self, fragment: Fragment) -> Result<()> {
        self.storage.with_authored(|authored, runtime| {
            let node = authored.key().id();
            let collection = self.storage.open_collection_write_as(
                authored.store(),
                DEFAULT_SCOPE_ID,
                &node,
                runtime,
            )?;
            // A legacy node keeps its command-level WRITE check; a keyed
            // node's WRITE is decided in `commit` itself.
            if let crate::storage::NodeKey::Legacy(signer) = authored.key() {
                crate::collection_names::require_command_write_admission_acquiring(
                    authored.store(),
                    collection,
                    signer,
                    "Spawn",
                    "zooid list",
                    runtime,
                )?;
            }
            authored
                .commit(collection, fragment)
                .context("commit Spawn fragment")?;
            authored
                .ensure_downstream(collection)
                .context("Spawn facts were committed, but ensuring their derived views failed")?;
            Ok(())
        })
    }
}

/// Read one scope's facts in `storage`, with the source collection they are
/// read from.
pub(super) fn observe_scope<T>(
    storage: &Storage,
    scope: Id,
    label: &str,
    read: impl FnOnce(&FactArchive, &AcquiringReader<FacultySnapshot>, CollectionHandle) -> Result<T>,
) -> Result<T> {
    storage.with_authored(|authored, runtime| {
        let node = authored.key().id();
        let source = storage.open_collection_read_as(authored.store(), scope, &node, runtime)?;
        let (snapshot, facts) = scope_facts(authored, runtime, source, label)?;
        read(&facts, &snapshot, source.handle())
    })
}

pub(super) fn observe_scope_watched<T>(
    storage: &Storage,
    scope: Id,
    label: &str,
    read: impl FnOnce(
        &FactArchive,
        &AcquiringReader<
            triblespace::core::collection::observed_store::ObservedStore<FacultySnapshot>,
        >,
        CollectionHandle,
    ) -> Result<T>,
) -> Result<(
    T,
    FacultySnapshot,
    crate::storage::Host,
    triblespace::core::repo::StoreDependencies,
)> {
    use triblespace::core::collection::observed_store::ObservedStore;
    storage.with_authored(|authored, runtime| {
        let node = authored.key().id();
        let host = node.host();
        let source = storage.open_collection_read_as(authored.store(), scope, &node, runtime)?;
        let sampled = authored.store().snapshot()?;
        let observed = ObservedStore::new(sampled.clone());
        let reader = AcquiringReader::new(observed.clone(), Arc::clone(runtime));
        let facts = crate::storage::stored_canonical_facts_complete(&reader, source)
            .with_context(|| format!("read {label} Rank9 collection"))?;
        let value = read(&facts, &reader, source.handle())?;
        Ok((value, sampled, host, observed.dependencies()))
    })
}

pub(super) fn scope_facts(
    writer: &mut crate::storage::Authored<'_>,
    runtime: &Arc<tokio::runtime::Runtime>,
    source: triblespace::core::collection::Collection<blobencodings::SimpleArchive>,
    label: &str,
) -> Result<(AcquiringReader<FacultySnapshot>, FactArchive)> {
    let snapshot = AcquiringReader::new(writer.store().snapshot()?, Arc::clone(runtime));
    let facts = crate::storage::stored_canonical_facts_complete(&snapshot, source)
        .with_context(|| format!("read {label} Rank9 collection"))?;
    Ok((snapshot, facts))
}

/// [`observe_scope`] over what is here, for a view a person
/// reads: the answer, and a note for each foundation the read could not
/// load. Not finding something while one is away refuses with the note.
/// Decisions -- placing or continuing a zooid, declaring over the heads it
/// saw, settling a run -- keep [`observe_scope`]: absence there could start
/// a context twice or past the end of its history.
pub(super) fn observe_scope_read<T>(
    storage: &Storage,
    scope: Id,
    label: &str,
    read: impl FnOnce(&FactArchive, &AcquiringReader<FacultySnapshot>, CollectionHandle) -> Result<T>,
) -> Result<crate::storage::Noted<T>> {
    observe_scope_partial(storage, scope, label, |facts, reader, source, unread| {
        let notes: Vec<String> = crate::storage::unread_foundations_note(label, unread)
            .into_iter()
            .collect();
        let value = read(facts, reader, source)
            .map_err(|error| crate::storage::with_unread_notes(error, &notes))?;
        Ok(crate::storage::Noted { value, notes })
    })
}

/// One scope's facts as its stored index has them now, with the source
/// foundations that index does not reach yet. Nothing is maintained; with
/// no index stored, every admitted foundation is unread. What the caller may
/// conclude from what it does not find is its own to decide.
pub(super) fn observe_scope_partial<T>(
    storage: &Storage,
    scope: Id,
    label: &str,
    read: impl FnOnce(
        &FactArchive,
        &AcquiringReader<FacultySnapshot>,
        CollectionHandle,
        &triblespace::core::collection::Support<blobencodings::SimpleArchive>,
    ) -> Result<T>,
) -> Result<T> {
    storage.with_authored(|authored, runtime| {
        let node = authored.key().id();
        let source = storage.open_collection_read_as(authored.store(), scope, &node, runtime)?;
        let snapshot = AcquiringReader::new(authored.store().snapshot()?, Arc::clone(runtime));
        let (facts, unread) = match crate::storage::stored_canonical_facts(&snapshot, source)
            .with_context(|| format!("read {label} Rank9 collection"))?
        {
            Some(attached) => (
                attached
                    .view::<FactArchive>()
                    .with_context(|| format!("read {label} Rank9 collection"))?,
                attached.residual().clone(),
            ),
            None => (
                crate::storage::empty_facts()?,
                source
                    .admitted(&snapshot)
                    .with_context(|| format!("resolve {label} admitted foundations"))?,
            ),
        };
        read(&facts, &snapshot, source.handle(), &unread)
    })
}

/// A caught panic's message, as `panic!` gave it.
fn panic_text(panic: &(dyn std::any::Any + Send)) -> &str {
    panic
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| panic.downcast_ref::<&str>().copied())
        .unwrap_or("non-text panic payload")
}

pub(super) fn read_text<R: BlobStoreGet + ?Sized>(
    reader: &R,
    handle: TextHandle,
) -> Option<String> {
    reader
        .get::<View<str>, _>(handle)
        .ok()
        .map(|text| text.to_string())
}

/// Every spawn in these facts, by name. [`Spawn::list`] over facts a caller
/// already holds, such as the viewer's routed Spawn collection.
pub(super) fn spawns_in<R: BlobStoreGet + ?Sized>(
    facts: &FactArchive,
    reader: &R,
) -> Result<Vec<SpawnView>> {
    let mut spawns = find!(
        (spawn: Id, brief: TextHandle),
        pattern!(facts, [{ ?spawn @ metadata::tag: KIND_SPAWN, attrs::brief: ?brief }])
    )
    .map(|(spawn, brief)| spawn_view(facts, reader, spawn, brief))
    .collect::<Result<Vec<_>>>()?;
    spawns.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
    Ok(spawns)
}

pub(super) fn spawn_view<R: BlobStoreGet + ?Sized>(
    facts: &FactArchive,
    reader: &R,
    spawn: Id,
    brief: TextHandle,
) -> Result<SpawnView> {
    let mut runs = find!(
        (run: Id, started: IntervalValue),
        pattern!(facts, [{ ?run @
            metadata::tag: KIND_RUN,
            attrs::of: spawn,
            metadata::started_at: ?started,
        }])
    )
    .collect::<Vec<_>>();
    // Oldest first; an undecodable time sorts first rather than hiding a run.
    runs.sort_by_key(|(run, started)| {
        let start = started
            .try_from_inline::<(Epoch, Epoch)>()
            .map(|(start, _)| start.to_tai_duration().total_nanoseconds())
            .unwrap_or(i128::MIN);
        (start, *run)
    });
    let runs = runs
        .into_iter()
        .map(|(run, started)| run_view(facts, reader, run, started))
        .collect();
    let names = shown_names(facts, reader, spawn);
    Ok(SpawnView {
        id: spawn,
        name: if names.is_empty() {
            super::name_for(brief)
        } else {
            names.join(" | ")
        },
        names,
        origin_colony: find!(id: Id, pattern!(facts, [{ spawn @ attrs::origin_colony: ?id }]))
            .collect(),
        brief,
        brief_text: read_text(reader, brief),
        goal: find!(id: Id, pattern!(facts, [{ spawn @ attrs::goal: ?id }])).collect(),
        goal_revision: find!(id: Id, pattern!(facts, [{ spawn @ attrs::goal_revision: ?id }]))
            .collect(),
        declared: super::declaration::declared_view(facts, reader, spawn),
        briefed: super::rebrief::briefed_view(facts, reader, spawn, brief),
        runs,
        occurrences: super::occurrence::occurrences_of(facts, reader, spawn),
        requests: requests_of(facts, reader, spawn),
    })
}

/// Every past request for a zooid, oldest first.
fn requests_of<R: BlobStoreGet + ?Sized>(
    facts: &FactArchive,
    reader: &R,
    zooid: Id,
) -> Vec<RequestView> {
    let mut requests: Vec<RequestView> = find!(
        request: Id,
        pattern!(facts, [{ ?request @ metadata::tag: KIND_REQUEST, attrs::zooid: zooid }])
    )
    .map(|request| request_view(facts, reader, request))
    .collect();
    requests.sort_by_key(|view| (earliest(&view.requested_at), view.id));
    requests
}

/// The context that ended with run `run`, TAI nanoseconds: from the start of
/// the run that began it (the newest at or before `run` that resumed
/// nothing) to `run`'s latest end, or now while it has none.
pub fn context_span(view: &SpawnView, run: Id) -> Option<(i128, i128)> {
    let at = view.runs.iter().position(|context| context.id == run)?;
    let began = view.runs[..=at]
        .iter()
        .rev()
        .find(|context| context.resumes.is_empty())?;
    let ns = |at: &IntervalValue| -> Option<(i128, i128)> {
        let (from, to) = at.try_from_inline::<(Epoch, Epoch)>().ok()?;
        Some((
            from.to_tai_duration().total_nanoseconds(),
            to.to_tai_duration().total_nanoseconds(),
        ))
    };
    let from = ns(began.started.as_ref()?)?.0;
    let to = match view.runs[at]
        .finished
        .iter()
        .filter_map(ns)
        .map(|(_, to)| to)
        .max()
    {
        Some(to) => to,
        None => crate::clock::tai_nanoseconds_now().ok()?,
    };
    Some((from, to))
}

/// The cover a next context asks for: what its predecessor asked for. The
/// same share, but an explicit window belongs to the provider that used
/// it. A switch looks up the new provider's capacity, just as a run without
/// an explicit window does.
pub(super) fn inherited_cover(context: &RunView, provider: Provider) -> Result<CoverWish> {
    let percent = match context.cover_percent.as_slice() {
        [] => return Ok(CoverWish::default()),
        [percent] => *percent,
        several => bail!(
            "run {:x} records {} cover percents",
            context.id,
            several.len()
        ),
    };
    let named = context.provider == [provider.name()]
        && context
            .window_source
            .iter()
            .any(|source| source == "--window");
    let window = match (named, context.window.as_slice()) {
        (false, _) => None,
        (true, [window]) => Some(*window),
        (true, windows) => bail!("run {:x} records {} windows", context.id, windows.len()),
    };
    Ok(CoverWish {
        percent: Some(percent),
        window,
    })
}

/// Where the predecessors of `spawn`'s next contexts had ended when each began
/// ([`attrs::predecessor_end`]), oldest run first: what
/// [`super::continuation::zooid_tail_past`] reads as behind.
pub(super) fn predecessor_ends(facts: &FactArchive, spawn: Id) -> Vec<Id> {
    let mut runs: Vec<(i128, Id, Id)> = find!(
        (run: Id, started: IntervalValue, end: Id),
        pattern!(facts, [{ ?run @
            metadata::tag: KIND_RUN,
            attrs::of: spawn,
            metadata::started_at: ?started,
            attrs::predecessor_end: ?end,
        }])
    )
    .map(|(run, started, end)| (earliest(&[started]), run, end))
    .collect();
    runs.sort();
    runs.into_iter().map(|(_, _, end)| end).collect()
}

/// The earliest start of these times; an undecodable one sorts first.
pub(super) fn earliest(times: &[IntervalValue]) -> i128 {
    times
        .iter()
        .map(|at| {
            at.try_from_inline::<(Epoch, Epoch)>()
                .map(|(start, _)| start.to_tai_duration().total_nanoseconds())
                .unwrap_or(i128::MIN)
        })
        .min()
        .unwrap_or(i128::MIN)
}

fn run_view<R: BlobStoreGet + ?Sized>(
    facts: &FactArchive,
    reader: &R,
    run: Id,
    started: IntervalValue,
) -> RunView {
    let texts = |handles: Vec<TextHandle>| -> Vec<String> {
        handles
            .into_iter()
            .map(|handle| read_text(reader, handle).unwrap_or_else(|| super::handle_text(handle)))
            .collect()
    };
    let report: Vec<TextHandle> = find!(
        handle: TextHandle,
        pattern!(facts, [{ run @ attrs::report: ?handle }])
    )
    .collect();
    RunView {
        id: run,
        started: Some(started),
        brief: find!(handle: TextHandle, pattern!(facts, [{ run @ attrs::brief: ?handle }]))
            .collect(),
        finished: find!(
            at: IntervalValue,
            pattern!(facts, [{ run @ metadata::finished_at: ?at }])
        )
        .collect(),
        exit_code: find!(
            code: Inline<inlineencodings::U256BE>,
            pattern!(facts, [{ run @ attrs::exit_code: ?code }])
        )
        .filter_map(|code| code.try_from_inline::<u64>().ok())
        .collect(),
        result: texts(
            find!(handle: TextHandle, pattern!(facts, [{ run @ attrs::result: ?handle }]))
                .collect(),
        ),
        signal: texts(
            find!(handle: TextHandle, pattern!(facts, [{ run @ attrs::signal: ?handle }]))
                .collect(),
        ),
        unit: texts(
            find!(handle: TextHandle, pattern!(facts, [{ run @ attrs::unit: ?handle }])).collect(),
        ),
        workdir: texts(
            find!(handle: TextHandle, pattern!(facts, [{ run @ attrs::workdir: ?handle }]))
                .collect(),
        ),
        effort: texts(
            find!(handle: TextHandle, pattern!(facts, [{ run @ attrs::effort: ?handle }]))
                .collect(),
        ),
        persona: find!(id: Id, pattern!(facts, [{ run @ attrs::persona: ?id }])).collect(),
        spawner: find!(id: Id, pattern!(facts, [{ run @ archive_attrs::author: ?id }])).collect(),
        prompt: find!(handle: TextHandle, pattern!(facts, [{ run @ attrs::prompt: ?handle }]))
            .collect(),
        wake: find!(handle: TextHandle, pattern!(facts, [{ run @ attrs::wake: ?handle }]))
            .collect(),
        report_text: report.first().and_then(|handle| read_text(reader, *handle)),
        report,
        provider: texts(
            find!(handle: TextHandle, pattern!(facts, [{ run @ attrs::provider: ?handle }]))
                .collect(),
        ),
        provider_reason: texts(
            find!(
                handle: TextHandle,
                pattern!(facts, [{ run @ attrs::provider_reason: ?handle }])
            )
            .collect(),
        ),
        account: texts(
            find!(handle: TextHandle, pattern!(facts, [{ run @ quota_attrs::account: ?handle }]))
                .collect(),
        ),
        untinted: texts(
            find!(handle: TextHandle, pattern!(facts, [{ run @ attrs::untinted: ?handle }]))
                .collect(),
        ),
        lexical_fallback: texts(
            find!(handle: TextHandle, pattern!(facts, [{ run @ attrs::lexical_fallback: ?handle }])).collect(),
        ),
        launched_by: texts(
            find!(handle: TextHandle, pattern!(facts, [{ run @ attrs::launched_by: ?handle }]))
                .collect(),
        ),
        resumes: find!(node: Id, pattern!(facts, [{ run @ attrs::resumes: ?node }])).collect(),
        realises: find!(id: Id, pattern!(facts, [{ run @ attrs::realises: ?id }])).collect(),
        occurrence: find!(id: Id, pattern!(facts, [{ run @ attrs::occurrence: ?id }])).collect(),
        previous_context: find!(id: Id, pattern!(facts, [{ run @ attrs::previous_life: ?id }]))
            .collect(),
        predecessor_end: find!(node: Id, pattern!(facts, [{ run @ attrs::predecessor_end: ?node }]))
            .collect(),
        model: texts(
            find!(handle: TextHandle, pattern!(facts, [{ run @ attrs::model: ?handle }])).collect(),
        ),
        model_unset: texts(
            find!(
                handle: TextHandle,
                pattern!(facts, [{ run @ attrs::model_unset: ?handle }])
            )
            .collect(),
        ),
        message: find!(id: Id, pattern!(facts, [{ run @ attrs::message: ?id }])).collect(),
        settle_failure: texts(
            find!(
                handle: TextHandle,
                pattern!(facts, [{ run @ attrs::settle_failure: ?handle }])
            )
            .collect(),
        ),
        goal_note: find!(id: Id, pattern!(facts, [{ run @ attrs::goal_note: ?id }])).collect(),
        request: find!(id: Id, pattern!(facts, [{ run @ attrs::request: ?id }])).collect(),
        input_tokens: counts(
            find!(
                count: Inline<inlineencodings::U256BE>,
                pattern!(facts, [{ run @ imagine_attrs::input_tokens: ?count }])
            )
            .collect(),
        ),
        cached_input_tokens: counts(
            find!(
                count: Inline<inlineencodings::U256BE>,
                pattern!(facts, [{ run @ attrs::cached_input_tokens: ?count }])
            )
            .collect(),
        ),
        output_tokens: counts(
            find!(
                count: Inline<inlineencodings::U256BE>,
                pattern!(facts, [{ run @ imagine_attrs::output_tokens: ?count }])
            )
            .collect(),
        ),
        cost_usd: find!(cost: f64, pattern!(facts, [{ run @ attrs::cost_usd: ?cost }])).collect(),
        cover_sizing: texts(
            find!(handle: TextHandle, pattern!(facts, [{ run @ attrs::cover_sizing: ?handle }]))
                .collect(),
        ),
        cover_percent: find!(
            percent: f64,
            pattern!(facts, [{ run @ attrs::cover_percent: ?percent }])
        )
        .collect(),
        window: counts(
            find!(
                count: Inline<inlineencodings::U256BE>,
                pattern!(facts, [{ run @ attrs::window: ?count }])
            )
            .collect(),
        ),
        window_source: texts(
            find!(handle: TextHandle, pattern!(facts, [{ run @ attrs::window_source: ?handle }]))
                .collect(),
        ),
        context_window: counts(
            find!(
                count: Inline<inlineencodings::U256BE>,
                pattern!(facts, [{ run @ attrs::context_window: ?count }])
            )
            .collect(),
        ),
        first_call_input_tokens: counts(
            find!(
                count: Inline<inlineencodings::U256BE>,
                pattern!(facts, [{ run @ attrs::first_call_input_tokens: ?count }])
            )
            .collect(),
        ),
        source_locator: texts(
            find!(
                handle: TextHandle,
                pattern!(facts, [{
                    run @ crate::schemas::blockdag::source_projection::source_locator: ?handle
                }])
            )
            .collect(),
        ),
        vibe_home: texts(
            find!(
                handle: TextHandle,
                pattern!(facts, [{ run @ attrs::vibe_home: ?handle }])
            )
            .collect(),
        ),
        archive_end: counts(
            find!(
                count: Inline<inlineencodings::U256BE>,
                pattern!(facts, [{ run @ attrs::archive_end: ?count }])
            )
            .collect(),
        ),
        archive_digest: find!(
            digest: DigestValue,
            pattern!(facts, [{ run @ attrs::archive_digest: ?digest }])
        )
        .collect(),
        archive_withheld: counts(
            find!(
                count: Inline<inlineencodings::U256BE>,
                pattern!(facts, [{ run @ attrs::archive_withheld: ?count }])
            )
            .collect(),
        ),
        archive_outcome: texts(
            find!(
                handle: TextHandle,
                pattern!(facts, [{ run @ attrs::archive_outcome: ?handle }])
            )
            .collect(),
        ),
        archive_start: counts(
            find!(
                count: Inline<inlineencodings::U256BE>,
                pattern!(facts, [{ run @ attrs::archive_start: ?count }])
            )
            .collect(),
        ),
        archive_imported: counts(
            find!(
                count: Inline<inlineencodings::U256BE>,
                pattern!(facts, [{ run @ attrs::archive_imported: ?count }])
            )
            .collect(),
        ),
        resident: exists!(pattern!(facts, [{ run @ metadata::tag: TAG_RESIDENT_RUN }])),
        limit_ended: exists!(pattern!(facts, [{ run @ metadata::tag: TAG_LIMIT_ENDED_RUN }])),
        provider_error_ended: exists!(pattern!(facts, [{ run @ metadata::tag: TAG_PROVIDER_ERROR_RUN }])),
        provider_error: texts(
            find!(handle: TextHandle, pattern!(facts, [{ run @ attrs::provider_error: ?handle }]))
                .collect(),
        ),
        compacted: exists!(pattern!(facts, [{ run @ metadata::tag: TAG_COMPACTED_RUN }])),
        context_full: exists!(pattern!(facts, [{ run @ metadata::tag: TAG_CONTEXT_FULL_RUN }])),
        stopped_unexited: exists!(pattern!(
            facts,
            [{ run @ metadata::tag: TAG_STOPPED_UNEXITED_RUN }]
        )),
        parent_owned: exists!(pattern!(facts, [{ run @ metadata::tag: TAG_PARENT_OWNED_RUN }])),
        parent_stopped: exists!(pattern!(facts, [{ run @ metadata::tag: TAG_PARENT_STOPPED_RUN }])),
        parent_host: find!(
            host: super::HostKey,
            pattern!(facts, [{ run @ attrs::host: ?host }])
        )
        .collect(),
        hook_ended_turn: exists!(pattern!(
            facts,
            [{ run @ metadata::tag: TAG_HOOK_ENDED_TURN_RUN }]
        )),
        task_unfinished: exists!(pattern!(
            facts,
            [{ run @ metadata::tag: TAG_TASK_UNFINISHED_RUN }]
        )),
        context_occupancy: counts(
            find!(
                count: Inline<inlineencodings::U256BE>,
                pattern!(facts, [{ run @ attrs::life_occupancy: ?count }])
            )
            .collect(),
        ),
        context_limit: counts(
            find!(
                count: Inline<inlineencodings::U256BE>,
                pattern!(facts, [{ run @ attrs::life_limit: ?count }])
            )
            .collect(),
        ),
    }
}

fn counts(values: Vec<Inline<inlineencodings::U256BE>>) -> Vec<u64> {
    values
        .into_iter()
        .filter_map(|value| value.try_from_inline::<u64>().ok())
        .collect()
}

fn request_view<R: BlobStoreGet + ?Sized>(
    facts: &FactArchive,
    reader: &R,
    request: Id,
) -> RequestView {
    let texts = |handles: Vec<TextHandle>| -> Vec<String> {
        handles
            .into_iter()
            .map(|handle| read_text(reader, handle).unwrap_or_else(|| super::handle_text(handle)))
            .collect()
    };
    let mut outcomes: Vec<OutcomeView> = find!(
        (outcome: Id, kind: Id),
        pattern!(facts, [{ ?outcome @
            metadata::tag: KIND_OUTCOME,
            attrs::request: request,
            attrs::outcome: ?kind,
        }])
    )
    .map(|(outcome, kind)| OutcomeView {
        id: outcome,
        kind,
        at: find!(
            at: IntervalValue,
            pattern!(facts, [{ outcome @ metadata::created_at: ?at }])
        )
        .collect(),
        run: find!(id: Id, pattern!(facts, [{ outcome @ attrs::outcome_run: ?id }])).collect(),
        reason: texts(
            find!(handle: TextHandle, pattern!(facts, [{ outcome @ attrs::reason: ?handle }]))
                .collect(),
        ),
    })
    .collect();
    outcomes.sort_by_key(|outcome| (earliest(&outcome.at), outcome.id));
    let runs = find!(
        run: Id,
        pattern!(facts, [{ ?run @ metadata::tag: KIND_RUN, attrs::request: request }])
    )
    .map(|run| {
        let ended = find!(
            at: IntervalValue,
            pattern!(facts, [{ run @ metadata::finished_at: ?at }])
        )
        .next()
        .is_some();
        (run, ended)
    })
    .collect();
    RequestView {
        id: request,
        host: find!(host: HostKey, pattern!(facts, [{ request @ attrs::host: ?host }])).collect(),
        host_label: texts(
            find!(handle: TextHandle, pattern!(facts, [{ request @ attrs::host_label: ?handle }]))
                .collect(),
        ),
        provider: texts(
            find!(handle: TextHandle, pattern!(facts, [{ request @ attrs::provider: ?handle }]))
                .collect(),
        ),
        effort: texts(
            find!(handle: TextHandle, pattern!(facts, [{ request @ attrs::effort: ?handle }]))
                .collect(),
        ),
        previous: find!(id: Id, pattern!(facts, [{ request @ attrs::previous: ?id }])).collect(),
        handoff: texts(
            find!(handle: TextHandle, pattern!(facts, [{ request @ attrs::handoff: ?handle }]))
                .collect(),
        ),
        cover_percent: find!(
            percent: f64,
            pattern!(facts, [{ request @ attrs::cover_percent: ?percent }])
        )
        .collect(),
        spawner: find!(id: Id, pattern!(facts, [{ request @ archive_attrs::author: ?id }]))
            .collect(),
        requested_at: find!(
            at: IntervalValue,
            pattern!(facts, [{ request @ metadata::created_at: ?at }])
        )
        .collect(),
        outcomes,
        runs,
    }
}

/// The name of an outcome kind.
pub fn outcome_name(kind: Id) -> String {
    match kind {
        kind if kind == OUTCOME_ACCEPTED => "accepted".to_owned(),
        kind if kind == OUTCOME_RUNNING => "running".to_owned(),
        kind if kind == OUTCOME_REFUSED => "refused".to_owned(),
        kind if kind == OUTCOME_TERMINAL => "task-terminal".to_owned(),
        other => format!("{other:x}"),
    }
}

pub(super) fn join<T: std::fmt::Display>(values: &[T]) -> String {
    if values.is_empty() {
        return "-".to_owned();
    }
    values
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

pub(super) fn ids(values: &[Id]) -> String {
    join(
        &values
            .iter()
            .map(|id| format!("{id:x}"))
            .collect::<Vec<_>>(),
    )
}

/// How a run ended, in a few words.
pub fn describe_end(run: &RunView) -> String {
    let end = own_end(run);
    if run.parent_stopped && run.ended() {
        format!("{end}; its node stopped it on its own way down")
    } else {
        end
    }
}

/// How a run's process ended, without its node's record of stopping it.
fn own_end(run: &RunView) -> String {
    if !run.ended() {
        return "not ended".to_owned();
    }
    let end = if !run.exit_code.is_empty() {
        format!("exit {}", join(&run.exit_code))
    } else if !run.signal.is_empty() {
        format!("signal {}", join(&run.signal))
    } else if !run.result.is_empty() {
        join(&run.result)
    } else {
        "ended, exit unknown".to_owned()
    };
    if run.stopped_unexited {
        let hook = if run.hook_ended_turn {
            "its context-limit hook ended its turn, but "
        } else {
            ""
        };
        let task = if run.task_unfinished {
            " (a background task it started had not reported back)"
        } else {
            ""
        };
        if stopped_at_its_limit(run) {
            return format!(
                "{end}, its context ended (a clean end): {hook}its agent did not exit after its \
                 input closed{task}, so its feeder had its unit stopped"
            );
        }
        return format!(
            "{end}, its agent did not exit after its input closed{task}, so its feeder had its \
             unit stopped (not a clean end: its context is not recorded as ended)"
        );
    }
    if run
        .result
        .iter()
        .any(|result| result == super::TIMEOUT_RESULT)
    {
        return format!("{end}, {}", super::RUNTIME_LIMIT_NOTE);
    }
    if run.limit_ended && has_hosted_capacity_adapter(run) && hosted_end_exit(run) {
        let archive = if reached_its_limit(run).is_ok() {
            "a clean end"
        } else {
            "predecessor archive pending"
        };
        return format!("{end}, provider reported exhausted context ({archive})");
    }
    if ended_by_its_limit(run) && run.compacted {
        return format!(
            "{end}, ended by its context hook after its provider summarised its conversation \
             (a clean end)"
        );
    }
    if ended_by_its_limit(run) && run.context_full {
        return format!(
            "{end}, ended when its provider reported its context full or could not summarise \
             it (a clean end)"
        );
    }
    if ended_by_its_limit(run) {
        return format!("{end}, ended by its context-limit hook at its limit (a clean end)");
    }
    if run.compacted {
        return format!("{end}, after its provider summarised its conversation");
    }
    if run.context_full {
        return format!("{end}, after its provider reported its context full");
    }
    end
}

/// What the spawner's lifecycle message says the run left: a hosted run's
/// report, or a local run's closing message, or that there is none.
/// Whatever a failed or stopped run left is not its finished word.
/// How a run's final text is named in its notice: a local run's closing
/// message, the last reply of a context that ended at its limit (running out
/// of context is no goodbye, so nothing there is a report), or a report.
fn lifecycle_text(local: bool, report: Option<TextHandle>, clean: bool, at_limit: bool) -> String {
    let (what, none) = if local {
        ("closing message", "no closing message")
    } else if at_limit {
        ("last reply", "no last reply")
    } else {
        ("report", "report none")
    };
    match report {
        None => none.to_owned(),
        Some(report) if clean => format!("{what} {}", super::handle_text(report)),
        Some(report) => format!(
            "{what} {} (partial: the run did not end cleanly)",
            super::handle_text(report)
        ),
    }
}

/// Whether a recorded run ended as a success: exit 0 alone, and, for a
/// hosted run, not stopped by its runtime limit. A local run lives until it
/// is interrupted, its limit included, so its exit 0 after the limit is its
/// ordinary teardown. A local run's closing message is optional and plays
/// no part.
///
/// The other clean end is a confirmed context limit ([`ended_by_its_limit`]).
/// Agy's hook and the hosted providers can report this as an error exit.
/// A run whose agent its feeder had stopped ([`TAG_STOPPED_UNEXITED_RUN`])
/// is judged by its recorded context alone ([`stopped_at_its_limit`]),
/// whatever its exit: the exit is the stop's.
pub fn ended_clean(run: &RunView, local: bool) -> bool {
    // A provider's error is no clean end, whatever its exit code: a fed
    // Claude exits 0 once its feeder closes its input after the error
    // result. Its next context goes to another provider.
    if run.provider_error_ended
        || (run.task_unfinished && run.provider == ["codex"] && !run.limit_ended)
    {
        return false;
    }
    if run.stopped_unexited {
        return stopped_at_its_limit(run);
    }
    (run.exit_code == [0] || ended_by_its_limit(run))
        && run.signal.is_empty()
        && (local
            || !run
                .result
                .iter()
                .any(|result| result == super::TIMEOUT_RESULT))
}

/// A confirmed capacity end carries the settlement's positive tag and a
/// process exit without a signal. The provider's evidence is checked by
/// [`reached_its_limit`].
pub fn ended_by_its_limit(run: &RunView) -> bool {
    run.limit_ended
        && !run.stopped_unexited
        && run.exit_code.len() == 1
        && run.signal.is_empty()
        && reached_its_limit(run).is_ok()
}

/// A fed agy run whose feeder had its unit stopped after its input closed
/// ([`TAG_STOPPED_UNEXITED_RUN`]), whose settlement recorded its context's
/// end (summarised or full; before 5 Dec 2026, past the forecast limit): the
/// context ended by the same measure its hooks and feeder use, and the stop
/// only ended a process that could do nothing more (no tool call runs and no
/// model call starts once the context is over). In runs 8118a74c and e90ba275 (3 Dec 2026) the hook had
/// ended the turn and a background task kept agy from exiting. agy's
/// interrupted result is never read as the hook's end
/// ([`super::agy::ended_by_limit`]); this reads only what the transcript
/// measured.
pub fn stopped_at_its_limit(run: &RunView) -> bool {
    run.stopped_unexited
        && (!has_hosted_capacity_adapter(run)
            || fed_hosted_end(run)
            || (has_hosted_capacity_adapter(run) && run.limit_ended))
        && reached_its_limit(run).is_ok()
}

/// A hosted feeder recorded its context's end before it closed the
/// agent's input ([`Spawn::record_claude_end`]): its last call past the
/// declared share of the window, or a compaction. Not a hosted end that
/// settlement recorded from its terminal result (a limit or a provider's
/// error): that end is the hosted one. The exit code plays no part.
fn fed_hosted_end(run: &RunView) -> bool {
    has_hosted_capacity_adapter(run)
        && !run.limit_ended
        && !run.provider_error_ended
        && match (
            run.context_occupancy.as_slice(),
            run.context_limit.as_slice(),
        ) {
            ([occupancy], [limit]) => run.compacted || occupancy > limit,
            ([], []) => run.compacted,
            _ => false,
        }
}

/// Whether settlement recorded the context's end. An agy context ends when
/// agy summarises it ([`TAG_COMPACTED_RUN`]) or reports it full
/// ([`TAG_CONTEXT_FULL_RUN`]); runs settled before 5 Dec 2026 may instead
/// carry an occupancy past the forecast limit then kept
/// ([`attrs::life_occupancy`]). Claude and Codex report
/// typed terminal errors and need an exact, nonempty predecessor archive
/// before a successor can start. A fed Claude's context ends as its feeder
/// recorded ([`fed_hosted_end`]), and needs the same archive.
pub fn reached_its_limit(run: &RunView) -> std::result::Result<(), String> {
    if has_hosted_capacity_adapter(run) {
        if !fed_hosted_end(run) && (!run.limit_ended || !hosted_end_exit(run)) {
            return Err("it recorded no hosted capacity end".to_owned());
        }
        return match (
            run.source_locator.as_slice(),
            run.archive_end.as_slice(),
            run.archive_imported.as_slice(),
        ) {
            ([locator], [end], [imported])
                if locator.starts_with("session/") && *end > 0 && end == imported =>
            {
                Ok(())
            }
            _ => Err("its capacity end has no archived predecessor".to_owned()),
        };
    }
    match (
        run.context_occupancy.as_slice(),
        run.context_limit.as_slice(),
    ) {
        ([occupancy], [limit]) if occupancy > limit => Ok(()),
        ([], []) if run.compacted || run.context_full => Ok(()),
        ([], []) => {
            Err("its context did not end (agy neither compacted it nor found it full)".to_owned())
        }
        _ => Err(format!(
            "its context limit is recorded oddly (occupancy {}, limit {})",
            join(&run.context_occupancy),
            join(&run.context_limit)
        )),
    }
}

fn has_hosted_capacity_adapter(run: &RunView) -> bool {
    matches!(run.provider.as_slice(), [provider] if provider == "claude" || provider == "codex")
}

/// A hosted terminal event remains evidence after the feeder closes stdin
/// and, if necessary, stops the process. An unrelated signal or runtime
/// timeout is not that end. The cause still comes from the bound result
/// (Claude) or the archived rollout (Codex), never the exit code alone.
fn hosted_end_exit(run: &RunView) -> bool {
    has_hosted_capacity_adapter(run)
        && (run.stopped_unexited || (run.exit_code.len() == 1 && run.signal.is_empty()))
        && !run
            .result
            .iter()
            .any(|result| result == super::TIMEOUT_RESULT)
}

/// The agy conversation a run lives in: the one it `continued`, or the one
/// conversation in the zooid's `home` that changed since the run started.
/// None found, or several, is none.
fn conversation_of(home: &Path, continued: Option<&str>, started: Epoch) -> Option<String> {
    if let Some(conversation) = continued {
        return Some(conversation.to_owned());
    }
    let since = std::time::SystemTime::UNIX_EPOCH
        + std::time::Duration::from_secs_f64(started.to_unix_seconds().max(0.0));
    match super::agy::conversations_changed_since(home, |at| at >= since) {
        Ok(found) if found.len() == 1 => found.into_iter().next(),
        _ => None,
    }
}

/// A context this short counts toward [`QUICK_CONTEXTS`].
pub const QUICK_CONTEXT: Duration = Duration::from_secs(180);
/// This many consecutive contexts, each shorter than [`QUICK_CONTEXT`], and the
/// next context no longer starts by itself: a wake that fills the context alone,
/// or a provider that ends at its limit at once, would otherwise loop.
pub const QUICK_CONTEXTS: usize = 3;
/// How long the waiter waits for an ended context's unit to be gone. Its
/// settlement may take up to its unit's `TimeoutStopSec` (15 minutes).
pub const NEXT_CONTEXT_WAIT: Duration = Duration::from_secs(20 * 60);

/// The run of `view` that settled, when its zooid's next context starts by
/// itself after it; why not otherwise. Read from what that context's own
/// settlement recorded, never re-judged against today's limit: a resident
/// run that is the zooid's newest, ended cleanly, past its recorded context
/// limit, whose zooid declares nothing, or one place on `host`, and whose
/// contexts have not kept ending within minutes. Whether its unit is gone is
/// not read here: settlement runs while it is still deactivating, and the
/// waiter checks it before the launch.
/// Why a zooid's ended context is due a fresh successor context.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NextContextCause {
    /// Context window filled or compacted cleanly; successor keeps the same provider.
    LimitReached,
    /// Hosted provider ended the run on a provider-level error (quota, auth,
    /// outage); successor switches onto another eligible provider.
    ProviderError {
        failed_provider: Provider,
        reason: String,
        /// The offers the error chain failed on: each run's provider, and
        /// the account it drew on when its run recorded one.
        excluded: Vec<Offer>,
    },
    /// Its own node stopped it on the node's way down
    /// ([`TAG_PARENT_STOPPED_RUN`]): the zooid did not choose that end, so
    /// it comes back with the node, on the same provider.
    HostStopped,
    /// Its own node was lost before it reaped it ([`parent::LOST_RESULT`]):
    /// the owner crashed, or could not record stopping it. The zooid did
    /// not choose that end either, so while it stands on that host it comes
    /// back with the node, on the same provider (goal ad12ea7f).
    Lost,
}

/// The chain of automatic successors ending at `view.runs[at]`, following
/// explicit `previous_context` links only. An independent start (fresh spawn,
/// scheduled slot, or demand realisation) has no `previous_context` and ends
/// the chain there. Tracking visited indices prevents cycles regardless of
/// start-time ordering and skips unrelated sibling runs (such as a local
/// relaunch pointing to the same predecessor).
fn linked_predecessor_chain(view: &SpawnView, at: usize) -> Vec<&RunView> {
    let mut chain = Vec::new();
    let mut visited = Vec::new();
    let mut cur = at;
    loop {
        visited.push(cur);
        let run = &view.runs[cur];
        chain.push(run);
        let Some(prev) = view
            .runs
            .iter()
            .enumerate()
            .rev()
            .find(|(idx, earlier)| {
                !visited.contains(idx) && run.previous_context.contains(&earlier.id)
            })
            .map(|(idx, _)| idx)
        else {
            break;
        };
        cur = prev;
    }
    chain
}

/// The offer a run failed on: its provider, and its account when it recorded
/// exactly one (a codex login that names its account).
fn failed_offer(run: &RunView, provider: Provider) -> Offer {
    Offer {
        provider,
        account: match run.account.as_slice() {
            [account] => Some(account.clone()),
            _ => None,
        },
    }
}

fn provider_error_of(context: &RunView) -> Option<(Provider, String)> {
    // A hosted process its feeder stopped after its error result ended by that
    // error: the signal is the stop's ([`hosted::its_result_stands`]).
    let stop_only = context.stopped_unexited && has_hosted_capacity_adapter(context);
    if !context.provider_error_ended
        || (!context.signal.is_empty() && !stop_only)
        || context
            .result
            .iter()
            .any(|result| result == super::TIMEOUT_RESULT)
    {
        return None;
    }
    let [provider_name] = context.provider.as_slice() else {
        return None;
    };
    let failed_provider = Provider::parse(provider_name).ok()?;
    if !matches!(
        failed_provider,
        Provider::Claude | Provider::Codex | Provider::Agy
    ) {
        return None;
    }
    let reason = context
        .provider_error
        .first()
        .cloned()
        .unwrap_or_else(|| format!("{} provider error", failed_provider.name()));
    Some((failed_provider, reason))
}

fn collect_failed_offers<'a>(
    first: Offer,
    earlier: impl IntoIterator<Item = &'a RunView>,
) -> Vec<Offer> {
    let mut excluded = vec![first];
    for run in earlier {
        let Some((provider, _)) = provider_error_of(run) else {
            break;
        };
        let offer = failed_offer(run, provider);
        if !excluded.contains(&offer) {
            excluded.push(offer);
        }
    }
    excluded
}

/// Provider offers failed in the current automatic successor chain ending at `at`.
fn provider_error_rollover(view: &SpawnView, at: usize) -> Option<(Provider, String, Vec<Offer>)> {
    let context = &view.runs[at];
    let (failed_provider, reason) = provider_error_of(context)?;
    let chain = linked_predecessor_chain(view, at);
    let excluded = collect_failed_offers(
        failed_offer(context, failed_provider),
        chain.into_iter().skip(1),
    );
    Some((failed_provider, reason, excluded))
}

/// Provider offers failed in the current contiguous retry chain of an addressed
/// demand listener realising declaration `head`. Demand retries launch through
/// `realise` (no `previous_context` link) while their durable message remains
/// unread, so contiguous failures sharing `head` stay excluded without leaking
/// across an earlier declaration or a clean run.
fn demand_excluded_offers(view: &SpawnView, head: Id) -> Vec<Offer> {
    let Some(last) = view.runs.last().filter(|run| run.realises.contains(&head)) else {
        return Vec::new();
    };
    let Some((failed_provider, _)) = provider_error_of(last) else {
        return Vec::new();
    };
    collect_failed_offers(
        failed_offer(last, failed_provider),
        view.runs[..view.runs.len() - 1]
            .iter()
            .rev()
            .take_while(|run| run.realises.contains(&head)),
    )
}

pub fn next_context_due(
    view: &SpawnView,
    run: Id,
    host: HostKey,
) -> std::result::Result<&RunView, String> {
    next_context_due_with_cause(view, run, host).map(|(context, _)| context)
}

pub fn next_context_due_with_cause(
    view: &SpawnView,
    run: Id,
    host: HostKey,
) -> std::result::Result<(&RunView, NextContextCause), String> {
    let Some(at) = view.runs.iter().position(|context| context.id == run) else {
        return Err(format!("run {run:x} is not one of {}'s", view.name));
    };
    let context = &view.runs[at];
    if let Some(newer) = view.runs.get(at + 1) {
        return Err(format!("its context {:x} has already started", newer.id));
    }
    if !context.ended() {
        return Err(format!("run {run:x} has no recorded end"));
    }
    // A node-owned run's end is clean only as its parent reaped it: a run
    // finished as lost or never started has neither code nor signal, and
    // no tag it carries makes that a clean end. Its node's record that it
    // stopped the run on its own way down is one exception: the node saw
    // what ended it, so the run comes back, though how its process ended
    // stays unknown ([`TAG_PARENT_STOPPED_RUN`]). A run its own node lost
    // is the other ([`lost_on_its_node`]).
    let unreaped = context.parent_owned
        && context.exit_code.is_empty()
        && context.signal.is_empty()
        && !context.parent_stopped;
    if unreaped {
        lost_on_its_node(view, at, host)?;
    }
    let is_local = context.provider.iter().any(|p| p == Provider::Local.name());
    // The context's own end decides first: at its limit, or on a provider
    // error. Only a run that ended neither way and whose node recorded
    // stopping it comes back because its host stopped it; the exit is then
    // the stop's (0 for an agent whose input closed, a signal past the
    // grace, nothing for one lost mid-shutdown) and says nothing more.
    let limit = ended_clean(context, is_local).then(|| reached_its_limit(context));
    let cause = if unreaped {
        NextContextCause::Lost
    } else if let Some(Ok(())) = limit {
        NextContextCause::LimitReached
    } else if let Some((failed_provider, reason, excluded)) = provider_error_rollover(view, at) {
        // A demand listener has a durable Message. Only an unpresented event
        // can submit its recovery slot. Next would bypass that limit, and
        // could repeat a refused provider switch on every placement pass.
        if matches!(view.declared.heads.as_slice(), [head] if head.addressed_only) {
            return Err("addressed work resumes through its pending demand".to_owned());
        }
        // Every eligible provider failed with no account named, so no login
        // of any of them is left; a chain that failed on named accounts is
        // decided at launch, against this host's offers.
        let wholesale = [Provider::Claude, Provider::Codex, Provider::Agy]
            .into_iter()
            .all(|provider| {
                excluded
                    .iter()
                    .any(|offer| offer.provider == provider && offer.account.is_none())
            });
        if wholesale {
            let tried = excluded
                .iter()
                .map(offer_name)
                .collect::<Vec<_>>()
                .join(", ");
            return Err(format!(
                "every eligible hosted provider failed in succession ({tried})"
            ));
        }
        NextContextCause::ProviderError {
            failed_provider,
            reason,
            excluded,
        }
    } else if context.parent_stopped {
        NextContextCause::HostStopped
    } else if let Some(Err(why)) = limit {
        return Err(why);
    } else {
        return Err(format!(
            "it did not end cleanly ({})",
            describe_end(context)
        ));
    };
    match view.declared.heads.as_slice() {
        [] => {}
        [head] => match head.single_place() {
            Ok(super::Place::Rest) if head.despawn => {
                return Err(format!("it despawned (declaration {:x})", head.id))
            }
            Ok(super::Place::Rest) => {
                return Err(format!("it was told to rest (declaration {:x})", head.id))
            }
            Ok(super::Place::Host(own)) if own == host => {}
            Ok(_) => {
                return Err(format!(
                    "it declares that it lives on {} (declaration {:x})",
                    head.describe_place(),
                    head.id
                ))
            }
            Err(why) => return Err(format!("{why:#}")),
        },
        several => {
            return Err(format!(
                "{} declarations stand and none follows the others",
                several.len()
            ))
        }
    }
    let span = |context: &RunView| {
        let (from, _) = context.started?.try_from_inline::<(Epoch, Epoch)>().ok()?;
        let (to, _) = context
            .finished
            .first()?
            .try_from_inline::<(Epoch, Epoch)>()
            .ok()?;
        Some((to - from).to_seconds())
    };
    let quick = linked_predecessor_chain(view, at)
        .into_iter()
        .take_while(|context| {
            span(context).is_some_and(|seconds| quick_context(seconds, context.stopped_unexited))
        })
        .count();
    if quick >= QUICK_CONTEXTS {
        return Err(format!(
            "its last {quick} contexts each ended within {} minutes",
            QUICK_CONTEXT.as_secs() / 60
        ));
    }
    Ok((context, cause))
}

/// Whether a node-owned run its node never reaped comes back as
/// [`NextContextCause::Lost`] (goal ad12ea7f): it was lost
/// ([`parent::LOST_RESULT`]; a run its node could not start is not), on
/// `host`'s own node, and a declaration still stands for its zooid (where
/// that places it is read with every other cause). No crash loop, by
/// structure: a context started for a lost run that was itself lost before
/// its first turn ([`lived`]) does not come back, and is left for a person.
fn lost_on_its_node(view: &SpawnView, at: usize, host: HostKey) -> std::result::Result<(), String> {
    let context = &view.runs[at];
    let lost = |run: &RunView| {
        run.result
            .iter()
            .any(|result| result == parent::LOST_RESULT)
    };
    if !lost(context) {
        return Err(format!(
            "its node never reaped it ({})",
            describe_end(context)
        ));
    }
    if context.parent_host != [host] {
        return Err("it was lost on another host's node".to_owned());
    }
    if view.declared.heads.is_empty() {
        return Err("it was lost, and no declaration stands for it to come back on".to_owned());
    }
    let after_lost = context.previous_context.iter().find(|previous| {
        view.runs
            .iter()
            .any(|run| run.id == **previous && lost(run))
    });
    if let (Some(previous), None) = (after_lost, lived(context, None)) {
        return Err(format!(
            "it was started after run {previous:x} was lost, and was itself lost before its \
             first turn"
        ));
    }
    Ok(())
}

/// Whether a context that lasted `seconds` counts toward [`QUICK_CONTEXTS`].
/// A context whose feeder had its unit stopped lasted at least
/// [`INPUT_CLOSED_GRACE`] longer than its conversation: that wait is the
/// stop's, not the context's, so it is not counted, and a context that
/// fills fast and is stopped every time still trips the guard.
fn quick_context(seconds: f64, stopped: bool) -> bool {
    let limit = QUICK_CONTEXT
        + if stopped {
            INPUT_CLOSED_GRACE
        } else {
            Duration::ZERO
        };
    seconds < limit.as_secs_f64()
}

/// What [`Spawn::next_context`] did.
#[derive(Clone, Debug)]
pub enum NextContext {
    /// The next context was started.
    Started(Launched),
    /// A context after the ended one had already started: nothing to do.
    AlreadyStarted(Id),
}

struct NextContextFailure {
    error: anyhow::Error,
    /// Stable deduplication key for the spawner notice; omits volatile quota
    /// reading event IDs and timestamps so an unchanged blocker notifies once.
    blocker_key: Option<String>,
}

impl From<anyhow::Error> for NextContextFailure {
    fn from(error: anyhow::Error) -> Self {
        Self {
            error,
            blocker_key: None,
        }
    }
}

fn fallback_blocker_key(runnable: &[Offer], excluded: &[Offer], skipped: &[String]) -> String {
    let mut runnable_names: Vec<String> = runnable.iter().map(offer_name).collect();
    runnable_names.sort();
    let mut excluded_names: Vec<String> = excluded.iter().map(offer_name).collect();
    excluded_names.sort();
    let mut skipped_names = skipped.to_vec();
    skipped_names.sort();
    format!(
        "no-eligible-fallback|runnable={}|excluded={}|skipped={}",
        runnable_names.join(","),
        excluded_names.join(","),
        skipped_names.join(",")
    )
}

/// One line per spawn: name, runs, how the latest ended, the brief's first line.
pub fn render_list(spawns: &[SpawnView]) -> String {
    let mut out = String::new();
    if spawns.is_empty() {
        out.push_str("No spawns.\n");
    }
    for spawn in spawns {
        let latest = spawn
            .runs
            .last()
            .map(|run| {
                let started = run
                    .started
                    .map(crate::care::format_time)
                    .unwrap_or_default();
                format!("{started} {}", describe_end(run))
            })
            .unwrap_or_else(|| "never run".to_owned());
        let first_line = spawn
            .briefed
            .current_text
            .as_deref()
            .and_then(|text| text.lines().find(|line| !line.trim().is_empty()))
            .unwrap_or("(brief not here)");
        let first_line: String = first_line.trim().chars().take(80).collect();
        let conflict = if spawn.names.len() > 1 {
            format!("  (name conflict: {} names)", spawn.names.len())
        } else {
            String::new()
        };
        writeln!(
            out,
            "{}  runs {}  latest {}  {}{conflict}",
            spawn.name,
            spawn.runs.len(),
            latest,
            first_line
        )
        .unwrap();
    }
    out
}

/// One past request of a zooid, with what was recorded about it.
fn show_request(out: &mut String, request: &RequestView) {
    writeln!(out, "\npast request {:x}", request.id).unwrap();
    let hosts: Vec<String> = request.host.iter().map(|h| super::host_text(*h)).collect();
    let label = if request.host_label.is_empty() {
        String::new()
    } else {
        format!(" ({})", join(&request.host_label))
    };
    writeln!(out, "  host: {}{label}", join(&hosts)).unwrap();
    let asked: Vec<String> = request
        .requested_at
        .iter()
        .map(|at| crate::care::format_time(*at))
        .collect();
    writeln!(out, "  asked: {}", join(&asked)).unwrap();
    writeln!(out, "  spawner: {}", ids(&request.spawner)).unwrap();
    writeln!(out, "  provider: {}", join(&request.provider)).unwrap();
    writeln!(out, "  effort: {}", join(&request.effort)).unwrap();
    if !request.cover_percent.is_empty() {
        writeln!(out, "  cover: {}%", join(&request.cover_percent)).unwrap();
    }
    if !request.previous.is_empty() {
        writeln!(out, "  previous run: {}", ids(&request.previous)).unwrap();
    }
    for handoff in &request.handoff {
        writeln!(out, "  --- handoff").unwrap();
        for line in handoff.lines() {
            writeln!(out, "  {line}").unwrap();
        }
        writeln!(out, "  ---").unwrap();
    }
    for (run, ended) in &request.runs {
        writeln!(out, "  run {run:x}{}", if *ended { " (ended)" } else { "" }).unwrap();
    }
    for outcome in &request.outcomes {
        write!(out, "  {}", outcome_name(outcome.kind)).unwrap();
        if let Some(at) = outcome.at.first() {
            write!(out, " at {}", crate::care::format_time(*at)).unwrap();
        }
        if !outcome.run.is_empty() {
            write!(out, ", run {}", ids(&outcome.run)).unwrap();
        }
        for reason in &outcome.reason {
            write!(out, ": {reason}").unwrap();
        }
        out.push('\n');
    }
    if request.outcomes.is_empty() {
        writeln!(out, "  no outcome recorded").unwrap();
    }
}

/// How many of a zooid's newest runs `zooid show` prints by default: enough
/// for a next context to see where it stands, small enough for one read. A
/// long-lived zooid has hundreds of runs, each with its report.
pub const SHOWN_LATEST: usize = 3;

/// Which runs `zooid show` prints.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShownRuns {
    /// The [`SHOWN_LATEST`] newest runs, the newest report whole, and how
    /// many older runs there are.
    Latest,
    /// Every run, with every report.
    All,
    /// Exactly this run, with its report.
    One(Id),
}

/// A spawn with the runs `shown` selects and its past requests; `with_brief`
/// adds the brief itself. A run that is not here is an error, never an
/// empty answer.
pub fn render_show_runs(spawn: &SpawnView, with_brief: bool, shown: ShownRuns) -> Result<String> {
    let name = &spawn.name;
    let (runs, older) = match shown {
        ShownRuns::All => (&spawn.runs[..], 0),
        ShownRuns::Latest => {
            let older = spawn.runs.len().saturating_sub(SHOWN_LATEST);
            (&spawn.runs[older..], older)
        }
        ShownRuns::One(id) => match spawn.runs.iter().position(|run| run.id == id) {
            Some(at) => (&spawn.runs[at..=at], 0),
            None => bail!(
                "{name} has no run {id:x} here (it has {} run(s); `zooid show {name}` shows the \
                 latest)",
                spawn.runs.len()
            ),
        },
    };
    // By default only the newest report is printed whole: the earlier ones
    // are a `--run` away, and they are what made a show too large to read.
    let whole_report = match shown {
        ShownRuns::Latest => runs
            .iter()
            .rev()
            .find(|run| run.report_text.is_some())
            .map(|run| run.id),
        ShownRuns::All | ShownRuns::One(_) => None,
    };
    let mut out = String::new();
    show_header(&mut out, spawn);
    if older > 0 {
        writeln!(
            out,
            "\n{older} older run(s) not shown: `zooid show {name} --all` prints every run, \
             `zooid show {name} --run <id>` one."
        )
        .unwrap();
    }
    for run in runs {
        let whole = whole_report.is_none_or(|id| id == run.id);
        show_run(&mut out, name, run, whole);
    }
    if spawn.runs.is_empty() {
        writeln!(out, "\nno runs").unwrap();
    }
    let requests = match shown {
        ShownRuns::All => &spawn.requests[..],
        ShownRuns::Latest => {
            let older = spawn.requests.len().saturating_sub(SHOWN_LATEST);
            if older > 0 {
                writeln!(
                    out,
                    "\n{older} older past request(s) not shown: `zooid show {name} --all` \
                     prints them."
                )
                .unwrap();
            }
            &spawn.requests[older..]
        }
        ShownRuns::One(_) => &[],
    };
    for request in requests {
        show_request(&mut out, request);
    }
    if with_brief {
        if spawn.briefed.changed() {
            writeln!(
                out,
                "\n--- brief now (its first, {}, is its identity)",
                super::handle_text(spawn.brief)
            )
            .unwrap();
        } else {
            writeln!(out, "\n--- brief").unwrap();
        }
        out.push_str(
            spawn
                .briefed
                .current_text
                .as_deref()
                .unwrap_or("(brief not here)"),
        );
        if !out.ends_with('\n') {
            out.push('\n');
        }
    }
    Ok(out)
}

/// The selection `zooid show` was asked for: `--all`, `--run <id>` (a full
/// run id in hex), or neither for the latest runs.
pub fn shown_runs(all: bool, run: Option<&str>) -> Result<ShownRuns> {
    match (all, run) {
        (true, Some(_)) => bail!("ask for every run or for one run, not both"),
        (true, None) => Ok(ShownRuns::All),
        (false, Some(run)) => Id::from_hex(run.trim())
            .map(ShownRuns::One)
            .ok_or_else(|| anyhow!("{run:?} is not a full run id (32 hex digits)")),
        (false, None) => Ok(ShownRuns::Latest),
    }
}

/// [`render_show_runs`] with the default selection, [`ShownRuns::Latest`].
/// The occurrences `zooid show` prints: the latest few, and every pending
/// one (there is at most one).
fn shown_occurrences(
    occurrences: &[super::occurrence::Occurrence],
) -> impl Iterator<Item = &super::occurrence::Occurrence> {
    occurrences.iter().skip(occurrences.len().saturating_sub(3))
}

pub fn render_show(spawn: &SpawnView, with_brief: bool) -> String {
    render_show_runs(spawn, with_brief, ShownRuns::Latest).expect("the latest runs are always here")
}

/// What `zooid show` says of the zooid itself, before its runs.
fn show_header(out: &mut String, spawn: &SpawnView) {
    writeln!(out, "spawn: {} ({:x})", spawn.name, spawn.id).unwrap();
    if spawn.names.len() > 1 {
        writeln!(
            out,
            "name conflict: hosts named this zooid apart; it answers to each of {}",
            spawn.names.join(", ")
        )
        .unwrap();
    }
    if !spawn.origin_colony.is_empty() {
        writeln!(out, "origin colony: {}", ids(&spawn.origin_colony)).unwrap();
    }
    writeln!(out, "brief: {}", super::handle_text(spawn.brief)).unwrap();
    spawn.briefed.show(out);
    if !spawn.goal.is_empty() {
        writeln!(out, "goal: {}", ids(&spawn.goal)).unwrap();
        writeln!(out, "goal revision: {}", ids(&spawn.goal_revision)).unwrap();
    }
    spawn.declared.show(out);
    for occurrence in shown_occurrences(&spawn.occurrences) {
        writeln!(out, "{}", occurrence.line()).unwrap();
    }
}

/// One run; `whole` prints its report, otherwise how to.
fn show_run(out: &mut String, name: &str, run: &RunView, whole: bool) {
    writeln!(out, "\nrun {:x}", run.id).unwrap();
    if let Some(started) = run.started {
        writeln!(out, "  started: {}", crate::care::format_time(started)).unwrap();
    }
    writeln!(
        out,
        "  finished: {}",
        join(
            &run.finished
                .iter()
                .map(|at| crate::care::format_time(*at))
                .collect::<Vec<_>>()
        )
    )
    .unwrap();
    writeln!(out, "  end: {}", describe_end(run)).unwrap();
    if !run.result.is_empty() {
        writeln!(out, "  systemd result: {}", join(&run.result)).unwrap();
    }
    writeln!(out, "  unit: {}", join(&run.unit)).unwrap();
    writeln!(out, "  workdir: {}", join(&run.workdir)).unwrap();
    writeln!(out, "  effort: {}", join(&run.effort)).unwrap();
    if !run.brief.is_empty() {
        let briefs: Vec<String> = run.brief.iter().map(|b| super::handle_text(*b)).collect();
        writeln!(out, "  brief: {}", join(&briefs)).unwrap();
    }
    writeln!(out, "  provider: {}", join(&run.provider)).unwrap();
    if !run.provider_reason.is_empty() {
        writeln!(out, "  provider reason: {}", join(&run.provider_reason)).unwrap();
    }
    if !run.account.is_empty() {
        writeln!(out, "  account: {}", join(&run.account)).unwrap();
    }
    if !run.model.is_empty() {
        writeln!(out, "  model: {}", join(&run.model)).unwrap();
    }
    for why in &run.model_unset {
        writeln!(out, "  model: none named; {why}").unwrap();
    }
    for why in &run.untinted {
        writeln!(out, "  untinted recollection: {why}").unwrap();
    }
    for build in &run.launched_by {
        writeln!(out, "  launched by: {build}").unwrap();
    }
    for why in &run.lexical_fallback {
        writeln!(
            out,
            "  semantic tint unavailable (used the lexical cue): {why}"
        )
        .unwrap();
    }
    if !run.resumes.is_empty() {
        writeln!(out, "  continues archived node: {}", ids(&run.resumes)).unwrap();
    }
    if !run.realises.is_empty() {
        writeln!(out, "  realises declaration: {}", ids(&run.realises)).unwrap();
    }
    if !run.previous_context.is_empty() {
        writeln!(
            out,
            "  started by itself after: {}",
            ids(&run.previous_context)
        )
        .unwrap();
    }
    for sizing in &run.cover_sizing {
        writeln!(out, "  cover sizing: {sizing}").unwrap();
    }
    if !run.context_window.is_empty() {
        writeln!(
            out,
            "  context window reported: {} tokens",
            join(&run.context_window)
        )
        .unwrap();
    }
    if !run.first_call_input_tokens.is_empty() {
        writeln!(
            out,
            "  first call input: {} tokens (overhead, prompt and cover together)",
            join(&run.first_call_input_tokens)
        )
        .unwrap();
    }
    if !run.source_locator.is_empty() {
        writeln!(out, "  conversation: {}", run.source_locator.join(", ")).unwrap();
    }
    if !run.archive_start.is_empty() {
        writeln!(
            out,
            "  continued its conversation from byte {}",
            join(&run.archive_start)
        )
        .unwrap();
    }
    if !run.archive_end.is_empty() && run.provider.iter().any(|p| p == Provider::Mistral.name()) {
        writeln!(
            out,
            "  initial Vibe source: {} document bytes",
            join(&run.archive_end)
        )
        .unwrap();
    } else if !run.archive_end.is_empty() {
        writeln!(
            out,
            "  archived part: the first {} bytes of the transcript",
            join(&run.archive_end)
        )
        .unwrap();
    }
    if !run.archive_withheld.is_empty() {
        writeln!(
            out,
            "  withheld: an unfinished last line of {} bytes",
            join(&run.archive_withheld)
        )
        .unwrap();
    }
    for outcome in &run.archive_outcome {
        writeln!(out, "  archive: {outcome}").unwrap();
    }
    if !run.input_tokens.is_empty() || !run.output_tokens.is_empty() {
        writeln!(
            out,
            "  tokens: {} in ({} cached), {} out",
            join(&run.input_tokens),
            join(&run.cached_input_tokens),
            join(&run.output_tokens)
        )
        .unwrap();
    }
    if !run.cost_usd.is_empty() {
        let costs = run
            .cost_usd
            .iter()
            .map(|cost| format!("{cost:.4}"))
            .collect::<Vec<_>>();
        writeln!(
            out,
            "  cost: ${} (the agent's estimate at configured prices, not the bill)",
            costs.join(", $")
        )
        .unwrap();
    }
    if !run.goal_note.is_empty() {
        writeln!(out, "  goal note: {}", ids(&run.goal_note)).unwrap();
    }
    if !run.request.is_empty() {
        writeln!(out, "  request: {}", ids(&run.request)).unwrap();
    }
    writeln!(out, "  message: {}", ids(&run.message)).unwrap();
    for why in &run.settle_failure {
        writeln!(out, "  settlement failure: {why}").unwrap();
    }
    writeln!(out, "  persona: {}", ids(&run.persona)).unwrap();
    writeln!(out, "  spawner: {}", ids(&run.spawner)).unwrap();
    let handles = |values: &[TextHandle]| {
        join(
            &values
                .iter()
                .map(|h| super::handle_text(*h))
                .collect::<Vec<_>>(),
        )
    };
    writeln!(out, "  prompt: {}", handles(&run.prompt)).unwrap();
    if !run.wake.is_empty() {
        writeln!(out, "  wake read by tools: {}", handles(&run.wake)).unwrap();
    }
    // A context that ended said no goodbye: its final text is its last
    // reply, not a report.
    let what = if run.context_occupancy.is_empty() && !run.compacted && !run.context_full {
        "report"
    } else {
        "last reply"
    };
    writeln!(out, "  {what}: {}", handles(&run.report)).unwrap();
    match &run.report_text {
        Some(report) if whole => {
            writeln!(out, "  --- {what}").unwrap();
            for line in report.lines() {
                writeln!(out, "  {line}").unwrap();
            }
        }
        Some(_) => {
            writeln!(out, "  (`zooid show {name} --run {:x}` prints it)", run.id).unwrap();
        }
        None => {}
    }
}

mod codex;
pub mod parent;

#[cfg(test)]
mod tests {
    mod fed_claude;
    mod fed_codex;
    mod hosted_rollover;
    mod occurrences;
    mod parented;
    mod prewrite;
    mod signer_admission;
    mod spawn_declares;

    use super::*;
    use crate::storage::initialize_signer;
    use std::fs::File;
    use std::sync::Mutex;

    #[derive(Default)]
    struct FakeLauncher {
        started: Mutex<Vec<UnitSpec>>,
        waiters: Mutex<Vec<WaiterSpec>>,
        state: Mutex<String>,
        refuse: bool,
        /// The units a stop was asked of, in order.
        stopped: Mutex<Vec<String>>,
        /// Run as a stop is asked, before it is recorded.
        before_stop: Mutex<Option<Box<dyn Fn(&str) + Send>>>,
    }

    impl Launcher for FakeLauncher {
        fn start(&self, unit: &UnitSpec) -> Result<()> {
            if self.refuse {
                bail!("fake systemd refuses");
            }
            self.started.lock().unwrap().push(unit.clone());
            *self.state.lock().unwrap() = "active".to_owned();
            Ok(())
        }
        fn start_waiter(&self, waiter: &WaiterSpec) -> Result<()> {
            if self.refuse {
                bail!("fake systemd refuses");
            }
            self.waiters.lock().unwrap().push(waiter.clone());
            Ok(())
        }
        fn state(&self, _unit: &str) -> Result<String> {
            Ok(self.state.lock().unwrap().clone())
        }
        fn stop(&self, unit: &str) -> Result<()> {
            if let Some(check) = self.before_stop.lock().unwrap().as_ref() {
                check(unit);
            }
            self.stopped.lock().unwrap().push(unit.to_owned());
            Ok(())
        }
    }

    #[derive(Clone, Default)]
    struct StubRenderer {
        /// Refuse a tint the way WeMM refuses an over-long query.
        refuse_tint: bool,
        /// Panic in the tint, the way CubeCL does when a device allocation
        /// does not fit.
        panic_tint: bool,
        /// Fail every wake, as an unreadable pile would.
        refuse_wake: bool,
        /// Render the memory part as exactly its budget of characters, the
        /// way a full cover fills it.
        fill: bool,
        /// Beliefs and goals: appended whole to every wake.
        fixed: String,
        /// The memory budget of every wake, in order.
        calls: Arc<Mutex<Vec<usize>>>,
        /// The preferred author of every wake, in order.
        authors: Arc<Mutex<Vec<Option<Id>>>>,
    }

    impl Renderer for StubRenderer {
        fn tint(&self, _storage: &Storage, about: &str) -> Result<WakeTint> {
            if self.refuse_tint {
                bail!("WeMM text preparation: too long");
            }
            if self.panic_tint {
                panic!("CUDA allocation: BufferTooBig");
            }
            Ok(WakeTint {
                about: about.to_owned(),
                scores: None,
                ..Default::default()
            })
        }
        fn wake(
            &self,
            _storage: &Storage,
            tint: Option<&WakeTint>,
            memory_chars: usize,
            preferred_author: Option<Id>,
        ) -> Result<String> {
            self.calls.lock().unwrap().push(memory_chars);
            self.authors.lock().unwrap().push(preferred_author);
            if self.refuse_wake {
                bail!("read selected Memory collection: unreadable");
            }
            let memory = match tint {
                _ if self.fill => "m".repeat(memory_chars),
                Some(tint) => format!("STUB-WAKE about {}", tint.about),
                None => "STUB-WAKE untinted".to_owned(),
            };
            Ok(format!("{memory}{}", self.fixed))
        }
    }

    struct Fixture {
        directory: tempfile::TempDir,
        storage: Storage,
        launcher: Arc<FakeLauncher>,
        spawn: Spawn,
    }

    fn fixture_with(launcher: FakeLauncher) -> Fixture {
        fixture_full(
            launcher,
            StubRenderer::default(),
            "export TRIBLESPACE_PEERS=none\n",
        )
    }

    fn fixture_full<R: Renderer + 'static>(
        launcher: FakeLauncher,
        renderer: R,
        colony_env: &str,
    ) -> Fixture {
        let directory = tempfile::tempdir().unwrap();
        let pile = directory.path().join("spawn.pile");
        let key = directory.path().join("spawn.key");
        File::create(&pile).unwrap();
        initialize_signer(&pile, Some(&key)).unwrap();
        let storage = Storage::new(pile, Some(key));
        let env = directory.path().join("colony.env");
        std::fs::write(&env, colony_env).unwrap();
        std::fs::create_dir(directory.path().join("lane")).unwrap();
        let codex_auth = directory.path().join("codex-auth.json");
        std::fs::write(&codex_auth, "fake login\n").unwrap();
        // A home to link: two entries, one of them the state directory's
        // ancestor, as ~/.local is on a host.
        let real_home = directory.path().to_path_buf();
        std::fs::write(directory.path().join(".gitconfig"), "[user]\n").unwrap();
        let agy_token = directory.path().join("agy-token");
        std::fs::write(&agy_token, "fake agy login\n").unwrap();
        let bin_dir = directory.path().join("bin");
        std::fs::create_dir(&bin_dir).unwrap();
        let make_stub = |name: &str| {
            let path = bin_dir.join(name);
            std::fs::write(&path, "#!/bin/sh\n").unwrap();
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        };
        let _faculties = make_stub("faculties");
        let claude = make_stub("claude");
        let codex = make_stub("codex");
        let vibe = make_stub("vibe");
        let agy = make_stub("agy");
        let launch = LaunchConfig {
            state_dir: directory.path().join("state"),
            claude,
            model: "claude-opus-5-5".to_owned(),
            codex,
            codex_model: None,
            codex_context_window: None,
            codex_auth: vec![codex_auth],
            vibe,
            mistral_model: "mistral-large-4".to_owned(),
            mistral_key_secret: "c2c7b31676a61315928103941b04d487".to_owned(),
            mistral_max_price: 2.0,
            agy,
            agy_model: None,
            agy_token: Some(agy_token),
            agy_window: super::super::agy::DEFAULT_WINDOW,
            claude_context_percent: super::super::claude_feed::DEFAULT_CONTEXT_PERCENT,
            claude_quota_account: Some(directory.path().join("claude-account.sha256")),
            real_home: real_home.clone(),
            secrets: "secrets".to_owned(),
            colony_env: Some(env),
            path: format!("/usr/bin:/bin:{}", directory.path().join("bin").display()),
            own_build: None,
            parent_owned: false,
            memory_max: "24G".to_owned(),
            spawn: "zooid".to_owned(),
            spawn_args: Vec::new(),
            faculties: PathBuf::from("faculties"),
            hosted_mcp: None,
            local: None,
            local_max_runtime: None,
            local_memory_max: None,
            codex_models: Some(directory.path().join("codex-models.json")),
            claude_projects: Some(directory.path().join("claude-projects")),
        };
        let launcher = Arc::new(launcher);
        let spawn = Spawn::new(storage.clone(), launch)
            .with_launcher(launcher.clone())
            .with_renderer(Arc::new(renderer));
        Relations::with_storage(storage.clone())
            .add(
                ProfileInput {
                    label: "agent-cc".to_owned(),
                    affinities: vec!["zooid".to_owned()],
                    ..Default::default()
                },
                None,
                &[],
            )
            .unwrap();
        Fixture {
            directory,
            storage,
            launcher,
            spawn,
        }
    }

    fn fixture() -> Fixture {
        fixture_with(FakeLauncher::default())
    }

    #[test]
    fn settlement_checks_the_active_writer_on_both_routes() -> Result<()> {
        use triblespace::core::{signing::SCHEME_ML_DSA_44, signing_key_file};
        let f = fixture();
        let key = f.storage.key_path().unwrap();
        let message = crate::schemas::message::DEFAULT_SCOPE_ID;
        let old = f.storage.with_authored(|writer, runtime| {
            let id = writer.key().id();
            Ok(f.storage
                .open_collection_write_as(writer.store(), message, &id, runtime)?
                .handle())
        })?;
        f.spawn.require_settlement_signer(key)?;
        let retired = key.with_file_name(signing_key_file::switch::RETIRED_NAME);
        std::fs::rename(key, &retired)?;
        signing_key_file::init_typed(key, SCHEME_ML_DSA_44)?;
        let spawn = f.storage.with_authored(|writer, runtime| {
            let id = writer.key().id();
            Ok(f.storage
                .open_collection_write_as(writer.store(), DEFAULT_SCOPE_ID, &id, runtime)?
                .handle())
        })?;
        let stale = Spawn::new(
            f.storage.clone().with_collections(
                [(DEFAULT_SCOPE_ID, spawn), (message, old)]
                    .into_iter()
                    .collect(),
            ),
            f.spawn.launch.clone(),
        );
        let error = stale.require_settlement_signer(key).unwrap_err();
        assert!(
            format!("{error:#}").contains("Message collection"),
            "{error:#}"
        );
        assert!(error
            .downcast_ref::<crate::storage::KeyedWriteRefused>()
            .is_some());
        f.spawn.require_settlement_signer(key)?;
        std::fs::remove_file(retired)?;
        f.spawn.require_settlement_signer(key)
    }

    /// [`Fixture::existing_named`] through any host's `spawn`.
    fn seed_named(spawn: &Spawn, brief: &str, name: &str) {
        if spawn.show(name).is_ok() {
            return;
        }
        let (mut fragment, zooid, _) = super::super::spawn_core(brief).unwrap();
        fragment += super::super::name_fragment(zooid, name, None);
        spawn.publish(fragment).unwrap();
    }

    impl Fixture {
        fn request(&self, brief: &str) -> RunRequest {
            RunRequest {
                brief: brief.to_owned(),
                workdir: self.directory.path().join("lane"),
                effort: "high".to_owned(),
                spawner: "agent-cc".to_owned(),
                provider: Provider::Claude,
                cover: CoverWish::default(),
                zooid: ZooidWish::default(),
            }
        }
        /// A launch request that addresses the zooid by `name`, and seeds
        /// nothing.
        fn request_named(&self, brief: &str, name: &str) -> RunRequest {
            let mut request = self.request(brief);
            request.zooid.name = Some(name.to_owned());
            request
        }
        /// A zooid named `name`, as the pile holds zooids that were given a
        /// name before every new zooid's name came from its brief: its core
        /// and its stored name, and nothing else. Writes nothing when a
        /// zooid of that name is here already.
        fn existing_named(&self, brief: &str, name: &str) {
            seed_named(&self.spawn, brief, name);
        }
        fn settle(&self, name: &str, launched: &Launched) -> Result<Settled> {
            self.spawn.settle(&SettleRequest {
                name: name.to_owned(),
                run: launched.run,
                exit: Exit::from_systemd("exited", "0", "success"),
                report: Some(launched.report.clone()),
                usage: None,
            })
        }
        fn inbox(&self) -> Vec<crate::message::MessageText> {
            crate::message::Message::with_storage(self.storage.clone())
                .list(&crate::message::ListOptions::new("agent-cc"))
                .unwrap()
                .entries
                .into_iter()
                .filter(|entry| entry.incoming)
                .map(|entry| entry.body)
                .collect()
        }
        /// The settlement message a zooid sent the spawner.
        fn told(&self, name: &str) -> String {
            self.inbox()
                .into_iter()
                .find_map(|body| match body {
                    crate::message::MessageText::Text(text)
                        if text.starts_with(&format!("{name} finished")) =>
                    {
                        Some(text)
                    }
                    _ => None,
                })
                .unwrap_or_else(|| panic!("{name} told the spawner nothing"))
        }
        fn script(&self, index: usize) -> String {
            std::fs::read_to_string(&self.launcher.started.lock().unwrap()[index].script).unwrap()
        }
        /// The same fixture with its launch configuration changed.
        fn relaunch(&self, change: impl FnOnce(&mut LaunchConfig)) -> Spawn {
            let mut launch = self.spawn.launch.clone();
            change(&mut launch);
            Spawn::new(self.storage.clone(), launch)
                .with_launcher(self.launcher.clone())
                .with_renderer(Arc::new(StubRenderer::default()))
        }
        fn persona(&self, label: &str) -> Option<crate::relations::PersonState> {
            Relations::with_storage(self.storage.clone())
                .person_state(label)
                .unwrap()
        }
    }

    fn other_host() -> HostKey {
        ed25519_dalek::SigningKey::from_bytes(&[42; 32])
            .verifying_key()
            .to_inline()
    }

    /// One request as the removed queue wrote it: what it asked for is its
    /// core, the label and the asker annotate it. Returns the facts and the
    /// request.
    fn past_request(
        zooid: Id,
        host: HostKey,
        provider: &str,
        previous: Option<Id>,
        handoff: Option<&str>,
        asked: f64,
        asker: Id,
    ) -> (Fragment, Id) {
        let mut facts = Fragment::empty();
        let provider = facts.put::<blobencodings::UTF8String, _>(provider.to_owned());
        let effort = facts.put::<blobencodings::UTF8String, _>("medium".to_owned());
        let handoff =
            handoff.map(|text| facts.put::<blobencodings::UTF8String, _>(text.to_owned()));
        let core = entity! { _ @
            metadata::tag: KIND_REQUEST,
            attrs::zooid: zooid,
            attrs::host: host,
            attrs::provider: provider,
            attrs::effort: effort,
            attrs::previous?: previous,
            attrs::handoff?: handoff,
            metadata::created_at: crate::clock::point(Epoch::from_unix_seconds(asked)).unwrap(),
        };
        let id = core.root().unwrap();
        facts += core;
        let label = facts.put::<blobencodings::UTF8String, _>("testhost".to_owned());
        facts += entity! { ExclusiveId::force_ref(&id) @
            archive_attrs::author: asker,
            attrs::host_label: label,
        };
        (facts, id)
    }

    /// One outcome as the removed keeper recorded it.
    fn past_outcome(
        request: Id,
        kind: Id,
        at: f64,
        run: Option<Id>,
        reason: Option<&str>,
    ) -> Fragment {
        let mut facts = Fragment::empty();
        let core = entity! { _ @
            metadata::tag: KIND_OUTCOME,
            attrs::request: request,
            attrs::outcome: kind,
        };
        let id = core.root().unwrap();
        facts += core;
        let unit = facts.put::<blobencodings::UTF8String, _>(format!("spawn-req-{request:x}"));
        let reason = reason.map(|text| facts.put::<blobencodings::UTF8String, _>(text.to_owned()));
        facts += entity! { ExclusiveId::force_ref(&id) @
            metadata::created_at: crate::clock::point(Epoch::from_unix_seconds(at)).unwrap(),
            attrs::outcome_run?: run,
            attrs::unit: unit,
            attrs::reason?: reason,
        };
        facts
    }

    /// The zooid's record, as a request for a new brief carried it.
    fn past_zooid(brief: &str, goal: Option<(Id, Id)>) -> (Fragment, Id, String) {
        let (mut facts, zooid, _, name) = super::super::spawn_fragment(brief).unwrap();
        if let Some((goal, revision)) = goal {
            facts += super::super::goal_fragment(zooid, goal, &[revision]);
        }
        (facts, zooid, name)
    }

    fn byte_id(byte: u8) -> Id {
        Id::new([byte; 16]).unwrap()
    }

    /// The id the queue's own writer gave these facts, taken from the last
    /// build that had it.
    /// Plant one more Spawn foundation through the raw pile, returning its
    /// handle in hex.
    fn plant_spawn(
        f: &Fixture,
        plant: impl FnOnce(
            &mut triblespace::core::repo::pile::Pile,
            triblespace::core::collection::Collection<
                triblespace::core::blob::encodings::simplearchive::SimpleArchive,
            >,
            &ed25519_dalek::SigningKey,
        ) -> Result<
            triblespace::core::inline::Inline<
                triblespace::core::inline::encodings::hash::Handle<
                    triblespace::core::blob::encodings::simplearchive::SimpleArchive,
                >,
            >,
        >,
    ) -> String {
        let handle = f
            .storage
            .with_pile(|pile, signer| {
                let source = crate::collection_names::open_configured(
                    pile,
                    DEFAULT_SCOPE_ID,
                    signer.verifying_key(),
                )?;
                plant(pile, source, signer)
            })
            .unwrap();
        hex::encode(handle.raw)
    }

    /// A Spawn foundation stranded on another host: the views a
    /// person reads (`zooid list`, `zooid show`, the colony) answer over what
    /// is here and name it; the reads decisions are taken on still refuse.
    #[test]
    fn zooid_views_go_on_while_a_spawn_foundation_is_away() {
        let f = fixture();
        let launched = f
            .spawn
            .run(&f.request("Resident before the fault."))
            .unwrap();
        let away = plant_spawn(&f, |pile, source, signer| {
            crate::storage::residual_fixture::strand(
                pile,
                source,
                signer,
                entity! { metadata::name: "away" },
            )
        });
        let named = |notes: &[String]| notes.iter().any(|note| note.contains(&away));

        let listed = f.spawn.list_read().unwrap();
        assert!(listed.iter().any(|view| view.name == launched.name));
        assert!(named(&listed.notes), "{:?}", listed.notes);
        let shown = f.spawn.show_read(&launched.name).unwrap();
        assert!(named(&shown.notes), "{:?}", shown.notes);
        let missing = f.spawn.show_read("nobody-here").unwrap_err();
        assert!(format!("{missing:#}").contains(&away), "{missing:#}");
        let colony = f
            .spawn
            .colony(&super::super::ColonyOptions::default())
            .unwrap();
        assert!(named(&colony.unreadable), "{:?}", colony.unreadable);
        assert!(super::super::render_colony(&colony).contains(&away));

        // Declaring decides on the heads `show` reads: it stays strict.
        let strict = f.spawn.show(&launched.name).unwrap_err();
        assert!(
            strict
                .downcast_ref::<crate::storage::IncompleteAttachedRead>()
                .is_some(),
            "{strict:#}"
        );
        assert!(f.spawn.list().is_err());
    }

    #[test]
    fn a_malformed_spawn_foundation_stays_unread_on_views_and_fails_maintenance_loudly() {
        let f = fixture();
        f.spawn
            .run(&f.request("Resident before the fault."))
            .unwrap();
        plant_spawn(&f, crate::storage::residual_fixture::malformed);
        // Stored-only views never decode unindexed raw blobs: they keep the
        // indexed zooid visible and report the unindexed foundation as unread.
        let view = f.spawn.list_read().unwrap();
        assert_eq!(view.value.len(), 1);
        assert_eq!(view.notes.len(), 1);
        // Explicit durable maintenance fails loudly on the malformed bytes.
        let error = f
            .storage
            .with_authored(|writer, runtime| {
                let node = writer.key().id();
                let source = f.storage.open_collection_read_as(
                    writer.store(),
                    crate::schemas::spawn::DEFAULT_SCOPE_ID,
                    &node,
                    runtime,
                )?;
                writer.prepare_fact_indexes(
                    source,
                    triblespace::core::budget::Budget::SourceBytes(16 * 1024 * 1024),
                )
            })
            .unwrap_err();
        assert!(
            error
                .downcast_ref::<crate::storage::IncompleteAttachedRead>()
                .is_none(),
            "a fault during durable maintenance is not an unread gap: {error:#}"
        );
    }

    #[test]
    fn spawn_reads_and_watches_append_zero_pile_bytes_and_stay_scope_local() {
        let f = fixture();
        let launched = f
            .spawn
            .run(&f.request("Resident whose reads write nothing."))
            .unwrap();
        // Use a retained SharedPile (matching a live Erlkönig owner) so snapshots share one record_origin.
        let shared = f.storage.retained();
        let shared_spawn = Spawn::new(shared.clone(), f.spawn.launch.clone());
        let unrelated = shared
            .with_authored(|writer, runtime| {
                let node = writer.key().id();
                let col = shared.open_collection_write_as(
                    writer.store(),
                    crate::schemas::wiki::DEFAULT_SCOPE_ID,
                    &node,
                    runtime,
                )?;
                writer.store().flush()?;
                Ok(col)
            })
            .unwrap();
        let pile_path = f.directory.path().join("spawn.pile");
        let before = std::fs::metadata(&pile_path).unwrap().len();

        let listed = shared_spawn.list_read().unwrap();
        assert!(listed.notes.is_empty(), "{:?}", listed.notes);
        assert!(listed.value.iter().any(|item| item.name == launched.name));
        let shown = shared_spawn.show_read(&launched.name).unwrap();
        assert!(shown.notes.is_empty(), "{:?}", shown.notes);
        let strict = shared_spawn.show(&launched.name).unwrap();
        assert_eq!(strict.name, launched.name);
        let (_, sampled, host, deps) =
            observe_scope_watched(&shared, DEFAULT_SCOPE_ID, "Spawn", |facts, reader, _| {
                show_in(facts, reader, &launched.name)
            })
            .unwrap();
        assert!(
            !deps.all_records && !deps.all_blobs,
            "observe_scope_watched must stay scope-local (all_records == false, all_blobs == false)"
        );

        let after = std::fs::metadata(&pile_path).unwrap().len();
        assert_eq!(
            after, before,
            "spawn read/list/show/watch must append zero bytes to the pile"
        );

        // On a retained SharedPile, an unrelated collection commit must not invalidate ScopeWatch.
        let mut watch = crate::storage::ScopeWatch::default();
        watch.record_dependencies(sampled, host, deps);
        shared
            .with_authored(|writer, _| {
                writer.commit(unrelated, entity! { metadata::name: "unrelated-note" })?;
                writer.store().flush()?;
                Ok(())
            })
            .unwrap();
        let unchanged = shared
            .with_authored(|writer, _| {
                let snap = writer.store().snapshot()?;
                Ok(watch.is_unchanged(&snap, host))
            })
            .unwrap();
        assert!(
            unchanged,
            "unrelated collection commit on SharedPile must not invalidate Spawn ScopeWatch"
        );
    }

    #[test]
    fn despawned_since_watched_survives_unindexed_foundations_and_invalidates_on_rank9_update() {
        let f = fixture();
        let before_start = crate::clock::now().unwrap();
        let launched = f
            .spawn
            .run(&f.request("Resident watched across unindexed shared-collection commits."))
            .unwrap();
        let shared = f.storage.retained();
        let shared_spawn = Spawn::new(shared.clone(), f.spawn.launch.clone());
        let shown_before = shared_spawn.show(&launched.name).unwrap();
        let spawner = shown_before.runs[0].spawner[0];
        let prior_heads: Vec<Id> = shown_before
            .declared
            .heads
            .iter()
            .map(|head| head.id)
            .collect();

        // Plant a raw unindexed unrelated foundation in Spawn (simulating a
        // concurrent shared-collection write awaiting background maintenance).
        shared
            .with_authored(|writer, runtime| {
                let node = writer.key().id();
                let source = shared.open_collection_write_as(
                    writer.store(),
                    DEFAULT_SCOPE_ID,
                    &node,
                    runtime,
                )?;
                writer.commit(
                    source,
                    entity! { metadata::name: "unrelated-shared-commit" },
                )?;
                writer.store().flush()?;
                Ok(())
            })
            .unwrap();
        // Ordinary strict show still refuses while the foundation is unindexed.
        let strict_err = shared_spawn.show(&launched.name).unwrap_err();
        assert!(
            strict_err
                .chain()
                .any(|cause| cause.is::<crate::storage::IncompleteAttachedRead>()),
            "strict show must remain incomplete: {strict_err:#}"
        );

        let pile_path = f.directory.path().join("spawn.pile");
        let bytes_before = std::fs::metadata(&pile_path).unwrap().len();
        let mut watch = crate::storage::ScopeWatch::default();

        // First watched check sees no despawn cleanly (no error, zero writes).
        assert_eq!(
            shared_spawn
                .despawned_since_watched(&launched.name, before_start, &mut watch)
                .unwrap(),
            None
        );
        assert_eq!(
            std::fs::metadata(&pile_path).unwrap().len(),
            bytes_before,
            "despawned_since_watched must append zero bytes to the pile"
        );
        // Second call on the unchanged pile hits ScopeWatch directly.
        assert_eq!(
            shared_spawn
                .despawned_since_watched(&launched.name, before_start, &mut watch)
                .unwrap(),
            None
        );
        assert_eq!(watch.hits, 1, "unchanged pile must hit ScopeWatch");

        // Commit a raw unindexed despawn directly into Spawn (no ensure_downstream).
        let (despawn_fragment, despawn_id) = super::super::declaration::declaration_fragment(
            &super::super::declaration::DeclarationFacts {
                zooid: shown_before.id,
                place: super::super::Place::Rest,
                model_spec: None,
                follows: prior_heads,
                launch: super::super::LaunchWish::default(),
                cover: super::super::CoverWish::default(),
                author: Some(spawner),
                declared_at: Some(crate::clock::point_now().unwrap()),
                host_label: None,
                model_label: None,
                reason: None,
                despawn: true,
                report: None,
            },
        );
        shared
            .with_authored(|writer, runtime| {
                let node = writer.key().id();
                let source = shared.open_collection_write_as(
                    writer.store(),
                    DEFAULT_SCOPE_ID,
                    &node,
                    runtime,
                )?;
                writer.commit(source, despawn_fragment)?;
                writer.store().flush()?;
                Ok(())
            })
            .unwrap();
        // Before Rank9 indexes it, despawned_since_watched returns Ok(None) cleanly and re-caches.
        assert_eq!(
            shared_spawn
                .despawned_since_watched(&launched.name, before_start, &mut watch)
                .unwrap(),
            None
        );
        assert_eq!(
            shared_spawn
                .despawned_since_watched(&launched.name, before_start, &mut watch)
                .unwrap(),
            None
        );
        assert_eq!(
            watch.hits, 2,
            "watch must cache while awaiting Rank9 update"
        );

        // Advance ONLY Rank9 (zero new Spawn source commits): ScopeWatch must invalidate
        // on the Rank9 update and immediately observe the despawn.
        shared
            .with_authored(|writer, runtime| {
                let node = writer.key().id();
                let source = shared.open_collection_read_as(
                    writer.store(),
                    DEFAULT_SCOPE_ID,
                    &node,
                    runtime,
                )?;
                let _ = writer.prepare_fact_indexes(
                    source,
                    triblespace::core::budget::Budget::SourceBytes(16 * 1024 * 1024),
                )?;
                writer.store().flush()?;
                Ok(())
            })
            .unwrap();
        assert_eq!(
            shared_spawn
                .despawned_since_watched(&launched.name, before_start, &mut watch)
                .unwrap(),
            Some(despawn_id),
            "Rank9 update alone must invalidate ScopeWatch and surface the despawn"
        );

        // Even if another unrelated unindexed foundation lands afterwards, the
        // already-indexed despawn remains immediately visible (monotone).
        shared
            .with_authored(|writer, runtime| {
                let node = writer.key().id();
                let source = shared.open_collection_write_as(
                    writer.store(),
                    DEFAULT_SCOPE_ID,
                    &node,
                    runtime,
                )?;
                writer.commit(source, entity! { metadata::name: "later-shared-commit" })?;
                writer.store().flush()?;
                Ok(())
            })
            .unwrap();
        assert_eq!(
            shared_spawn
                .despawned_since_watched(&launched.name, before_start, &mut watch)
                .unwrap(),
            Some(despawn_id),
            "already-indexed despawn must not be masked by a later unindexed commit"
        );
    }

    #[test]
    fn settle_recovers_from_transient_unindexed_spawn_foundation_and_keeps_next_context_due() {
        let f = fixture();
        let spawn = f.relaunch(|launch| launch.parent_owned = true);
        let mut request = f.request("Parent-owned resident rolling over on a shared collection.");
        request.provider = Provider::Agy;
        let launched = spawn.run(&request).unwrap();
        // Mark the agy report as cleanly ended by the context-limit hook.
        let report_json = serde_json::json!({
            "status": "ERROR",
            "error": super::super::agy::CONTEXT_LIMIT_MARKER,
        })
        .to_string();
        std::fs::write(&launched.report, format!("{report_json}\n")).unwrap();

        // Record that agy compacted the run, then commit a raw unindexed
        // foundation into Spawn right before settle().
        f.storage
            .with_authored(|writer, runtime| {
                let node = writer.key().id();
                let source = f.storage.open_collection_write_as(
                    writer.store(),
                    DEFAULT_SCOPE_ID,
                    &node,
                    runtime,
                )?;
                writer.commit(
                    source,
                    entity! { ExclusiveId::force_ref(&launched.run) @
                        metadata::tag: TAG_COMPACTED_RUN,
                    },
                )?;
                writer.commit(
                    source,
                    entity! { metadata::name: "concurrent-shared-write" },
                )?;
                writer.store().flush()?;
                Ok(())
            })
            .unwrap();
        assert!(
            spawn
                .show(&launched.name)
                .unwrap_err()
                .chain()
                .any(|cause| cause.is::<crate::storage::IncompleteAttachedRead>()),
            "strict show must see the unindexed foundation before settle"
        );

        let settled = spawn
            .settle(&SettleRequest {
                name: launched.name.clone(),
                run: launched.run,
                exit: Exit::from_systemd("exited", "0", "success"),
                report: Some(launched.report.clone()),
                usage: None,
            })
            .unwrap();
        assert!(settled.message.is_some());
        let notice = f.told(&launched.name);
        assert!(
            notice.contains("Its next context is due; the node that parented this one starts it."),
            "expected due next-context notice, got: {notice}"
        );
        assert!(
            !notice.contains("whether it is due is unknown"),
            "settle must not emit false unknown-due notice on transient unindexed foundation: {notice}"
        );
    }

    #[test]
    fn settle_still_refuses_when_spawn_foundation_blob_is_genuinely_missing() {
        let f = fixture();
        let launched = f
            .spawn
            .run(&f.request("Resident whose Spawn foundation is stranded away."))
            .unwrap();
        let away = plant_spawn(&f, |pile, source, signer| {
            crate::storage::residual_fixture::strand(
                pile,
                source,
                signer,
                entity! { metadata::name: "away-before-settle" },
            )
        });
        let err = f.settle(&launched.name, &launched).unwrap_err();
        assert!(
            err.chain()
                .any(|cause| cause.is::<crate::storage::IncompleteAttachedRead>()),
            "missing blob must still surface IncompleteAttachedRead honestly: {err:#}"
        );
        assert!(
            format!("{err:#}").contains(&away),
            "error must name the stranded foundation {away}: {err:#}"
        );
    }

    #[test]
    fn the_past_request_fixture_has_the_identity_the_queue_wrote() {
        let (_, id) = past_request(
            byte_id(1),
            Inline::new([2; 32]),
            "claude",
            Some(byte_id(3)),
            Some("h"),
            10.0,
            byte_id(4),
        );
        assert_eq!(format!("{id:x}"), "b9ade3de436243e83c480ce9e4bea691");
    }

    #[test]
    fn an_ended_request_stays_readable_with_its_run_and_its_outcomes() {
        let f = fixture();
        let asker = f.persona("agent-cc").unwrap().person;
        let (mut facts, zooid, name) =
            past_zooid("Ended long ago.", Some((byte_id(7), byte_id(8))));
        let (request, id) = past_request(
            zooid,
            other_host(),
            "codex",
            None,
            None,
            1_800_000_000.0,
            asker,
        );
        facts += request;
        let run = entity! { _ @
            metadata::tag: KIND_RUN,
            attrs::of: zooid,
            metadata::started_at: crate::clock::point(Epoch::from_unix_seconds(1_800_000_060.0)).unwrap(),
        };
        let run_id = run.root().unwrap();
        facts += run;
        facts += entity! { ExclusiveId::force_ref(&run_id) @
            attrs::request: id,
            metadata::finished_at: crate::clock::point(Epoch::from_unix_seconds(1_800_000_600.0)).unwrap(),
        };
        facts += past_outcome(id, OUTCOME_ACCEPTED, 1_800_000_050.0, None, None);
        facts += past_outcome(id, OUTCOME_RUNNING, 1_800_000_061.0, Some(run_id), None);
        facts += past_outcome(id, OUTCOME_TERMINAL, 1_800_000_601.0, Some(run_id), None);
        f.spawn.publish(facts).unwrap();

        let shown = render_show(&f.spawn.show(&name).unwrap(), false);
        for expected in [
            format!("goal: {:x}", byte_id(7)),
            format!("past request {id:x}"),
            format!("{} (testhost)", super::super::host_text(other_host())),
            format!("run {run_id:x} (ended)"),
            "accepted at 2027-01-15T08:00:50Z".to_owned(),
            format!("running at 2027-01-15T08:01:01Z, run {run_id:x}"),
            format!("task-terminal at 2027-01-15T08:10:01Z, run {run_id:x}"),
        ] {
            assert!(
                shown.contains(&expected),
                "missing {expected:?} in\n{shown}"
            );
        }
    }

    #[test]
    fn a_refused_request_stays_readable_with_its_reason_and_its_handoff() {
        let f = fixture();
        let asker = f.persona("agent-cc").unwrap().person;
        let (mut facts, zooid, name) = past_zooid("Refused long ago.", None);
        let (request, id) = past_request(
            zooid,
            other_host(),
            "claude",
            Some(byte_id(9)),
            Some("Open: the review thread."),
            1_800_000_000.0,
            asker,
        );
        facts += request;
        facts += past_outcome(
            id,
            OUTCOME_REFUSED,
            1_800_000_050.0,
            None,
            Some("a handoff needs the disclosure check"),
        );
        f.spawn.publish(facts).unwrap();

        let shown = render_show(&f.spawn.show(&name).unwrap(), false);
        for expected in [
            format!("past request {id:x}"),
            format!("{} (testhost)", super::super::host_text(other_host())),
            format!("previous run: {:x}", byte_id(9)),
            "Open: the review thread.".to_owned(),
            "refused at 2027-01-15T08:00:50Z: a handoff needs the disclosure check".to_owned(),
            "no runs".to_owned(),
        ] {
            assert!(
                shown.contains(&expected),
                "missing {expected:?} in\n{shown}"
            );
        }
    }

    #[test]
    fn a_request_nobody_answered_is_history_and_not_work_waiting() {
        let f = fixture();
        let asker = f.persona("agent-cc").unwrap().person;
        let (mut facts, zooid, name) = past_zooid("Never started.", Some((byte_id(7), byte_id(8))));
        let (request, id) = past_request(
            zooid,
            other_host(),
            "claude",
            None,
            None,
            1_800_000_000.0,
            asker,
        );
        facts += request;
        f.spawn.publish(facts).unwrap();

        let shown = render_show(&f.spawn.show(&name).unwrap(), false);
        for expected in [
            format!("goal: {:x}", byte_id(7)),
            format!("past request {id:x}"),
            format!("{} (testhost)", super::super::host_text(other_host())),
            "no outcome recorded".to_owned(),
            "no runs".to_owned(),
        ] {
            assert!(
                shown.contains(&expected),
                "missing {expected:?} in\n{shown}"
            );
        }
        assert!(
            render_list(&f.spawn.list().unwrap()).contains(&format!("{name}  runs 0")),
            "the zooid is still listed"
        );
        let colony = super::super::render_colony(
            &f.spawn
                .colony(&super::super::ColonyOptions::default())
                .unwrap(),
        );
        assert!(
            !colony.contains(&format!("{id:x}")) && !colony.contains("request"),
            "an old request is not work waiting:\n{colony}"
        );
    }

    /// A fake local executor in the fixture's directory: it reads the prompt
    /// on stdin, leaves the words it was given beside the report, and then
    /// does what `body` says with the report path in `$1`.
    fn local_executor(f: &Fixture, file: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt as _;
        let path = f.directory.path().join(file);
        std::fs::write(
            &path,
            format!("#!/bin/sh\nwc -c > \"$1.stdin\"\necho \"$@\" > \"$1.args\"\n{body}\n"),
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// Run a launched zooid's unit script as systemd would, without systemd,
    /// and settle it with the exit it had.
    fn run_unit_and_settle(f: &Fixture, spawn: &Spawn, launched: &Launched) -> RunView {
        let status = std::process::Command::new("/bin/bash")
            .arg(launched.report.with_extension("sh"))
            .current_dir(f.directory.path().join("lane"))
            .env_clear()
            .env("HOME", f.directory.path())
            .status()
            .unwrap();
        let code = status.code().unwrap().to_string();
        let result = if status.success() {
            "success"
        } else {
            "exit-code"
        };
        spawn
            .settle(&SettleRequest {
                name: launched.name.clone(),
                run: launched.run,
                exit: Exit::from_systemd("exited", &code, result),
                report: Some(launched.report.clone()),
                usage: None,
            })
            .unwrap();
        spawn.show(&launched.name).unwrap().runs.remove(0)
    }

    fn local_request(f: &Fixture, brief: &str) -> RunRequest {
        let mut request = f.request(brief);
        request.provider = Provider::Local;
        request
    }

    /// A local run launched with a trivial executor whose template names the
    /// message file, settled directly with `exit`. `message` is what the
    /// message file holds at settlement; `None` leaves no file at all.
    fn settle_local(
        f: &Fixture,
        brief: &str,
        exit: Exit,
        message: Option<&[u8]>,
    ) -> (Spawn, Launched, Settled) {
        let executor = local_executor(f, "local-settle", "true");
        let spawn = f.relaunch(|launch| {
            launch.local =
                Some(parse_local_executor(&format!("{} {{message}}", executor.display())).unwrap())
        });
        let launched = spawn.run(&local_request(f, brief)).unwrap();
        if let Some(bytes) = message {
            std::fs::write(&launched.report, bytes).unwrap();
        }
        let settled = spawn
            .settle(&SettleRequest {
                name: launched.name.clone(),
                run: launched.run,
                exit,
                report: Some(launched.report.clone()),
                usage: None,
            })
            .unwrap();
        (spawn, launched, settled)
    }

    /// The newest run of a launched zooid.
    fn newest_run(spawn: &Spawn, launched: &Launched) -> RunView {
        spawn.show(&launched.name).unwrap().runs.pop().unwrap()
    }

    #[test]
    fn a_local_run_that_leaves_no_message_file_ends_by_its_exit_with_no_message() {
        let f = fixture();
        let exit = Exit::from_systemd("exited", "0", "success");
        let (spawn, launched, settled) = settle_local(&f, "No message.", exit, None);
        assert!(!launched.report.exists());
        assert_eq!(settled.report, None);
        let run = newest_run(&spawn, &launched);
        assert_eq!(run.exit_code, [0]);
        assert_eq!(run.result, ["success"], "only systemd's own result");
        assert!(run.report.is_empty());
        assert!(run.report_text.is_none());
        assert!(run.settle_failure.is_empty(), "{:?}", run.settle_failure);
        assert!(ended_clean(&run, true));
        assert_eq!(describe_end(&run), "exit 0");
        let told = f.told(&launched.name);
        assert!(
            told.contains("finished, exit 0, no closing message."),
            "{told}"
        );
        assert!(!told.contains("report"), "{told}");
        assert!(!f.persona(&launched.name).unwrap().retired);
    }

    #[test]
    fn an_empty_message_file_is_no_message_and_no_failure() {
        let f = fixture();
        let exit = Exit::from_systemd("exited", "0", "success");
        let (spawn, launched, settled) = settle_local(&f, "Empty message.", exit, Some(&b""[..]));
        assert!(launched.report.exists());
        assert_eq!(settled.report, None);
        let run = newest_run(&spawn, &launched);
        assert!(run.report.is_empty());
        assert_eq!(run.result, ["success"]);
        assert!(ended_clean(&run, true));
        assert_eq!(describe_end(&run), "exit 0");
        let told = f.told(&launched.name);
        assert!(told.contains("no closing message"), "{told}");
    }

    #[test]
    fn a_closing_message_is_recorded_byte_for_byte_and_shown_to_the_spawner() {
        let f = fixture();
        // Leading and trailing whitespace, blank lines and non-ASCII text
        // all survive: nothing is trimmed or normalized.
        let words = "  done.\n\nNotes are on the goal. \u{00fc}ber \u{2713}\n\n";
        let exit = Exit::from_systemd("exited", "0", "success");
        let (spawn, launched, settled) =
            settle_local(&f, "With a message.", exit, Some(words.as_bytes()));
        let run = newest_run(&spawn, &launched);
        assert_eq!(run.report_text.as_deref(), Some(words));
        assert_eq!(run.report.len(), 1);
        assert_eq!(settled.report, Some(run.report[0]));
        assert_eq!(run.result, ["success"]);
        assert!(ended_clean(&run, true));
        let told = f.told(&launched.name);
        assert!(
            told.contains(&format!(
                "finished, exit 0, closing message {}.",
                super::super::handle_text(run.report[0])
            )),
            "{told}"
        );
        assert!(!told.contains("partial"), "{told}");
    }

    #[test]
    fn a_local_run_that_exits_badly_fails_by_its_exit_and_keeps_its_partial_words() {
        let f = fixture();
        let exit = Exit::from_systemd("exited", "3", "exit-code");
        let (spawn, launched, _) = settle_local(&f, "Fails.", exit, Some(&b"half\n"[..]));
        let run = newest_run(&spawn, &launched);
        assert_eq!(run.exit_code, [3]);
        assert!(!ended_clean(&run, true));
        assert_eq!(describe_end(&run), "exit 3");
        assert_eq!(run.report_text.as_deref(), Some("half\n"));
        assert_eq!(run.result, ["exit-code"]);
        let told = f.told(&launched.name);
        assert!(
            told.contains("finished, exit 3, closing message blake3:"),
            "{told}"
        );
        assert!(
            told.contains("(partial: the run did not end cleanly)"),
            "{told}"
        );
    }

    #[test]
    fn a_local_run_that_ends_cleanly_on_its_runtime_limit_is_noted_not_failed() {
        let f = fixture();
        let exit = Exit::from_systemd("exited", "0", super::super::TIMEOUT_RESULT);
        let (spawn, launched, _) = settle_local(&f, "Timed out.", exit, Some(&b"almost\n"[..]));
        let run = newest_run(&spawn, &launched);
        assert_eq!(run.result, [super::super::TIMEOUT_RESULT]);
        // The limit interrupts her (SIGINT) and exit 0 is Drive's teardown.
        assert!(
            ended_clean(&run, true),
            "exit 0 after the limit's interrupt is her ordinary end"
        );
        assert!(
            !ended_clean(&run, false),
            "a hosted run on its limit did not finish"
        );
        assert_eq!(
            describe_end(&run),
            format!("exit 0, {}", super::super::RUNTIME_LIMIT_NOTE)
        );
        assert_eq!(run.report_text.as_deref(), Some("almost\n"));
        let told = f.told(&launched.name);
        assert!(told.contains(super::super::RUNTIME_LIMIT_NOTE), "{told}");
        assert!(
            !told.contains("(partial: the run did not end cleanly)"),
            "{told}"
        );
    }

    #[test]
    fn settling_a_local_run_again_changes_nothing_it_recorded() {
        let f = fixture();
        let exit = Exit::from_systemd("exited", "0", "success");
        let (spawn, launched, first) = settle_local(&f, "Twice.", exit, Some(&b"done"[..]));
        assert!(!first.already_ended && !first.already_messaged);
        let before = newest_run(&spawn, &launched);
        // The second settlement reads the earlier one back: what the file
        // says now plays no part, and neither does a different exit.
        std::fs::write(&launched.report, "something else").unwrap();
        let again = spawn
            .settle(&SettleRequest {
                name: launched.name.clone(),
                run: launched.run,
                exit: Exit::from_systemd("exited", "1", "exit-code"),
                report: Some(launched.report.clone()),
                usage: None,
            })
            .unwrap();
        assert!(again.already_ended && again.already_messaged);
        assert_eq!(again.message, first.message);
        assert_eq!(again.report, first.report);
        let after = newest_run(&spawn, &launched);
        assert_eq!(after.finished, before.finished);
        assert_eq!(after.exit_code, [0]);
        assert_eq!(after.result, ["success"]);
        assert_eq!(after.report, before.report);
        assert_eq!(after.report_text.as_deref(), Some("done"));
        assert_eq!(after.message, before.message);
        assert!(ended_clean(&after, true));
        assert_eq!(f.inbox().len(), 1);
    }

    #[test]
    fn a_hosted_run_that_exits_0_without_a_report_keeps_its_meaning() {
        let f = fixture();
        let launched = f.spawn.run(&f.request("Hosted, no report.")).unwrap();
        f.spawn
            .settle(&SettleRequest {
                name: launched.name.clone(),
                run: launched.run,
                exit: Exit::from_systemd("exited", "0", "success"),
                report: Some(launched.report.clone()),
                usage: None,
            })
            .unwrap();
        let run = &f.spawn.show(&launched.name).unwrap().runs[0];
        assert!(run.report.is_empty());
        assert!(ended_clean(run, true));
        assert_eq!(describe_end(run), "exit 0");
    }

    #[test]
    fn a_local_executor_gets_the_brief_without_the_wake_and_who_sent_it() {
        let f = fixture();
        let executor = local_executor(
            &f,
            "local-brief",
            r#"printf %s "$SPAWN_BRIEF_TOPIC" > "$1.topic""#,
        );
        let spawn = f.relaunch(|launch| {
            launch.local = Some(
                parse_local_executor(&format!(
                    "{} {{message}} --brief {{brief}} --spawner {{spawner}} --name {{name}}",
                    executor.display()
                ))
                .unwrap(),
            )
        });
        // Preserve shell metacharacters and end on a UTF-8 boundary.
        let task = format!("Check '$HOME' and $(echo x) 🐈\n{}", "é".repeat(160));
        let launched = spawn.run(&local_request(&f, &task)).unwrap();
        run_unit_and_settle(&f, &spawn, &launched);
        let brief = launched.report.with_extension("brief");
        let args = std::fs::read_to_string(launched.report.with_extension("report.args")).unwrap();
        assert_eq!(
            args.trim(),
            format!(
                "{} --brief {} --spawner agent-cc --name {}",
                launched.report.display(),
                brief.display(),
                launched.name
            )
        );
        // Who she is and the brief, exactly; the wake only in the prompt.
        let text = std::fs::read_to_string(&brief).unwrap();
        assert_eq!(
            text,
            super::super::assemble_brief(
                &super::super::preamble(&launched.name, "agent-cc", true, false, false, None),
                &task
            )
        );
        let (assigned, handle, topic, workspace): (PathBuf, String, String, Option<String>) =
            serde_json::from_slice(
                &std::fs::read(launched.report.with_extension("report.topic")).unwrap(),
            )
            .unwrap();
        assert_eq!(assigned, brief);
        assert_eq!(workspace, None);
        assert_eq!(
            handle,
            super::super::handle_text(super::super::text_handle(&text))
        );
        assert_eq!(topic, super::super::about(&task));
        assert!(topic.len() < task.len());
        let prompt = std::fs::read_to_string(launched.report.with_extension("prompt")).unwrap();
        assert!(prompt.starts_with(&format!("# Wake\n\nSTUB-WAKE about {topic}\n")));
        assert!(
            prompt.starts_with("# Wake\n\n") && prompt.ends_with(&text),
            "{prompt}"
        );
        assert!(!text.contains("# Wake"));
        // And a local unit is stopped by interrupting it, a hosted one is not.
        spawn.run(&f.request("Hosted.")).unwrap();
        let started = f.launcher.started.lock().unwrap().clone();
        let stop = |spec: &UnitSpec| {
            let args = spec.systemd_run_args();
            ["KillSignal=SIGINT", "KillMode=mixed"]
                .map(|property| args.iter().any(|arg| arg == property))
        };
        assert_eq!(stop(&started[0]), [true, true]);
        assert_eq!(stop(&started[1]), [false, false]);
        // And only a local unit delegates a cgroup for its shell sandbox,
        // each property after its own -p and before the command.
        let delegation = |spec: &UnitSpec| {
            let args = spec.systemd_run_args();
            let command = args.iter().position(|arg| arg == "--").unwrap();
            ["Delegate=cpu memory pids", "DelegateSubgroup=supervisor"].map(|property| {
                args.iter()
                    .position(|arg| arg == property)
                    .is_some_and(|at| at < command && args[at - 1] == "-p")
            })
        };
        assert_eq!(delegation(&started[0]), [true, true]);
        assert_eq!(delegation(&started[1]), [false, false]);
    }

    #[test]
    fn a_local_zooid_runs_the_hosts_executor_and_its_message_file_is_the_closing_message() {
        let f = fixture();
        let executor = local_executor(&f, "local-ok", "printf 'local words\\n' > \"$1\"");
        let spawn = f.relaunch(|launch| {
            launch.local = Some(
                parse_local_executor(&format!(
                    "{} {{message}} --name={{name}} --effort {{effort}} --prompt {{prompt}} \
                     --mcp {{script}}",
                    executor.display()
                ))
                .unwrap(),
            )
        });
        let launched = spawn.run(&local_request(&f, "Local work.")).unwrap();
        assert_eq!(launched.provider, Provider::Local);
        assert_eq!(launched.model, None);
        assert!(launched
            .model_unset
            .as_deref()
            .unwrap()
            .contains("SPAWN_LOCAL_EXECUTOR"));
        let script = f.script(0);
        assert!(!script.contains("claude"), "{script}");
        // The message is the executor's file, never its stdout.
        assert!(
            !script.contains(&format!("> {}", launched.report.display())),
            "{script}"
        );

        let run = run_unit_and_settle(&f, &spawn, &launched);
        assert_eq!(run.exit_code, [0]);
        assert_eq!(run.report_text.as_deref(), Some("local words\n"));
        let args = std::fs::read_to_string(launched.report.with_extension("report.args")).unwrap();
        let sh = launched.report.with_extension("sh");
        let prompt = launched.report.with_extension("prompt");
        assert_eq!(
            args.trim(),
            format!(
                "{} --name={} --effort high --prompt {} --mcp {}",
                launched.report.display(),
                launched.name,
                prompt.display(),
                sh.display()
            )
        );
        // The prompt arrived on stdin too, whole.
        let stdin =
            std::fs::read_to_string(launched.report.with_extension("report.stdin")).unwrap();
        assert_eq!(
            stdin.trim().parse::<u64>().unwrap(),
            std::fs::metadata(&prompt).unwrap().len()
        );
        let told = f.told(&launched.name);
        assert!(
            told.contains("finished, exit 0, closing message blake3:"),
            "{told}"
        );
        assert!(!told.contains("partial"), "{told}");
    }

    #[test]
    fn a_local_executor_that_fails_is_recorded_as_failed_and_nothing_else_runs() {
        let f = fixture();
        let executor = local_executor(&f, "local-fail", "echo 'out of memory' > \"$1\"; exit 3");
        let spawn = f.relaunch(|launch| {
            launch.local =
                Some(parse_local_executor(&format!("{} {{message}}", executor.display())).unwrap())
        });
        let launched = spawn
            .run(&local_request(&f, "Failing local work."))
            .unwrap();
        let run = run_unit_and_settle(&f, &spawn, &launched);
        assert_eq!(run.exit_code, [3]);
        assert_eq!(describe_end(&run), "exit 3");
        assert_eq!(run.report_text.as_deref(), Some("out of memory\n"));
        // One unit, the local one; no hosted retry.
        assert_eq!(f.launcher.started.lock().unwrap().len(), 1);
        assert!(!f
            .script(0)
            .contains(&f.spawn.launch.claude.display().to_string()));
        assert_eq!(spawn.show(&launched.name).unwrap().runs.len(), 1);
    }

    #[test]
    fn a_local_executor_that_writes_no_message_settles_clean_with_none() {
        let f = fixture();
        let executor = local_executor(&f, "local-silent", "echo 'stdout is not the message'");
        let spawn = f.relaunch(|launch| {
            launch.local =
                Some(parse_local_executor(&format!("{} {{message}}", executor.display())).unwrap())
        });
        let launched = spawn.run(&local_request(&f, "Silent local work.")).unwrap();
        let run = run_unit_and_settle(&f, &spawn, &launched);
        assert_eq!(run.exit_code, [0]);
        assert!(run.report.is_empty());
        assert!(run.report_text.is_none());
        assert!(ended_clean(&run, true));
        let told = f.told(&launched.name);
        assert!(told.contains("no closing message"), "{told}");
    }

    #[test]
    fn a_local_memory_limit_leaves_the_hosted_limit_alone() {
        let f = fixture();
        let executor = local_executor(&f, "local-memory", "true");
        let spawn = f.relaunch(|launch| {
            launch.local = Some(parse_local_executor(executor.to_str().unwrap()).unwrap());
            launch
                .override_from(|name| (name == "SPAWN_LOCAL_MEMORY_MAX").then(|| "48G".into()))
                .unwrap();
        });
        spawn
            .run(&local_request(&f, "Named local memory limit."))
            .unwrap();
        spawn.run(&f.request("Hosted keeps the default.")).unwrap();
        let started = f.launcher.started.lock().unwrap();
        assert_eq!(started[0].memory_max, "48G");
        assert_eq!(started[1].memory_max, "24G");
    }

    #[test]
    fn a_local_template_gets_the_runtime_limit_it_names() {
        let f = fixture();
        let executor = local_executor(&f, "local-runtime", "printf 'ok' > \"$1\"");
        let spawn = f.relaunch(|launch| {
            launch.local = Some(
                parse_local_executor(&format!(
                    "{} {{message}} --runtime {{runtime}} --deadline-of={{runtime}}s",
                    executor.display()
                ))
                .unwrap(),
            );
            launch.local_max_runtime = Some(90);
        });
        let launched = spawn.run(&local_request(&f, "Runtime named.")).unwrap();
        assert_eq!(f.launcher.started.lock().unwrap()[0].runtime_max, Some(90));
        let run = run_unit_and_settle(&f, &spawn, &launched);
        assert_eq!(run.exit_code, [0]);
        let args = std::fs::read_to_string(launched.report.with_extension("report.args")).unwrap();
        assert_eq!(
            args.trim(),
            format!(
                "{} --runtime 90 --deadline-of=90s",
                launched.report.display()
            )
        );
    }

    /// Publish archive facts into the fixture's archive collection, as a
    /// native Drive writes them.
    fn publish_archive(f: &Fixture, facts: Fragment) {
        f.storage
            .with_store(|pile, signer, runtime| {
                let collection = f.storage.open_collection_write(
                    pile,
                    crate::schemas::blockdag::DEFAULT_SCOPE_ID,
                    signer.verifying_key(),
                    runtime,
                )?;
                pile.commit(collection, signer, facts)?;
                runtime.block_on(crate::storage::ensure_downstream(pile, collection, signer))?;
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn a_local_template_naming_resume_continues_the_zooids_archived_history() {
        use crate::spawn::continuation::tests::{ctx, Archive};
        let f = fixture();
        let spawn = f.relaunch(|launch| {
            launch.local =
                Some(parse_local_executor("/opt/drive/zooid {message} --resume={resume}").unwrap())
        });
        // Someone else's history is in the archive; this zooid has none yet.
        let mut archive = Archive::default();
        let other = ctx();
        archive.named(other, "zooid-someone-else");
        let foreign = archive.chain(None, other, 3);
        publish_archive(&f, archive.facts.clone());
        let first = spawn.run(&local_request(&f, "Lives twice.")).unwrap();
        assert_eq!(first.resumes, None);
        let script = f.script(0);
        assert!(
            script.split_whitespace().any(|word| word == "--resume="),
            "{script}"
        );
        assert!(!script.contains(&format!("{foreign:x}")), "{script}");
        assert!(newest_run(&spawn, &first).resumes.is_empty());
        spawn
            .settle(&SettleRequest {
                name: first.name.clone(),
                run: first.run,
                exit: Exit::from_systemd("exited", "0", "success"),
                report: Some(first.report.clone()),
                usage: None,
            })
            .unwrap();

        // Its first context is archived, then it runs again.
        let mut archive = Archive::default();
        let lived = ctx();
        archive.named(lived, &first.name);
        let tail = archive.chain(None, lived, 4);
        publish_archive(&f, archive.facts);
        set_unit(&f, "inactive");
        let again = spawn.run(&local_request(&f, "Lives twice.")).unwrap();
        assert_eq!(again.name, first.name);
        let script = f.script(1);
        let word = format!("--resume={tail:x}");
        assert!(script.split_whitespace().any(|w| w == word), "{script}");
        // A first context continued is not a next context: no author is preferred.
        assert!(!script.contains("SPAWN_PREFERRED_AUTHOR"), "{script}");
        let view = spawn.show(&first.name).unwrap();
        let resumed: Vec<_> = view
            .runs
            .iter()
            .flat_map(|run| run.resumes.clone())
            .collect();
        assert_eq!(resumed, [tail]);
    }

    /// A next context of a local zooid starts fresh, even when its predecessor's
    /// history is archived under the same name: `{resume}` is for the same
    /// context continued, never for the context after it. Its first input tells it
    /// its previous context, exactly as a hosted next context is told, and the
    /// executor is told whose work its wake prefers. A first context is told
    /// neither.
    #[test]
    fn a_local_next_context_starts_fresh_told_its_previous_context_and_its_author() {
        use crate::spawn::continuation::tests::{ctx, Archive};
        let f = fixture();
        let spawn = f.relaunch(|launch| {
            launch.local = Some(
                parse_local_executor(
                    "/opt/drive/zooid {message} --brief {brief} --resume={resume}",
                )
                .unwrap(),
            )
        });
        let first = spawn.run(&local_request(&f, "Lives twice.")).unwrap();
        let first_script = f.script(0);
        assert!(
            !first_script.contains("SPAWN_PREFERRED_AUTHOR"),
            "{first_script}"
        );
        let first_brief = std::fs::read_to_string(first.report.with_extension("brief")).unwrap();
        assert!(
            !first_brief.contains("## Your previous context"),
            "{first_brief}"
        );
        spawn
            .settle(&SettleRequest {
                name: first.name.clone(),
                run: first.run,
                exit: Exit::from_systemd("exited", "0", "success"),
                report: Some(first.report.clone()),
                usage: None,
            })
            .unwrap();
        // The first context is archived under the zooid's name.
        let mut archive = Archive::default();
        let lived = ctx();
        archive.named(lived, &first.name);
        let tail = archive.chain(None, lived, 4);
        publish_archive(&f, archive.facts);
        set_unit(&f, "inactive");

        let mut request = local_request(&f, "Lives twice.");
        request.zooid = ZooidWish {
            name: Some(first.name.clone()),
            resident: false,
            previous_context: Some(first.run),
            declare: None,
            realising: None,
            first_only: false,
            occurrence: None,
            provider_switch: None,
            account: None,
        };
        let next = spawn.run(&request).unwrap();
        assert_eq!(next.name, first.name);
        assert_eq!(next.resumes, None);
        let script = f.script(1);
        assert!(
            script.split_whitespace().any(|word| word == "--resume="),
            "{script}"
        );
        assert!(!script.contains(&format!("{tail:x}")), "{script}");
        assert!(newest_run(&spawn, &next).resumes.is_empty());
        let persona = f.persona(&first.name).unwrap().person;
        assert!(
            script.contains(&format!("export SPAWN_PREFERRED_AUTHOR={persona:x}\n")),
            "{script}"
        );
        let brief = std::fs::read_to_string(next.report.with_extension("brief")).unwrap();
        // A native context's history is where its zooid's archived history
        // ends: the successor has not written yet, so that is its
        // predecessor's tail.
        let previous = super::super::PreviousContext {
            name: first.name.clone(),
            run: first.run,
            locators: vec![format!("zooid/{}", first.name)],
            tail: Some(tail),
            lived: context_span(&spawn.show(&first.name).unwrap(), first.run),
            journal: super::super::JournalStop::None,
            waiting: super::super::Waiting::messages(Vec::new()),
            provider_switch: None,
            host_stopped: false,
        };
        assert_eq!(
            brief,
            super::super::assemble_brief(
                &super::super::preamble(
                    &first.name,
                    "agent-cc",
                    true,
                    false,
                    false,
                    Some(&previous)
                ),
                "Lives twice."
            )
        );
        assert!(
            brief.contains(&super::super::previous_context_text(&previous)),
            "{brief}"
        );
        assert!(
            brief.contains(&format!("in the Archive as `zooid/{}`", first.name)),
            "{brief}"
        );

        assert_eq!(newest_run(&spawn, &next).previous_context, [first.run]);

        let interrupted = |launched: &Launched| {
            spawn
                .settle(&SettleRequest {
                    name: launched.name.clone(),
                    run: launched.run,
                    exit: Exit::from_systemd("killed", "9", "signal"),
                    report: Some(launched.report.clone()),
                    usage: None,
                })
                .unwrap()
        };
        // Interrupted before it archived anything: the zooid's history still
        // ends at its predecessor's end, so a relaunch has nothing of this
        // context to resume. It starts the same next context again, fresh, never
        // into the context before it.
        interrupted(&next);
        set_unit(&f, "inactive");
        let mut request = local_request(&f, "Lives twice.");
        request.zooid.name = Some(first.name.clone());
        let fresh = spawn.run(&request).unwrap();
        assert_eq!(fresh.resumes, None);
        let script = f.script(2);
        assert!(
            script.split_whitespace().any(|word| word == "--resume="),
            "{script}"
        );
        assert!(!script.contains(&format!("{tail:x}")), "{script}");
        assert!(
            script.contains(&format!("export SPAWN_PREFERRED_AUTHOR={persona:x}\n")),
            "{script}"
        );
        assert_eq!(
            std::fs::read_to_string(fresh.report.with_extension("brief")).unwrap(),
            brief
        );
        assert_eq!(newest_run(&spawn, &fresh).previous_context, [first.run]);

        // It lives a little and is interrupted again; relaunching that same
        // context continues it, and it is still a next context: its wake goes on
        // preferring its own writing. (How a fresh native context's history
        // relates to its predecessor's is Drive's; here it descends from it,
        // which the archive reads as one history.)
        interrupted(&fresh);
        set_unit(&f, "inactive");
        let mut archive = Archive::default();
        let second = ctx();
        archive.named(second, &first.name);
        let resumed_tail = archive.chain(Some(tail), second, 3);
        publish_archive(&f, archive.facts);
        let again = spawn.run(&request).unwrap();
        assert_eq!(again.resumes, Some(resumed_tail));
        let script = f.script(3);
        let word = format!("--resume={resumed_tail:x}");
        assert!(script.split_whitespace().any(|w| w == word), "{script}");
        assert!(
            script.contains(&format!("export SPAWN_PREFERRED_AUTHOR={persona:x}\n")),
            "{script}"
        );
    }

    /// A local next context starts fresh, so the history it archives does not
    /// descend from its predecessor's. Interrupted once it has archived
    /// something, a relaunch resumes that context's own tail: the predecessor's
    /// end, recorded when the context began, is behind it, not a second tail.
    #[test]
    fn an_interrupted_local_next_context_that_archived_resumes_its_own_tail() {
        use crate::spawn::continuation::tests::{ctx, Archive};
        let f = fixture();
        let spawn = f.relaunch(|launch| {
            launch.local = Some(
                parse_local_executor(
                    "/opt/drive/zooid {message} --brief {brief} --resume={resume}",
                )
                .unwrap(),
            )
        });
        let first = spawn.run(&local_request(&f, "Lives twice.")).unwrap();
        spawn
            .settle(&SettleRequest {
                name: first.name.clone(),
                run: first.run,
                exit: Exit::from_systemd("exited", "0", "success"),
                report: Some(first.report.clone()),
                usage: None,
            })
            .unwrap();
        let mut archive = Archive::default();
        let lived = ctx();
        archive.named(lived, &first.name);
        let tail = archive.chain(None, lived, 4);
        publish_archive(&f, archive.facts.clone());
        set_unit(&f, "inactive");

        let mut request = local_request(&f, "Lives twice.");
        request.zooid = ZooidWish {
            name: Some(first.name.clone()),
            resident: false,
            previous_context: Some(first.run),
            declare: None,
            realising: None,
            first_only: false,
            occurrence: None,
            provider_switch: None,
            account: None,
        };
        let next = spawn.run(&request).unwrap();
        assert_eq!(newest_run(&spawn, &next).predecessor_end, [tail]);
        // It lives: a fresh history of its own, not descending from its
        // predecessor's, as a fresh native wake is. (The same scratch
        // archive, emptied, so its moments are new ones: a fresh one would
        // count again from 1 and rebuild the predecessor's first nodes.)
        archive.facts = Fragment::empty();
        let own = ctx();
        archive.named(own, &first.name);
        let own_tail = archive.chain(None, own, 3);
        publish_archive(&f, archive.facts);
        spawn
            .settle(&SettleRequest {
                name: next.name.clone(),
                run: next.run,
                exit: Exit::from_systemd("killed", "9", "signal"),
                report: Some(next.report.clone()),
                usage: None,
            })
            .unwrap();
        set_unit(&f, "inactive");
        let mut request = local_request(&f, "Lives twice.");
        request.zooid.name = Some(first.name.clone());
        let again = spawn.run(&request).unwrap();
        assert_eq!(again.resumes, Some(own_tail));
        let script = f.script(2);
        let word = format!("--resume={own_tail:x}");
        assert!(script.split_whitespace().any(|w| w == word), "{script}");
        let persona = f.persona(&first.name).unwrap().person;
        assert!(
            script.contains(&format!("export SPAWN_PREFERRED_AUTHOR={persona:x}\n")),
            "a resumed next context is still a next context: {script}"
        );
    }

    /// The journal budget a local run's cover records is the one its
    /// executor is given, so the recorded sizing and what the executor's own
    /// wake selection receives agree. A launch that sized no cover exports
    /// none, and the executor keeps its host's default.
    #[test]
    fn a_local_run_exports_the_journal_budget_its_cover_records() {
        let renderer = filled(1_000);
        let f = fixture_rendering(renderer);
        let spawn = f.relaunch(|launch| {
            launch.local =
                Some(parse_local_executor("/opt/drive/zooid {message} --brief {brief}").unwrap())
        });
        let mut request = local_request(&f, "Sized.");
        request.cover = CoverWish {
            percent: Some(20.0),
            window: Some(100_000),
        };
        let launched = spawn.run(&request).unwrap();
        let budget = launched.cover.as_ref().unwrap().memory_budget;
        assert!(budget > 0);
        let script = f.script(0);
        assert!(
            script.contains(&format!("export SPAWN_MEMORY_CHARS={budget}\n")),
            "{script}"
        );
        set_unit(&f, "inactive");
        let plain = spawn.run(&local_request(&f, "Unsized.")).unwrap();
        assert!(plain.cover.is_none());
        assert!(
            !f.script(1).contains("SPAWN_MEMORY_CHARS"),
            "{}",
            f.script(1)
        );
    }

    /// A local zooid is told it may despawn, as a hosted one is.
    #[test]
    fn a_local_zooid_is_told_it_may_despawn() {
        let text = super::super::preamble("z", "agent-cc", true, false, false, None);
        assert!(
            text.contains("`zooid_despawn` (name and persona z)"),
            "{text}"
        );
        assert!(text.contains("a report is never required"), "{text}");
    }

    #[test]
    fn a_local_launch_whose_archive_cannot_say_where_the_zooid_ends_starts_nothing() {
        use crate::spawn::continuation::tests::{ctx, Archive};
        let f = fixture();
        let spawn = f.relaunch(|launch| {
            launch.local = Some(parse_local_executor("/opt/drive/zooid --resume={resume}").unwrap())
        });
        let first = spawn.run(&local_request(&f, "Diverged.")).unwrap();
        spawn
            .settle(&SettleRequest {
                name: first.name.clone(),
                run: first.run,
                exit: Exit::from_systemd("exited", "0", "success"),
                report: Some(first.report.clone()),
                usage: None,
            })
            .unwrap();
        // Two contexts of the zooid whose tails neither continue the other.
        let mut archive = Archive::default();
        let (one, two) = (ctx(), ctx());
        archive.named(one, &first.name);
        archive.named(two, &first.name);
        archive.chain(None, one, 2);
        archive.chain(None, two, 2);
        publish_archive(&f, archive.facts);
        set_unit(&f, "inactive");
        let error = format!(
            "{:#}",
            spawn.run(&local_request(&f, "Diverged.")).unwrap_err()
        );
        assert!(
            error.contains("diverges") && error.contains(&first.name),
            "{error}"
        );
        assert_eq!(
            f.launcher.started.lock().unwrap().len(),
            1,
            "nothing else started"
        );
    }

    #[test]
    fn a_template_naming_runtime_without_a_limit_starts_nothing() {
        let f = fixture();
        let spawn = f.relaunch(|launch| {
            launch.local = Some(parse_local_executor("/opt/local {message} {runtime}").unwrap());
            launch.local_max_runtime = None;
        });
        let error = spawn
            .run(&local_request(&f, "Runtime named, none set."))
            .unwrap_err()
            .to_string();
        assert!(error.contains("SPAWN_LOCAL_MAX_RUNTIME"), "{error}");
        assert!(f.launcher.started.lock().unwrap().is_empty());
    }

    #[test]
    fn only_a_local_unit_gets_the_runtime_limit() {
        let f = fixture();
        let spawn = f.relaunch(|launch| {
            launch.local = Some(parse_local_executor("/opt/local {message}").unwrap());
            launch.local_max_runtime = Some(7);
        });
        spawn.run(&f.request("Hosted, unlimited.")).unwrap();
        spawn.run(&local_request(&f, "Local, limited.")).unwrap();
        let started = f.launcher.started.lock().unwrap().clone();
        assert_eq!(started[0].runtime_max, None);
        assert!(!started[0]
            .systemd_run_args()
            .iter()
            .any(|arg| arg.starts_with("RuntimeMaxSec")));
        assert_eq!(started[1].runtime_max, Some(7));
        let args = started[1].systemd_run_args();
        let at = args
            .iter()
            .position(|arg| arg == "RuntimeMaxSec=7")
            .unwrap();
        assert_eq!(args[at - 1], "-p");
        assert!(at < args.iter().position(|arg| arg == "--").unwrap());
    }

    /// The runtime limit through real systemd: the limit interrupts a local
    /// unit's main process with SIGINT. An executor that sleeps past a
    /// two-second limit dies of it and settles as a failure; one that tears
    /// down on the interrupt, as Drive does, writes its message and exits 0,
    /// and settles as a normal end noted as the limit. Skipped where no
    /// systemd user manager answers.
    #[test]
    fn a_local_unit_is_interrupted_at_its_runtime_limit_and_a_teardown_ends_cleanly() {
        let reachable = std::process::Command::new("systemctl")
            .args(["--user", "show-environment"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        if !reachable {
            eprintln!("skipped: no systemd user manager here");
            return;
        }
        let f = fixture();
        // settlement's command, found on the unit's PATH: it leaves its
        // arguments for the test to settle with.
        let settle = f.directory.path().join("bin").join("zooid");
        std::fs::write(
            &settle,
            "#!/bin/sh\necho \"$@\" > \"$(dirname \"$0\")/../settle-$2.args\"\n",
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&settle, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let sleeper = local_executor(&f, "local-sleep", "exec sleep 60");
        let catcher = local_executor(
            &f,
            "local-catch",
            "trap 'echo partial > \"$1\"; exit 0' INT\nsleep 60 &\nwait",
        );
        let real = |executor: &Path| {
            let mut launch = f.spawn.launch.clone();
            launch.local =
                Some(parse_local_executor(&format!("{} {{message}}", executor.display())).unwrap());
            launch.local_max_runtime = Some(2);
            Spawn::new(f.storage.clone(), launch).with_renderer(Arc::new(StubRenderer::default()))
        };
        // The fixture's directory makes the brief, and so the unit, unique.
        let tag = f.directory.path().display().to_string();
        let (sleeping, catching) = (real(&sleeper), real(&catcher));
        let slept = sleeping
            .run(&local_request(&f, &format!("Sleep past the limit {tag}.")))
            .unwrap();
        let caught = catching
            .run(&local_request(&f, &format!("Catch the limit {tag}.")))
            .unwrap();
        for (spawn, launched, report) in [
            (&sleeping, &slept, None),
            (&catching, &caught, Some("partial\n")),
        ] {
            let args = f
                .directory
                .path()
                .join(format!("settle-{}.args", launched.name));
            let deadline = std::time::Instant::now() + Duration::from_secs(60);
            while !args.exists() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "{} never settled",
                    launched.unit
                );
                std::thread::sleep(Duration::from_millis(200));
            }
            std::thread::sleep(Duration::from_millis(200));
            let args = std::fs::read_to_string(&args).unwrap();
            let words: Vec<&str> = args.trim_end_matches('\n').split(' ').collect();
            let after = |flag: &str| {
                let at = words.iter().position(|word| *word == flag).unwrap();
                words[at + 1]
            };
            let exit = Exit::from_systemd(after("--code"), after("--status"), after("--result"));
            assert_eq!(exit.result.as_deref(), Some("timeout"), "{args}");
            assert_eq!(exit.clean(true), report.is_some(), "{args}");
            if report.is_none() {
                assert_eq!(exit.signal.as_deref(), Some("INT"), "{args}");
            }
            spawn
                .settle(&SettleRequest {
                    name: launched.name.clone(),
                    run: launched.run,
                    exit,
                    report: Some(launched.report.clone()),
                    usage: None,
                })
                .unwrap();
            let run = &spawn.show(&launched.name).unwrap().runs[0];
            assert_eq!(ended_clean(run, true), report.is_some());
            assert!(
                describe_end(run).ends_with("stopped at its runtime limit"),
                "{}",
                describe_end(run)
            );
            assert_eq!(run.report_text.as_deref(), report);
            let told = f.told(&launched.name);
            assert!(told.contains("stopped at its runtime limit"), "{told}");
            match report {
                Some(_) => assert!(
                    told.contains("closing message")
                        && !told.contains("(partial: the run did not end cleanly)"),
                    "{told}"
                ),
                None => assert!(told.contains("no closing message"), "{told}"),
            }
        }
    }

    #[test]
    fn local_executor_templates_are_read_from_the_environment_and_checked() {
        let home = Path::new("/h");
        let read = |value: &'static str| {
            let mut config = LaunchConfig::under_home(home);
            config
                .override_from(move |name: &str| {
                    (name == "SPAWN_LOCAL_EXECUTOR").then(|| value.to_owned())
                })
                .map(|()| config.local)
        };
        assert_eq!(read("   ").unwrap(), None);
        assert_eq!(
            read(" /x/run  --out={message}\t{prompt} ").unwrap(),
            Some(vec![
                "/x/run".to_owned(),
                "--out={message}".to_owned(),
                "{prompt}".to_owned()
            ])
        );
        // A closing message is optional, so naming no message file is fine.
        assert_eq!(
            read("/x/run {prompt}").unwrap(),
            Some(vec!["/x/run".to_owned(), "{prompt}".to_owned()])
        );
        for bad in [
            // The old report file is no placeholder any more.
            "/x/run {report}",
            "/x/run {message} {model}",
            "/x/run {message",
        ] {
            assert!(read(bad).is_err(), "{bad}");
        }
        assert_eq!(LaunchConfig::under_home(home).local, None);
        let limit = |value: &'static str| {
            let mut config = LaunchConfig::under_home(home);
            config
                .override_from(move |name: &str| {
                    (name == "SPAWN_LOCAL_MAX_RUNTIME").then(|| value.to_owned())
                })
                .map(|()| config.local_max_runtime)
        };
        assert_eq!(limit(" ").unwrap(), None);
        assert_eq!(limit(" 90 ").unwrap(), Some(90));
        for bad in ["0", "-5", "1.5", "an hour"] {
            assert!(limit(bad).is_err(), "{bad}");
        }
    }

    /// A unit systemd-run accepted that left no start mark: "held" when its
    /// failed condition can still be read, "gone" (most likely held) when it
    /// was collected, as a held unit under --collect is (goal 834573cf).
    #[test]
    fn a_unit_without_a_start_mark_is_reported_held_or_gone() {
        let held = not_started(
            "spawn-a",
            "LoadState=loaded\nConditionResult=no\nConditionTimestampMonotonic=123\n",
        );
        assert!(
            held.contains("did not start") && held.contains("was held"),
            "{held}"
        );
        let gone = not_started(
            "spawn-a",
            "LoadState=not-found\nConditionResult=no\nConditionTimestampMonotonic=0\n",
        );
        assert!(gone.contains("did not start"), "{gone}");
        assert!(
            gone.contains("LoadState=not-found") && gone.contains("most likely held"),
            "{gone}"
        );
        // Defaults read off an unloaded unit are not a failed condition.
        assert!(!gone.contains("was held"), "{gone}");
        let unknown = not_started("spawn-a", "");
        assert!(unknown.contains("LoadState=unknown"), "{unknown}");
        assert_eq!(
            started_mark(Path::new("/x/run.log"), "spawn-a"),
            PathBuf::from("/x/run.log.spawn-a.started")
        );
    }

    /// The start mark is touched by the unit, in its own WorkingDirectory, so
    /// a relative log must not make it relative: it resolves against the
    /// caller's directory, where `systemd-run` resolves the log itself. And it
    /// reaches the Exec line as one word, quoted, with `$` escaped against
    /// variable expansion (a transient unit expands no `%` specifiers), or a
    /// path with a space or a `$` starts nothing (gate of 9729d699: two zooid_drive_task tests with a relative
    /// log failed on `touch`).
    #[test]
    fn a_start_mark_is_absolute_and_one_exec_word() {
        let here = std::env::current_dir().unwrap();
        assert_eq!(
            started_mark(Path::new("out/run.log"), "spawn-a"),
            here.join("out/run.log.spawn-a.started")
        );
        let log = PathBuf::from("/x/a b%c$d\"e\\f.log");
        let quoted = r#"ExecStartPre=/usr/bin/touch "/x/a b%c$$d\"e\\f.log.spawn-a.started""#;
        let unit = UnitSpec {
            unit: "spawn-a".to_owned(),
            workdir: PathBuf::from("/x"),
            script: PathBuf::from("/x/run.sh"),
            log: log.clone(),
            memory_max: "1G".to_owned(),
            runtime_max: None,
            interrupt: false,
        };
        assert!(
            unit.systemd_run_args().iter().any(|arg| arg == quoted),
            "{:?}",
            unit.systemd_run_args()
        );
        let waiter = WaiterSpec {
            unit: "spawn-a".to_owned(),
            workdir: PathBuf::from("/x"),
            script: PathBuf::from("/x/run.sh"),
            log,
        };
        assert!(
            waiter.systemd_run_args().iter().any(|arg| arg == quoted),
            "{:?}",
            waiter.systemd_run_args()
        );
    }

    #[test]
    fn run_records_the_spawn_and_refuses_a_live_duplicate() {
        let f = fixture();
        let brief = "Build the spawn faculty.\nThen report.";
        let launched = f.spawn.run(&f.request(brief)).unwrap();
        let (_, spawn_id, handle, name) = super::super::spawn_fragment(brief).unwrap();
        assert_eq!(launched.name, name);
        assert_eq!(launched.spawn, spawn_id);
        assert_eq!(launched.brief, handle);
        assert_eq!(launched.unit, format!("spawn-{name}"));

        let started = f.launcher.started.lock().unwrap().clone();
        assert_eq!(started.len(), 1);
        assert_eq!(started[0].unit, launched.unit);
        assert_eq!(started[0].memory_max, "24G");
        let args = started[0].systemd_run_args();
        assert!(args
            .iter()
            .any(|arg| arg.starts_with("ExecStopPost=/bin/bash ")));
        assert!(args.contains(&"--collect".to_owned()));
        // The start is confirmed by a mark only a started unit leaves.
        let mark = started[0].started_mark();
        let at = args
            .iter()
            .position(|arg| arg == &format!("ExecStartPre=/usr/bin/touch {}", exec_word(&mark)))
            .unwrap();
        assert_eq!(args[at - 1], "-p");
        assert!(at < args.iter().position(|arg| arg == "--").unwrap());
        let script = std::fs::read_to_string(&started[0].script).unwrap();
        assert!(script.contains(&format!("--run {:x}", launched.run)));

        let persona = f.persona(&name).unwrap();
        assert!(!persona.retired);
        assert_eq!(persona.person, launched.persona);

        let view = f.spawn.show(&name).unwrap();
        assert_eq!(view.id, spawn_id);
        assert_eq!(view.brief_text.as_deref(), Some(brief));
        assert_eq!(view.runs.len(), 1);
        let run = &view.runs[0];
        assert_eq!(run.id, launched.run);
        assert!(!run.ended());
        assert_eq!(run.unit, [launched.unit.clone()]);
        assert_eq!(run.effort, ["high"]);
        assert_eq!(run.persona, [launched.persona]);
        let spawner = f.persona("agent-cc").unwrap().person;
        assert_eq!(run.spawner, [spawner]);
        assert_eq!(f.spawn.list().unwrap().len(), 1);

        let error = f.spawn.run(&f.request(brief)).unwrap_err();
        assert!(format!("{error:#}").contains("is running"), "{error:#}");
        assert_eq!(f.launcher.started.lock().unwrap().len(), 1);
        assert_eq!(f.spawn.show(&name).unwrap().runs.len(), 1);
        // A different brief is a different zooid and starts beside it.
        let other = f.spawn.run(&f.request("Another task.")).unwrap();
        assert_ne!(other.name, name);
        assert_eq!(f.spawn.list().unwrap().len(), 2);
    }

    #[test]
    fn prompt_is_wake_tail_preamble_brief_in_that_order() {
        let f = fixture();
        let brief = "Brief body, verbatim.";
        let launched = f.spawn.run(&f.request(brief)).unwrap();
        let script_dir = &f.launcher.started.lock().unwrap()[0].script;
        let prompt = std::fs::read_to_string(script_dir.with_extension("prompt")).unwrap();
        let at = |needle: &str| prompt.find(needle).unwrap();
        // The stub wake quotes the brief, so the brief itself is its last occurrence.
        let brief_at = prompt.rfind(brief).unwrap();
        assert!(at("STUB-WAKE about Brief body") < at(&format!("You are {}", launched.name)));
        assert_eq!(
            prompt.matches("STUB-WAKE").count(),
            1,
            "no second memory pass"
        );
        assert!(!prompt.contains("# Recollection for this task"));
        assert!(at("started by agent-cc") < brief_at);
        assert!(prompt.trim_end().ends_with(brief));
        assert!(!prompt.contains("Do not arm a colony watcher"));
        assert!(launched.untinted.is_none() && launched.lexical_fallback.is_none());
        let ordinary = f.spawn.show(&launched.name).unwrap();
        assert!(ordinary.runs[0].lexical_fallback.is_empty());
        // A historical run can still say that it had no cue at all.
        f.spawn.publish(entity! { ExclusiveId::force_ref(&launched.run) @ attrs::untinted: "earlier scorer error".to_owned() }).unwrap();
        let historical = f.spawn.show(&launched.name).unwrap();
        assert!(
            render_show(&historical, false).contains("untinted recollection: earlier scorer error")
        );
        assert!(historical.runs[0].lexical_fallback.is_empty());
        assert_eq!(launched.prompt_chars, prompt.chars().count());
        let recorded = f.spawn.show(&launched.name).unwrap().runs[0].prompt[0];
        assert_eq!(recorded, super::super::text_handle(&prompt));
    }

    fn covered(f: &Fixture, brief: &str, percent: f64, window: Option<u64>) -> RunRequest {
        let mut request = f.request(brief);
        request.cover = CoverWish {
            percent: Some(percent),
            window,
        };
        request
    }

    fn prompt_of(f: &Fixture, index: usize) -> String {
        let script = f.launcher.started.lock().unwrap()[index].script.clone();
        std::fs::read_to_string(script.with_extension("prompt")).unwrap()
    }

    /// A stub whose memory part is exactly its budget, beside `fixed`
    /// characters of beliefs and goals.
    fn filled(fixed: usize) -> StubRenderer {
        StubRenderer {
            fill: true,
            fixed: "b".repeat(fixed),
            ..Default::default()
        }
    }

    fn fixture_rendering(renderer: StubRenderer) -> Fixture {
        fixture_full(
            FakeLauncher::default(),
            renderer,
            "export TRIBLESPACE_PEERS=none\n",
        )
    }

    #[test]
    fn without_cover_the_prompt_is_the_plain_one_and_nothing_is_sized() {
        let renderer = StubRenderer::default();
        let calls = renderer.calls.clone();
        let f = fixture_rendering(renderer);
        let brief = "Plain brief.";
        let launched = f.spawn.run(&f.request(brief)).unwrap();
        // A Claude zooid no node parents is fed: its news comes between turns.
        let expected = super::super::assemble_prompt(
            &format!("STUB-WAKE about {brief}"),
            &super::super::preamble(&launched.name, "agent-cc", false, true, false, None),
            brief,
        );
        assert_eq!(prompt_of(&f, 0), expected);
        assert_eq!(*calls.lock().unwrap(), [PLAIN_MEMORY_CHARS]);
        assert!(launched.cover.is_none());
        let run = &f.spawn.show(&launched.name).unwrap().runs[0];
        assert!(run.cover_sizing.is_empty());
    }

    #[test]
    fn a_percent_picks_the_memory_budget_from_the_window_the_ratio_and_the_beliefs() {
        let renderer = filled(270_000);
        let calls = renderer.calls.clone();
        let f = fixture_rendering(renderer);
        let launched = f
            .spawn
            .run(&covered(&f, "Sized brief.", 20.0, Some(1_000_000)))
            .unwrap();
        let cover = launched.cover.clone().unwrap();
        assert_eq!(cover.window, Some(1_000_000));
        assert_eq!(cover.window_source, "--window");
        // 20% of 1M tokens at 2.423 characters per token.
        assert_eq!(cover.target_chars, Some(484_600));
        assert_eq!(cover.fixed_chars, Some(270_000));
        assert_eq!(cover.memory_budget, 214_600);
        // Beliefs and goals measured with no memory budget, then one render.
        assert_eq!(*calls.lock().unwrap(), [0, 214_600]);
        assert_eq!(cover.cover_chars, 484_600);
        assert!(cover.reduction.is_none());
        assert_eq!(cover.headroom, Some(cover::HEADROOM));
        assert_eq!(cover.calibration.as_ref().unwrap().n, Some(138));
        let wake_text = wake_of(&f, &launched.name);
        assert!(wake_text.contains(&"b".repeat(270_000)));
        assert_eq!(
            cover.estimate,
            Some(cover::estimate_tokens(
                cover.cover_chars
                    + super::super::assemble_prompt(
                        "",
                        &super::super::preamble(
                            &launched.name,
                            "agent-cc",
                            false,
                            true,
                            false,
                            None
                        ),
                        "Sized brief."
                    )
                    .chars()
                    .count(),
                2.423,
                cover::CLAUDE_OVERHEAD_TOKENS
            ))
        );
        let run = &f.spawn.show(&launched.name).unwrap().runs[0];
        assert_eq!(run.cover_sizing, [cover.summary.clone()]);
        assert!(
            cover
                .summary
                .contains("journal budget 214600 and up to 40000 for Knowledge readings"),
            "{}",
            cover.summary
        );
    }

    fn wake_of(f: &Fixture, name: &str) -> String {
        let dir = f.spawn.launch.wake_dir(name);
        if dir.is_dir() {
            let mut entries: Vec<_> = std::fs::read_dir(&dir)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect();
            entries.sort();
            return entries
                .into_iter()
                .map(|path| std::fs::read_to_string(path).unwrap())
                .collect();
        }
        std::fs::read_to_string(f.spawn.launch.file(name, "prompt")).unwrap()
    }

    #[test]
    fn beliefs_render_whole_and_still_leave_the_minimum_recollection() {
        let renderer = filled(600_000);
        let calls = renderer.calls.clone();
        let f = fixture_rendering(renderer);
        let launched = f
            .spawn
            .run(&covered(&f, "Heavy beliefs.", 20.0, Some(1_000_000)))
            .unwrap();
        let cover = launched.cover.unwrap();
        assert_eq!(cover.memory_budget, cover::MIN_MEMORY_CHARS);
        assert_eq!(*calls.lock().unwrap(), [0, cover::MIN_MEMORY_CHARS]);
        assert_eq!(cover.cover_chars, 600_000 + cover::MIN_MEMORY_CHARS);
        assert!(
            cover.summary.contains("over its target"),
            "{}",
            cover.summary
        );
        assert!(wake_of(&f, &launched.name).contains(&"b".repeat(600_000)));
    }

    #[test]
    fn an_estimate_over_the_window_renders_the_memory_part_once_more_and_replaces_it() {
        let renderer = filled(10_000);
        let calls = renderer.calls.clone();
        let f = fixture_rendering(renderer);
        let launched = f
            .spawn
            .run(&covered(&f, "Over the window.", 100.0, Some(100_000)))
            .unwrap();
        let cover = launched.cover.unwrap();
        let calls = calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 3, "{calls:?}");
        assert_eq!(calls[..2], [0, 232_300]);
        assert!(calls[2] < 232_300 && calls[2] > 0, "{calls:?}");
        assert_eq!(cover.memory_budget, calls[2]);
        // A fed Claude context ends at 90% of its window: the aim is a
        // working share below that, not below the window.
        assert!(cover.estimate.unwrap() <= cover::aim_tokens(90_000));
        assert!(
            cover
                .reduction
                .as_deref()
                .unwrap_or("")
                .contains("ends at 90000"),
            "{:?}",
            cover.reduction
        );
        let reduction = cover.reduction.unwrap();
        assert!(reduction.contains("rendered once more"), "{reduction}");
        assert!(!reduction.contains("launched anyway"), "{reduction}");
        // One cover reaches the zooid: the second render's.
        let wake = wake_of(&f, &launched.name);
        assert!(wake.contains(&format!("{}b", "m".repeat(calls[2]))));
        assert!(!wake.contains(&"m".repeat(calls[2] + 1)));
        assert_eq!(f.launcher.started.lock().unwrap().len(), 1);
    }

    #[test]
    fn even_an_empty_memory_part_estimated_over_the_window_launches_and_says_so() {
        let renderer = filled(400_000);
        let calls = renderer.calls.clone();
        let f = fixture_rendering(renderer);
        let launched = f
            .spawn
            .run(&covered(
                &f,
                "Beliefs past the window.",
                20.0,
                Some(100_000),
            ))
            .unwrap();
        let cover = launched.cover.unwrap();
        assert_eq!(*calls.lock().unwrap(), [0, cover::MIN_MEMORY_CHARS, 0]);
        assert_eq!(cover.memory_budget, 0);
        let reduction = cover.reduction.unwrap();
        assert!(reduction.contains("even with no memories"), "{reduction}");
        assert!(reduction.contains("launched anyway"), "{reduction}");
        assert_eq!(f.launcher.started.lock().unwrap().len(), 1);
    }

    #[test]
    fn with_no_window_known_the_cover_is_the_plain_size_and_says_why() {
        let renderer = StubRenderer::default();
        let calls = renderer.calls.clone();
        let f = fixture_rendering(renderer);
        let launched = f.spawn.run(&covered(&f, "No window.", 20.0, None)).unwrap();
        assert_eq!(*calls.lock().unwrap(), [PLAIN_MEMORY_CHARS]);
        let cover = launched.cover.unwrap();
        assert_eq!(cover.window, None);
        assert_eq!(cover.estimate, None);
        assert_eq!(cover.memory_budget, PLAIN_MEMORY_CHARS);
        assert!(
            cover
                .window_source
                .contains("no settled claude run of claude-opus-5-5"),
            "{}",
            cover.window_source
        );
        assert!(cover.summary.contains("plain size"), "{}", cover.summary);
        let run = &f.spawn.show(&launched.name).unwrap().runs[0];
        assert_eq!(run.cover_sizing, [cover.summary]);
        // codex with no model named has no catalog entry to read.
        let mut codex = covered(&f, "No codex window.", 20.0, None);
        codex.provider = Provider::Codex;
        let cover = f.relaunch(|_| {}).run(&codex).unwrap().cover.unwrap();
        assert!(
            cover.window_source.contains("no codex model is named"),
            "{}",
            cover.window_source
        );
        // A local run takes --window only; mistral's is spawn's own setting.
        assert!(f
            .spawn
            .window(Provider::Local, None, None)
            .unwrap_err()
            .contains("--window only"));
        assert_eq!(
            f.spawn
                .window(Provider::Mistral, Some("mistral-large-4"), None)
                .unwrap()
                .tokens,
            cover::MISTRAL_CONTEXT_TOKENS
        );
        assert_eq!(
            f.spawn
                .window(Provider::Local, None, Some(4096))
                .unwrap()
                .tokens,
            4096
        );
    }

    #[test]
    fn a_bad_cover_percent_or_window_is_refused_before_anything_starts() {
        let f = fixture();
        for (percent, window) in [(0.0, None), (150.0, None), (20.0, Some(0))] {
            let error = f
                .spawn
                .run(&covered(&f, "Refused size.", percent, window))
                .unwrap_err();
            assert!(!format!("{error:#}").is_empty());
        }
        assert!(f.launcher.started.lock().unwrap().is_empty());
        assert!(f
            .persona(&super::super::name_for(super::super::text_handle(
                "Refused size."
            )))
            .is_none());
    }

    #[test]
    fn a_codex_window_comes_from_its_catalog_when_a_model_is_named() {
        let f = fixture();
        std::fs::write(
            f.directory.path().join("codex-models.json"),
            r#"{"fetched_at":"2026-10-02T16:49:47Z","models":[
                {"slug":"gpt-5.5","context_window":272000,"effective_context_window_percent":95}]}"#,
        )
        .unwrap();
        let spawn = f.relaunch(|launch| launch.codex_model = Some("gpt-5.5".to_owned()));
        let mut request = covered(&f, "Codex sized.", 20.0, None);
        request.provider = Provider::Codex;
        let cover = spawn.run(&request).unwrap().cover.unwrap();
        assert_eq!(cover.window, Some(258_400));
        assert!(cover.window_source.contains("codex model catalog"));
        let calibration = cover.calibration.unwrap();
        assert_eq!(calibration.n, None);
        assert_eq!(calibration.chars_per_token, cover::DEFAULT_CHARS_PER_TOKEN);
    }

    #[test]
    fn a_codex_launch_that_names_no_model_is_sized_at_the_codex_ratio() {
        let f = fixture_rendering(filled(300_000));
        let mut request = covered(&f, "Codex unnamed.", 50.0, Some(272_000));
        request.provider = Provider::Codex;
        let cover = f.spawn.run(&request).unwrap().cover.unwrap();
        let calibration = cover.calibration.unwrap();
        assert_eq!(
            (calibration.chars_per_token, calibration.n),
            (4.061, Some(12))
        );
        // 50% of 272,000 tokens at 4.061 characters per token.
        assert_eq!(cover.target_chars, Some(552_296));
        assert_eq!(cover.memory_budget, 252_296);
        assert!(cover.reduction.is_none(), "{:?}", cover.reduction);
        assert!(
            cover.summary.contains("16300 tokens of harness overhead"),
            "{}",
            cover.summary
        );
    }

    /// A fed Codex context ends at 85% of its window, before Codex would
    /// compact it, so the estimate is aimed a working share below that point.
    #[test]
    fn a_codex_cover_is_aimed_below_where_its_context_ends() {
        let f = fixture_rendering(filled(500_000));
        let mut request = covered(&f, "Codex near its end.", 75.0, Some(258_400));
        request.provider = Provider::Codex;
        let cover = f.spawn.run(&request).unwrap().cover.unwrap();
        // The window is kept as it was given; the end is planned from it.
        assert_eq!(cover.window, Some(258_400));
        let estimate = cover.estimate.unwrap();
        assert!(estimate <= cover::aim_tokens(219_640), "{estimate}");
        assert!(estimate > cover::aim_tokens(219_640) * 9 / 10, "{estimate}");
        let reduction = cover.reduction.unwrap();
        assert!(reduction.contains("219640"), "{reduction}");
    }

    /// codex's catalog names no default model, and the one codex chose has
    /// differed between runs, so a run that names none is sized for the
    /// smallest effective window the catalog lists, a conservative estimate.
    #[test]
    fn a_codex_launch_that_names_no_model_is_sized_for_the_smallest_listed_window() {
        let f = fixture_rendering(filled(300_000));
        std::fs::write(
            f.directory.path().join("codex-models.json"),
            r#"{"fetched_at":"2026-12-15T06:08:27Z","models":[
                {"slug":"gpt-wide","context_window":500000,"effective_context_window_percent":95,"visibility":"list"},
                {"slug":"gpt-narrow","context_window":272000,"effective_context_window_percent":95,"visibility":"list"},
                {"slug":"gpt-hidden","context_window":100000,"effective_context_window_percent":95,"visibility":"hide"}]}"#,
        )
        .unwrap();
        let mut request = covered(&f, "Codex, no model, no window.", 50.0, None);
        request.provider = Provider::Codex;
        let cover = f.spawn.run(&request).unwrap().cover.unwrap();
        assert_eq!(cover.window, Some(258_400));
        assert!(
            cover.window_source.contains("gpt-narrow"),
            "{}",
            cover.window_source
        );
        assert!(
            cover.window_source.contains("no model named"),
            "{}",
            cover.window_source
        );
        assert_eq!(cover.calibration.unwrap().chars_per_token, 4.061);
    }

    /// A host that asks codex for a larger raw window is sized for the
    /// window codex will then report: the request, up to the catalog's
    /// `max_context_window`, at its effective percent. A named model and an
    /// unnamed one alike; without a request nothing changes.
    #[test]
    fn a_requested_codex_window_is_planned_as_codex_will_report_it() {
        let f = fixture();
        std::fs::write(
            f.directory.path().join("codex-models.json"),
            r#"{"fetched_at":"2026-12-15T19:21:54Z","models":[
                {"slug":"gpt-6.3-astra","context_window":272000,"max_context_window":872000,"effective_context_window_percent":95,"visibility":"list"}]}"#,
        )
        .unwrap();
        let window = |model: Option<&str>, requested: Option<u64>| {
            let spawn = f
                .relaunch(|launch| {
                    launch.codex_model = model.map(str::to_owned);
                    launch.codex_context_window = requested;
                })
                .with_renderer(std::sync::Arc::new(filled(300_000)));
            // A brief per case: the same brief names the same zooid.
            let brief = format!("Codex, window {model:?} {requested:?}.");
            let mut request = covered(&f, &brief, 50.0, None);
            request.provider = Provider::Codex;
            let cover = spawn.run(&request).unwrap().cover.unwrap();
            (cover.window, cover.window_source)
        };
        for model in [Some("gpt-6.3-astra"), None] {
            let (tokens, source) = window(model, Some(872_000));
            assert_eq!(tokens, Some(828_400), "{model:?} {source}");
            assert!(source.contains("872000"), "{source}");
            // Codex clamps a request above the catalog's maximum.
            assert_eq!(window(model, Some(1_000_000)).0, Some(828_400), "{model:?}");
            assert_eq!(window(model, None).0, Some(258_400), "{model:?}");
        }
    }

    #[test]
    fn an_agy_launch_is_sized_at_the_agy_ratio() {
        let f = fixture_rendering(filled(300_000));
        let mut request = covered(&f, "Agy sized.", 50.0, Some(512_000));
        request.provider = Provider::Agy;
        let cover = f.spawn.run(&request).unwrap().cover.unwrap();
        let calibration = cover.calibration.unwrap();
        assert_eq!(
            (calibration.chars_per_token, calibration.n),
            (3.146, Some(406))
        );
        // 50% of 512,000 tokens at 3.146 characters per token.
        assert_eq!(cover.target_chars, Some(805_376));
        assert_eq!(cover.memory_budget, 505_376);
        assert!(cover.reduction.is_none(), "{:?}", cover.reduction);
        assert!(
            cover.summary.contains("16900 tokens of harness overhead"),
            "{}",
            cover.summary
        );
    }

    /// Codex contexts were seen loading their wake's parts into JS or Python
    /// and showing the model excerpts, so a Codex first input asks for one
    /// whole part per tool result. Others keep the shared sentence. The wake
    /// is over 1,048,576 characters, so it is read by files however small
    /// wakes come to be delivered.
    #[test]
    fn a_codex_wake_is_read_one_whole_part_per_tool_result() {
        let f = fixture();
        let spawn = f
            .relaunch(|launch| launch.parent_owned = true)
            .with_renderer(std::sync::Arc::new(filled(1_100_000)));
        let mut request = f.request("Codex reads its wake.");
        request.provider = Provider::Codex;
        let launched = spawn.run(&request).unwrap();
        let first = std::fs::read_to_string(spawn.launch.file(&launched.name, "prompt")).unwrap();
        assert!(first.contains("part-01-of-"), "{first}");
        assert!(
            first.contains("Return one part per tool result, in order, as its full text."),
            "{first}"
        );
        assert!(
            first.contains(
                "Loading a file into JS or Python, printing headings or excerpts, or checking \
                 lengths doesn't put its words in your context."
            ),
            "{first}"
        );
        assert!(!first.contains("several in one step"), "{first}");

        let launched = spawn.run(&f.request("Claude reads its wake.")).unwrap();
        let first = std::fs::read_to_string(spawn.launch.file(&launched.name, "prompt")).unwrap();
        assert!(first.contains("part-01-of-"), "{first}");
        assert!(
            first.contains("you may read several in one step"),
            "{first}"
        );
        assert!(
            !first.contains("Return one part per tool result"),
            "{first}"
        );
    }

    #[test]
    fn a_stray_file_among_claude_projects_is_not_a_project() {
        // A copied .DS_Store beside the project directories once failed every
        // settle's session search with "Not a directory". A session that is in
        // no project is simply not found, and the search walks every entry.
        let f = fixture();
        let projects = f.directory.path().join("claude-projects");
        std::fs::create_dir_all(projects.join("-lane")).unwrap();
        std::fs::write(projects.join(".DS_Store"), b"x").unwrap();
        let found = f
            .spawn
            .claude_session_search("e0bf4238-7a93-4604-be3f-a4ddb456d86b")
            .unwrap();
        assert_eq!(found, None);
    }

    #[test]
    fn a_claude_result_records_its_window_and_first_call_and_a_later_cover_uses_it() {
        let f = fixture();
        let launched = f.spawn.run(&f.request("First claude run.")).unwrap();
        // The session the launch chose, which claude's result names.
        let session = claude_session_in_script(&f, &launched)
            .unwrap_or_else(|| "e0bf4238-7a93-4604-be3f-a4ddb456d86b".to_owned());
        let session = session.as_str();
        std::fs::write(
            &launched.report,
            format!(
                r#"{{"type":"result","subtype":"success","is_error":false,"result":"the report\n","session_id":"{session}","modelUsage":{{"claude-opus-5-5":{{"inputTokens":2,"contextWindow":1000000}}}}}}"#
            ),
        )
        .unwrap();
        let project = f.directory.path().join("claude-projects/-lane");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(
            project.join(format!("{session}.jsonl")),
            format!(
                "{}\n{}\n",
                format_args!(
                    r#"{{"type":"user","sessionId":"{session}","uuid":"u1","parentUuid":null,"timestamp":"2026-11-26T00:00:00.000Z","message":{{"role":"user","content":"x"}}}}"#
                ),
                format_args!(
                    r#"{{"type":"assistant","sessionId":"{session}","uuid":"a1","parentUuid":"u1","timestamp":"2026-11-26T00:00:01.000Z","message":{{"role":"assistant","model":"claude-opus-5-5","content":[{{"type":"text","text":"claude reply"}}],"usage":{{"input_tokens":2,"cache_creation_input_tokens":192066,"cache_read_input_tokens":11266}}}}}}"#
                ),
            ),
        )
        .unwrap();
        f.settle(&launched.name, &launched).unwrap();
        let run = f.spawn.show(&launched.name).unwrap().runs[0].clone();
        assert_eq!(run.report_text.as_deref(), Some("the report\n"));
        assert_eq!(run.context_window, [1_000_000]);
        assert_eq!(run.first_call_input_tokens, [203_334]);
        assert_eq!(run.source_locator, [format!("session/{session}")]);
        // Its session went into the archive as it settled.
        assert!(run.settle_failure.is_empty(), "{:?}", run.settle_failure);
        let told = f.told(&launched.name);
        assert!(
            told.contains(&format!("Its conversation {session} was archived (")),
            "{told}"
        );
        let thread = archive_thread(&f, &format!("session/{session}"));
        assert!(thread.contains("claude reply"), "{thread}");
        let later = f
            .spawn
            .run(&covered(&f, "Second claude run.", 20.0, None))
            .unwrap();
        let cover = later.cover.unwrap();
        assert_eq!(cover.window, Some(1_000_000));
        assert!(
            cover.window_source.contains(&format!("{:x}", launched.run)),
            "{}",
            cover.window_source
        );
    }

    #[test]
    fn an_empty_claude_result_is_no_report_but_keeps_its_window() {
        let f = fixture();
        let launched = f.spawn.run(&f.request("Empty claude result.")).unwrap();
        std::fs::write(
            &launched.report,
            r#"{"type":"result","subtype":"success","is_error":false,"result":"","modelUsage":{"claude-opus-5-5":{"inputTokens":2,"contextWindow":1000000}}}"#,
        )
        .unwrap();
        f.settle(&launched.name, &launched).unwrap();
        let run = f.spawn.show(&launched.name).unwrap().runs[0].clone();
        assert_eq!(run.report_text, None);
        assert_eq!(run.context_window, [1_000_000]);
    }

    #[test]
    fn a_claude_report_that_is_not_a_result_object_is_recorded_as_it_is() {
        let f = fixture();
        let launched = f.spawn.run(&f.request("Plain report.")).unwrap();
        std::fs::write(&launched.report, "plain words\n").unwrap();
        f.settle(&launched.name, &launched).unwrap();
        let run = f.spawn.show(&launched.name).unwrap().runs[0].clone();
        assert_eq!(run.report_text.as_deref(), Some("plain words\n"));
        assert!(run.context_window.is_empty() && run.first_call_input_tokens.is_empty());
    }

    #[test]
    fn settle_records_the_end_messages_the_spawner_and_keeps_the_persona() {
        let f = fixture();
        let launched = f.spawn.run(&f.request("Settle me.")).unwrap();
        std::fs::write(&launched.report, "All done.\n").unwrap();
        // Its conversation, so its context is archived before the next.
        let session = claude_session_in_script(&f, &launched).unwrap();
        claude_transcript(&f, &session, "All done.");
        let settled = f
            .spawn
            .settle(&SettleRequest {
                name: launched.name.clone(),
                run: launched.run,
                exit: Exit::from_systemd("exited", "0", "success"),
                report: Some(launched.report.clone()),
                usage: None,
            })
            .unwrap();
        assert_eq!(
            settled.report,
            Some(super::super::text_handle("All done.\n"))
        );
        assert!(settled.message.is_some());

        let view = f.spawn.show(&launched.name).unwrap();
        let run = &view.runs[0];
        assert!(run.ended());
        assert_eq!(run.exit_code, [0]);
        assert_eq!(run.result, ["success"]);
        assert_eq!(run.report_text.as_deref(), Some("All done.\n"));
        assert!(!f.persona(&launched.name).unwrap().retired);

        let inbox = crate::message::Message::with_storage(f.storage.clone())
            .list(&crate::message::ListOptions::new("agent-cc"))
            .unwrap();
        let note = inbox
            .entries
            .iter()
            .find(|entry| entry.incoming)
            .expect("the spawner has the zooid's message");
        assert_eq!(note.from, launched.persona);
        match &note.body {
            crate::message::MessageText::Text(text) => {
                assert!(
                    text.starts_with(&format!(
                        "{} finished, exit 0, report blake3:",
                        launched.name
                    )),
                    "{text}"
                );
                assert!(!text.contains("unacknowledged"), "{text}");
            }
            other => panic!("unexpected body {other:?}"),
        }

        // Its persona outlives the run (no kind of zooid is retired at its
        // end, only one that rests): once its unit is gone the same brief
        // relaunches as the same zooid, with a new run.
        set_unit(&f, "inactive");
        let again = f.spawn.run(&f.request("Settle me.")).unwrap();
        assert_eq!(again.name, launched.name);
        assert_eq!(again.persona, launched.persona);
        assert_ne!(again.run, launched.run);
        assert!(!f.persona(&launched.name).unwrap().retired);
        let runs = f.spawn.show(&launched.name).unwrap().runs;
        assert_eq!(runs.len(), 2);
        assert!(runs[0].ended() && !runs[1].ended());
    }

    #[test]
    fn settle_after_a_kill_records_the_signal_and_no_report() {
        let f = fixture();
        let launched = f.spawn.run(&f.request("Killed task.")).unwrap();
        f.spawn
            .settle(&SettleRequest {
                name: launched.name.clone(),
                run: launched.run,
                exit: Exit::from_systemd("killed", "KILL", "signal"),
                report: Some(launched.report.clone()),
                usage: None,
            })
            .unwrap();
        let run = &f.spawn.show(&launched.name).unwrap().runs[0];
        assert!(run.exit_code.is_empty());
        assert_eq!(run.signal, ["KILL"]);
        assert!(run.report.is_empty());
        assert_eq!(describe_end(run), "signal KILL");
    }

    #[test]
    fn a_launch_that_never_started_leaves_no_run_and_no_live_persona() {
        let f = fixture_with(FakeLauncher {
            refuse: true,
            ..Default::default()
        });
        let error = f.spawn.run(&f.request("Never starts.")).unwrap_err();
        assert!(format!("{error:#}").contains("fake systemd refuses"));
        let (_, _, _, name) = super::super::spawn_fragment("Never starts.").unwrap();
        assert!(f.persona(&name).unwrap().retired);
        assert!(f.spawn.list().unwrap().is_empty());
    }

    #[test]
    fn run_refuses_bad_inputs_before_touching_relations() {
        let f = fixture();
        let mut request = f.request("x");
        request.effort = "extreme".to_owned();
        assert!(f.spawn.run(&request).is_err());
        let mut request = f.request("x");
        request.spawner = "nobody".to_owned();
        assert!(format!("{:#}", f.spawn.run(&request).unwrap_err()).contains("spawner"));
        let mut request = f.request("x");
        request.workdir = f.directory.path().join("missing");
        assert!(f.spawn.run(&request).is_err());
        assert!(f.launcher.started.lock().unwrap().is_empty());
    }

    #[test]
    fn wait_returns_once_the_unit_is_inactive() {
        let f = fixture();
        let launched = f.spawn.run(&f.request("Wait for me.")).unwrap();
        *f.launcher.state.lock().unwrap() = "inactive".to_owned();
        let view = f
            .spawn
            .wait(&launched.name, Duration::from_millis(1))
            .unwrap();
        assert_eq!(view.runs.len(), 1);
        assert!(is_running("deactivating"));
        assert!(!is_running("inactive"));
        assert!(!is_running("failed"));
    }

    #[test]
    fn settle_names_the_messages_a_zooid_left_unacknowledged() {
        let f = fixture();
        let launched = f.spawn.run(&f.request("Read your mail.")).unwrap();
        std::fs::write(&launched.report, "Done.\n").unwrap();
        let messages = crate::message::Message::with_storage(f.storage.clone());
        let sent = messages
            .send(&crate::message::SendOptions {
                from: "agent-cc",
                to: &launched.name,
                text: "One more question for you.",
            })
            .unwrap();
        f.spawn
            .settle(&SettleRequest {
                name: launched.name.clone(),
                run: launched.run,
                exit: Exit::from_systemd("exited", "0", "success"),
                report: Some(launched.report.clone()),
                usage: None,
            })
            .unwrap();
        let inbox = messages
            .list(&crate::message::ListOptions::new("agent-cc"))
            .unwrap();
        let note = inbox
            .entries
            .iter()
            .find(|entry| entry.incoming && entry.from == launched.persona)
            .expect("the spawner has the zooid's message");
        match &note.body {
            crate::message::MessageText::Text(text) => {
                assert!(
                    text.contains(&format!(
                        "It left 1 message(s) sent to it unacknowledged: {:x} from agent-cc.",
                        sent.id
                    )),
                    "{text}"
                );
                // Its report is one exact run away, not the zooid's lineage.
                assert!(
                    text.contains(&format!(
                        "`zooid show {} --run {:x}` reads it.",
                        launched.name, launched.run
                    )),
                    "{text}"
                );
            }
            other => panic!("unexpected body {other:?}"),
        }
    }

    #[test]
    fn unread_consumers_preserve_truncation_and_partial_read_notes() {
        use crate::storage::residual_fixture::{strand_in, unrelated_fragment};

        // Part 1: 51 unread messages exceed unread()'s limit=50 window.
        let f = fixture();
        let launched = f.spawn.run(&f.request("Backlog test.")).unwrap();
        let messages = crate::message::Message::with_storage(f.storage.clone());
        for i in 0..51 {
            messages
                .send(&crate::message::SendOptions {
                    from: "agent-cc",
                    to: &launched.name,
                    text: &format!("backlog item {i}"),
                })
                .unwrap();
        }

        // unread_note reports tight lower bound (at least 51), never an exact 50.
        let settle_note = f.spawn.unread_note(&launched.name);
        assert!(
            settle_note.contains(
                "It left at least 51 message(s) sent to it unacknowledged (newest 50 shown):"
            ),
            "{settle_note}"
        );

        // Stop hook reports lower bound + guidance.
        let stop = f.spawn.inbox(&InboxRequest {
            name: launched.name.clone(),
            run: launched.run,
            hook: InboxHook::Stop,
            stop_hook_active: false,
            now: 1_800_000_000,
        });
        let stop_text = stop
            .output
            .as_ref()
            .and_then(|v| v.get("reason"))
            .and_then(|v| v.as_str())
            .unwrap();
        assert!(
            stop_text.contains("at least 51 message(s) sent to you"),
            "{stop_text}"
        );
        assert!(stop_text.contains("(newest 50 shown)"), "{stop_text}");

        // Post hook first call shows newest 50 with truncation notice + warning.
        let post1 = f.spawn.inbox(&InboxRequest {
            name: launched.name.clone(),
            run: launched.run,
            hook: InboxHook::Post,
            stop_hook_active: false,
            now: 1_800_000_000,
        });
        let post1_ctx = post1
            .output
            .as_ref()
            .and_then(|v| v.pointer("/hookSpecificOutput/additionalContext"))
            .and_then(|v| v.as_str())
            .unwrap();
        assert!(
            post1_ctx.contains("At least 51 unread message(s)"),
            "{post1_ctx}"
        );
        assert!(
            post1
                .warning
                .as_deref()
                .is_some_and(|w| w.contains("more than 50 unread")),
            "{:?}",
            post1.warning
        );

        // Post hook second call (after throttle): all newest 50 are in state.shown,
        // yet the 51st stays unseen — must STILL inject additionalContext + warning!
        let post2 = f.spawn.inbox(&InboxRequest {
            name: launched.name.clone(),
            run: launched.run,
            hook: InboxHook::Post,
            stop_hook_active: false,
            now: 1_800_000_000 + INBOX_POST_INTERVAL_SECS + 5,
        });
        let post2_ctx = post2
            .output
            .as_ref()
            .and_then(|v| v.pointer("/hookSpecificOutput/additionalContext"))
            .and_then(|v| v.as_str())
            .expect("second Post call must still tell model about older unseen unread messages");
        assert!(
            post2_ctx.contains("At least 51 unread message(s)")
                && post2_ctx.contains("remain in total; the newest 50 were already shown and at least one older message lies outside this page")
                && !post2_ctx.contains("unacknowledged beyond")
                && post2_ctx.contains("limit 0 or a larger limit"),
            "{post2_ctx}"
        );
        assert!(
            post2
                .warning
                .as_deref()
                .is_some_and(|w| w.contains("more than 50 unread")),
            "{:?}",
            post2.warning
        );

        // previous_context renders Waiting::Messages with truncated=true (tight lower bounds).
        let prev = f
            .spawn
            .previous_context(&launched.name, launched.run, None, None)
            .unwrap();
        let prev_text = super::super::previous_context_text(&prev);
        assert!(
            prev_text.contains("At least 51 message(s) sent to you are still unacknowledged")
                && prev_text.contains("and at least 41 older"),
            "{prev_text}"
        );

        // Part 2: partial empty inbox read (missing Message foundation, 0 resident unread).
        let f2 = fixture();
        let launched2 = f2.spawn.run(&f2.request("Partial inbox test.")).unwrap();
        let away = strand_in(
            &f2.storage,
            crate::schemas::message::DEFAULT_SCOPE_ID,
            unrelated_fragment(),
        );

        let partial_settle = f2.spawn.unread_note(&launched2.name);
        assert!(
            partial_settle.contains("Its inbox read at settle was partial")
                && partial_settle.contains(&away),
            "{partial_settle}"
        );

        let partial_stop = f2.spawn.inbox(&InboxRequest {
            name: launched2.name.clone(),
            run: launched2.run,
            hook: InboxHook::Stop,
            stop_hook_active: false,
            now: 1_800_000_000,
        });
        let partial_stop_reason = partial_stop
            .output
            .as_ref()
            .and_then(|v| v.get("reason"))
            .and_then(|v| v.as_str())
            .expect("partial empty Stop must block once with partial-read reason");
        assert!(partial_stop_reason.contains(&away), "{partial_stop_reason}");
        assert!(
            partial_stop
                .warning
                .as_deref()
                .is_some_and(|w| w.contains(&away)),
            "{:?}",
            partial_stop.warning
        );

        let partial_post = f2.spawn.inbox(&InboxRequest {
            name: launched2.name.clone(),
            run: launched2.run,
            hook: InboxHook::Post,
            stop_hook_active: false,
            now: 1_800_000_000,
        });
        let partial_post_ctx = partial_post
            .output
            .as_ref()
            .and_then(|v| v.pointer("/hookSpecificOutput/additionalContext"))
            .and_then(|v| v.as_str())
            .expect("partial empty Post must surface visible additionalContext");
        assert!(
            partial_post_ctx.contains("was partial")
                && partial_post_ctx.contains(&away)
                && !partial_post_ctx.contains("New message(s)"),
            "{partial_post_ctx}"
        );
        assert!(
            partial_post
                .warning
                .as_deref()
                .is_some_and(|w| w.contains(&away)),
            "{:?}",
            partial_post.warning
        );

        let partial_prev = f2
            .spawn
            .previous_context(&launched2.name, launched2.run, None, None)
            .unwrap();
        let partial_prev_text = super::super::previous_context_text(&partial_prev);
        assert!(
            partial_prev_text.contains("Your inbox read when this context started was partial")
                && partial_prev_text.contains(&away),
            "{partial_prev_text}"
        );

        // Part 3: partial non-empty inbox read (missing Message foundation + 1 resident unread)
        // qualifies counts as "in the available records" because the missing foundation could
        // hold an acknowledgement.
        crate::message::Message::with_storage(f2.storage.clone())
            .send(&crate::message::SendOptions {
                from: "agent-cc",
                to: &launched2.name,
                text: "resident message beside missing foundation",
            })
            .unwrap();
        let partial_nonempty_settle = f2.spawn.unread_note(&launched2.name);
        assert!(
            partial_nonempty_settle.contains(
                "In the available records, it left 1 message(s) sent to it unacknowledged"
            ) && partial_nonempty_settle.contains(&away),
            "{partial_nonempty_settle}"
        );
        let partial_nonempty_stop = f2.spawn.inbox(&InboxRequest {
            name: launched2.name.clone(),
            run: launched2.run,
            hook: InboxHook::Stop,
            stop_hook_active: false,
            now: 1_800_000_000,
        });
        let partial_nonempty_stop_reason = partial_nonempty_stop
            .output
            .as_ref()
            .and_then(|v| v.get("reason"))
            .and_then(|v| v.as_str())
            .unwrap();
        assert!(
            partial_nonempty_stop_reason
                .contains("in the available records, 1 message(s) sent to you")
                && partial_nonempty_stop_reason.contains(&away),
            "{partial_nonempty_stop_reason}"
        );
        let partial_nonempty_prev = f2
            .spawn
            .previous_context(&launched2.name, launched2.run, None, None)
            .unwrap();
        let partial_nonempty_prev_text =
            super::super::previous_context_text(&partial_nonempty_prev);
        assert!(
            partial_nonempty_prev_text.contains(
                "In the available records, 1 message(s) sent to you appear unacknowledged"
            ) && partial_nonempty_prev_text.contains(&away),
            "{partial_nonempty_prev_text}"
        );
    }

    /// Five contexts of one zooid, each with its own report, oldest first.
    fn five_lives(f: &Fixture) -> (String, Vec<Id>) {
        let mut runs = Vec::new();
        let mut name = String::new();
        for context in 1..=5 {
            set_unit(f, "inactive");
            let launched = f.spawn.run(&f.request("Live five times.")).unwrap();
            std::fs::write(&launched.report, format!("report of context {context}\n")).unwrap();
            // Its conversation, so its context is archived before the next.
            let session = claude_session_in_script(f, &launched).unwrap();
            claude_transcript(f, &session, &format!("context {context}"));
            f.settle(&launched.name, &launched).unwrap();
            name = launched.name.clone();
            runs.push(launched.run);
        }
        (name, runs)
    }

    #[test]
    fn show_by_default_prints_the_latest_runs_and_counts_the_older_ones() {
        let f = fixture();
        let (name, runs) = five_lives(&f);
        let view = f.spawn.show(&name).unwrap();
        let shown = render_show_runs(&view, false, ShownRuns::Latest).unwrap();
        for old in &runs[..2] {
            assert!(!shown.contains(&format!("run {old:x}")), "{shown}");
        }
        for recent in &runs[2..] {
            assert!(shown.contains(&format!("\nrun {recent:x}")), "{shown}");
        }
        assert!(shown.contains("2 older run(s) not shown"), "{shown}");
        assert!(
            shown.contains(&format!("zooid show {name} --all")),
            "{shown}"
        );
        // The latest report whole; the earlier ones only by handle.
        assert!(shown.contains("report of context 5"), "{shown}");
        for context in 1..=4 {
            assert!(
                !shown.contains(&format!("report of context {context}")),
                "{shown}"
            );
        }
        assert_eq!(render_show(&view, false), shown);
    }

    #[test]
    fn show_all_prints_every_run_and_one_prints_exactly_that_run() {
        let f = fixture();
        let (name, runs) = five_lives(&f);
        let view = f.spawn.show(&name).unwrap();
        let all = render_show_runs(&view, false, ShownRuns::All).unwrap();
        for (context, run) in runs.iter().enumerate() {
            assert!(all.contains(&format!("\nrun {run:x}")), "{all}");
            assert!(
                all.contains(&format!("report of context {}", context + 1)),
                "{all}"
            );
        }
        assert!(!all.contains("not shown"), "{all}");

        let one = render_show_runs(&view, false, ShownRuns::One(runs[1])).unwrap();
        assert!(one.contains(&format!("\nrun {:x}", runs[1])), "{one}");
        assert!(one.contains("report of context 2"), "{one}");
        for (context, run) in runs.iter().enumerate().filter(|(i, _)| *i != 1) {
            assert!(!one.contains(&format!("run {run:x}")), "{one}");
            assert!(
                !one.contains(&format!("report of context {}", context + 1)),
                "{one}"
            );
        }
        let missing = render_show_runs(&view, false, ShownRuns::One(byte_id(3))).unwrap_err();
        assert!(format!("{missing:#}").contains(&name), "{missing:#}");
    }

    #[test]
    fn a_repeated_settlement_neither_records_the_end_twice_nor_messages_twice() {
        let f = fixture();
        let launched = f.spawn.run(&f.request("Settle twice.")).unwrap();
        std::fs::write(&launched.report, "Report.\n").unwrap();
        let first = f.settle(&launched.name, &launched).unwrap();
        assert!(!first.already_ended && !first.already_messaged);
        let again = f.settle(&launched.name, &launched).unwrap();
        assert!(again.already_ended && again.already_messaged);
        assert_eq!(again.message, first.message);
        assert_eq!(again.report, first.report);
        let run = &f.spawn.show(&launched.name).unwrap().runs[0];
        assert_eq!(run.finished.len(), 1);
        assert_eq!(run.exit_code, [0]);
        assert_eq!(run.message, [first.message.unwrap()]);
        assert_eq!(f.inbox().len(), 1);
        assert!(!f.persona(&launched.name).unwrap().retired);
    }

    #[test]
    fn a_settlement_that_cannot_message_keeps_the_persona_live_for_a_repaired_one() {
        let f = fixture();
        let launched = f.spawn.run(&f.request("Message fails first.")).unwrap();
        std::fs::write(&launched.report, "Report.\n").unwrap();
        // A run that replied has a transcript; only the message fails.
        let session = claude_session_in_script(&f, &launched).unwrap();
        claude_transcript(&f, &session, "the reply");
        // A sender that does not exist cannot message; that is the failure.
        let error = f.settle("nobody-here", &launched).unwrap_err();
        assert!(
            format!("{error:#}").contains("message the spawner"),
            "{error:#}"
        );
        let run = &f.spawn.show(&launched.name).unwrap().runs[0];
        assert!(run.ended());
        assert!(run.message.is_empty());
        assert_eq!(run.settle_failure.len(), 1, "{:?}", run.settle_failure);
        assert!(!f.persona(&launched.name).unwrap().retired);
        assert!(f.inbox().is_empty());
        // While its unit runs, a relaunch is refused.
        let refusal = f.spawn.run(&f.request("Message fails first.")).unwrap_err();
        assert!(format!("{refusal:#}").contains("is running"), "{refusal:#}");

        let repaired = f.settle(&launched.name, &launched).unwrap();
        assert!(repaired.already_ended && !repaired.already_messaged);
        let run = &f.spawn.show(&launched.name).unwrap().runs[0];
        assert_eq!(run.finished.len(), 1, "the end is not recorded twice");
        assert_eq!(run.message.len(), 1);
        assert_eq!(f.inbox().len(), 1);
        assert!(!f.persona(&launched.name).unwrap().retired);
    }

    /// The distinguishing control: an ended run whose spawner was never messaged
    /// is replayed while the zooid's lock cannot be taken. Without the lock
    /// two such replays could both message, so the replay ends before any
    /// send, retire or archive outcome, and a later one completes it.
    #[test]
    fn a_replay_that_cannot_take_the_lock_sends_and_records_nothing() {
        let f = fixture();
        let launched = f.spawn.run(&f.request("Lock fails on replay.")).unwrap();
        std::fs::write(&launched.report, "Report.\n").unwrap();
        // The end is recorded while messaging is unavailable.
        f.settle("nobody-here", &launched).unwrap_err();
        let run = &f.spawn.show(&launched.name).unwrap().runs[0];
        assert!(run.ended() && run.message.is_empty());
        let outcomes = run.archive_outcome.len();
        let failures = run.settle_failure.len();
        // Messaging is back; the lock file cannot be opened.
        let lock = f.spawn.launch.file(&launched.name, "lock");
        let _ = std::fs::remove_file(&lock);
        std::fs::create_dir(&lock).unwrap();
        let error = f.settle(&launched.name, &launched).unwrap_err();
        assert!(format!("{error:#}").contains("lock"), "{error:#}");
        let run = &f.spawn.show(&launched.name).unwrap().runs[0];
        assert!(f.inbox().is_empty(), "no message without the lock");
        assert!(run.message.is_empty());
        assert_eq!(
            run.archive_outcome.len(),
            outcomes,
            "no outcome without the lock"
        );
        assert_eq!(
            run.settle_failure.len(),
            failures + 1,
            "{:?}",
            run.settle_failure
        );
        assert!(!f.persona(&launched.name).unwrap().retired);

        std::fs::remove_dir(&lock).unwrap();
        let repaired = f.settle(&launched.name, &launched).unwrap();
        assert!(repaired.already_ended && !repaired.already_messaged);
        assert_eq!(f.inbox().len(), 1);
        assert!(!f.persona(&launched.name).unwrap().retired);
    }

    #[test]
    fn a_wake_that_fails_fails_the_launch_even_with_a_tint() {
        let f = fixture_full(
            FakeLauncher::default(),
            StubRenderer {
                refuse_wake: true,
                ..Default::default()
            },
            "export TRIBLESPACE_PEERS=none\n",
        );
        let refusal = f.spawn.run(&f.request("Wake refused.")).unwrap_err();
        assert!(format!("{refusal:#}").contains("unreadable"), "{refusal:#}");
        assert!(f.launcher.started.lock().unwrap().is_empty());
    }

    /// The real renderer: the tint reaches the cover's own exact-span
    /// choice, so of two memories over the same span the one about the topic
    /// is the one the wake recalls.
    #[test]
    fn a_tint_chooses_between_memories_of_the_same_span() {
        let f = fixture_with(FakeLauncher::default());
        let memory = crate::memory::Memory::with_storage(f.storage.clone());
        let span = (
            hifitime::Epoch::from_gregorian_utc_hms(2026, 1, 1, 18, 0, 0),
            hifitime::Epoch::from_gregorian_utc_hms(2026, 1, 1, 20, 0, 0),
        );
        let amber = "Under the amber lamp JP played the piano.";
        let walk = "A long walk along the Weser in the rain.";
        memory.create(amber, Some(span), &[]).unwrap();
        memory.create(walk, Some(span), &[]).unwrap();
        let renderer = LibraryRenderer::default();
        let wake = |about: &str| {
            let tint = WakeTint {
                about: about.to_owned(),
                scores: None,
                ..Default::default()
            };
            renderer
                .wake(&f.storage, Some(&tint), PLAIN_MEMORY_CHARS, None)
                .unwrap()
        };
        let tinted = wake("amber lamp piano");
        assert!(tinted.contains(amber) && !tinted.contains(walk), "{tinted}");
        let tinted = wake("walk Weser rain");
        assert!(tinted.contains(walk) && !tinted.contains(amber), "{tinted}");
        // With no memory budget the wake is beliefs and goals alone: how a
        // --cover launch measures them.
        let fixed = renderer.wake(&f.storage, None, 0, None).unwrap();
        assert!(fixed.contains("Beliefs (cover):"), "{fixed}");
        assert!(!fixed.contains(amber) && !fixed.contains(walk), "{fixed}");
    }

    #[test]
    fn a_tint_recalls_current_knowledge_readings_beside_the_journal() {
        let f = fixture();
        let memory = crate::memory::Memory::with_storage(f.storage.clone());
        for day in 1..=16 {
            let start = hifitime::Epoch::from_gregorian_utc_hms(2026, 1, day, 8, 0, 0);
            let end = hifitime::Epoch::from_gregorian_utc_hms(2026, 1, day, 9, 0, 0);
            memory
                .create(
                    &format!(
                        "Journal day {day:02}. The first train passed the house before sunrise."
                    ),
                    Some((start, end)),
                    &[],
                )
                .unwrap();
        }
        let knowledge = crate::knowledge::Knowledge::with_storage(f.storage.clone());
        let curated = "Watch the warp and the orchard.";
        let wake = |cue: &str, chars| {
            LibraryRenderer
                .wake(
                    &f.storage,
                    Some(&WakeTint {
                        about: cue.into(),
                        scores: None,
                        ..Default::default()
                    }),
                    chars,
                    None,
                )
                .unwrap()
        };
        let budget = 1100;
        let before = wake("warp", budget);
        assert!(!before.contains(crate::knowledge::recall::HEADING));
        knowledge
            .create("Standing note", curated, &["cover".into()], false)
            .unwrap();
        let old = knowledge
            .create("Tile sizes", "The stale warp schedule.", &[], false)
            .unwrap();
        let fresh = knowledge
            .edit(
                &format!("{old:x}"),
                Some("The warp schedule uses one tile per block."),
                None,
                &[],
                false,
            )
            .unwrap();
        let discarded = knowledge
            .create("Discarded tile", "A retired warp experiment.", &[], false)
            .unwrap();
        knowledge.archive(&format!("{discarded:x}")).unwrap();
        let orchard = knowledge
            .create(
                "Pruning",
                "Prune an orchard after the leaves fall.",
                &[],
                false,
            )
            .unwrap();
        for (cue, id, absent) in [
            ("warp", fresh, "Prune an orchard"),
            ("orchard", orchard, "one tile per block"),
        ] {
            let text = wake(cue, budget);
            let exact = knowledge.show(&format!("{id:x}"), true).unwrap().value;
            assert!(text.contains(&exact), "{text}");
            assert!(
                !text.contains(absent)
                    && !text.contains("stale warp")
                    && !text.contains("retired warp")
            );
            assert_eq!(text.matches(curated).count(), 1);
            // Whatever a brief reads, its journal is the same, byte for byte,
            // and within the whole budget; the standing beliefs and the
            // readings come after it, the readings in their own allowance.
            let journal_of = |text: &'_ str| -> String {
                let flexible = text.split_once("\nGoals:").unwrap().0;
                flexible
                    .split_once("\nBeliefs (cover):")
                    .map_or(flexible, |(journal, _)| journal)
                    .to_owned()
            };
            let journal = journal_of(&text);
            let (_, readings) = text
                .split_once("\nGoals:")
                .unwrap()
                .0
                .split_once(crate::knowledge::recall::HEADING)
                .unwrap();
            assert_eq!(journal, journal_of(&before));
            assert!(journal.contains("Journal day"));
            assert!(journal.chars().count() <= budget);
            let allowance = crate::knowledge::recall::readings_allowance(budget);
            assert!(readings.chars().count() <= allowance);
            assert!(text.contains(&format!("of up to {allowance} characters, beside")));
            assert_eq!(text, wake(cue, budget));
            let mut opts = crate::orient::WakePairsOptions::default();
            opts.chars = budget;
            opts.about = Some(cue.into());
            let mut lines = String::new();
            crate::orient::Orient::with_storage(f.storage.clone())
                .wake_pairs(
                    &opts,
                    &mut Out::new(&mut |part| {
                        if let Part::Text { text } = part {
                            lines.push_str(&text);
                        }
                        Ok(())
                    }),
                )
                .unwrap();
            assert!(lines
                .lines()
                .map(|s| serde_json::from_str::<serde_json::Value>(s).unwrap())
                .any(
                    |pair| pair["command"] == format!("knowledge show --exact {id:x}")
                        && pair["output"] == exact
                ));
        }
        // Only the current orchard body has strong semantic evidence. The
        // higher scoring stale and archived bodies must never become readings.
        let tint = WakeTint {
            about: "Fruit tree care".into(),
            knowledge_contents: Some(Arc::new(
                [
                    ("The stale warp schedule.", 0.99),
                    ("A retired warp experiment.", 0.98),
                    ("Prune an orchard after the leaves fall.", 0.92),
                ]
                .into_iter()
                .map(|(body, score)| (super::super::text_handle(body), score))
                .collect(),
            )),
            ..Default::default()
        };
        let semantic = LibraryRenderer
            .wake(&f.storage, Some(&tint), budget, None)
            .unwrap();
        assert!(semantic.contains(&knowledge.show(&format!("{orchard:x}"), true).unwrap().value));
        assert!(semantic.contains("Knowledge topic scorer: WeMM"));
        assert!(!semantic.contains("stale warp schedule"));
        assert!(!semantic.contains("retired warp experiment"));
        let coverage_gap = WakeTint {
            about: "warp".into(),
            knowledge_contents: Some(Arc::new(vec![(
                super::super::text_handle("Prune an orchard after the leaves fall."),
                0.1,
            )])),
            ..Default::default()
        };
        let supplemented = LibraryRenderer
            .wake(&f.storage, Some(&coverage_gap), budget, None)
            .unwrap();
        assert!(supplemented.contains(&knowledge.show(&format!("{fresh:x}"), true).unwrap().value));
        assert!(supplemented.contains("lexical matches without semantic rows"));
        assert!(!wake("warp", 80).contains(crate::knowledge::recall::HEADING));
        for cue in ["", "unmatchedkeyword"] {
            let broad = wake(cue, budget);
            assert!(broad.contains(curated) && !broad.contains("one tile per block"));
        }
        let personal = LibraryRenderer.wake(&f.storage, None, 0, None).unwrap();
        assert!(personal.contains(curated) && personal.contains("Beliefs (cover):"));
        // With no budget a tinted wake is the standing beliefs and goals: the
        // standing cover is outside the budget, as in a personal wake.
        let zero = wake("warp", 0);
        assert_eq!(zero.matches(curated).count(), 1);
        assert!(zero.contains("Beliefs (cover):") && zero.contains("Goals:"));
        assert!(!zero.contains(crate::knowledge::recall::HEADING) && !zero.contains("Journal day"));
        // A reading too long for the allowance is named, never clipped.
        let long = knowledge
            .create("Warp manual", &"warp ".repeat(400), &[], false)
            .unwrap();
        let text = wake("warp", budget);
        assert!(!text.contains("Warp manual"));
        assert!(text.contains("didn't fit the") && text.contains(&format!("{long:x}")));
    }

    /// What a zooid is told beyond its launch facts lives in editable beliefs,
    /// not in Spawn's source (JP, 3 Dec 2026: "there should be no hardcoded
    /// instructions"). So a cover belief reaches a task zooid as a standing
    /// belief, beside the readings its brief selects: hosted in its prompt,
    /// local in the wake pairs Drive asks Orient for. An edit reaches the next
    /// launch with no rebuild, and an earlier launch's recorded input stays
    /// what it was. Where it appears matters: a cover belief can also come in
    /// as one of the brief's readings, which says nothing about the standing
    /// cover.
    #[test]
    fn a_cover_belief_reaches_every_first_wake_at_its_current_revision() {
        let f = fixture_full(
            FakeLauncher::default(),
            LibraryRenderer,
            "export TRIBLESPACE_PEERS=none\n",
        );
        let knowledge = crate::knowledge::Knowledge::with_storage(f.storage.clone());
        let first = "Leave the campsite cleaner than you found it.";
        let second = "Leave the riverbank quieter than you found it.";
        let belief = knowledge
            .create("Scratch standing belief", first, &["cover".into()], false)
            .unwrap();
        knowledge
            .create("Brakes", "Bicycle brake pads wear unevenly.", &[], false)
            .unwrap();
        // The hosted prompt's standing section: after its heading, before the
        // brief's readings.
        let standing = |prompt: &str| -> String {
            let (_, rest) = prompt.split_once("Beliefs (cover):").expect(prompt);
            rest.split_once(crate::knowledge::recall::HEADING)
                .map_or(rest, |(standing, _)| standing)
                .to_owned()
        };
        // Drive's own call for a local zooid's wake (drive src/context.rs
        // read_cover): pairs, the brief's cue and --keep-standing-beliefs. A
        // standing belief is `knowledge show <revision>`; a reading is
        // `knowledge show --exact <revision>`.
        let local_pairs = |cue: &str| -> Vec<(String, String)> {
            let mut opts = crate::orient::WakePairsOptions::default();
            opts.chars = PLAIN_MEMORY_CHARS;
            opts.about = Some(cue.into());
            opts.keep_standing_beliefs = true;
            let mut lines = String::new();
            crate::orient::Orient::with_storage(f.storage.clone())
                .wake_pairs(
                    &opts,
                    &mut Out::new(&mut |part| {
                        if let Part::Text { text } = part {
                            lines.push_str(&text);
                        }
                        Ok(())
                    }),
                )
                .unwrap();
            lines
                .lines()
                .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
                .map(|pair| {
                    let text = |key: &str| pair[key].as_str().unwrap_or_default().to_owned();
                    (text("command"), text("output"))
                })
                .collect()
        };
        let carries = |pairs: &[(String, String)], body: &str| -> Vec<String> {
            pairs
                .iter()
                .filter(|(_, output)| output.contains(body))
                .map(|(command, _)| command.clone())
                .collect()
        };

        let brief = "Tune the bicycle brakes.";
        let launched = f.spawn.run(&f.request(brief)).unwrap();
        let prompt = prompt_of(&f, 0);
        assert!(prompt.contains("Bicycle brake pads"), "{prompt}");
        assert!(standing(&prompt).contains(first), "{prompt}");
        assert_eq!(prompt.matches(first).count(), 1, "{prompt}");
        let local = local_pairs(brief);
        assert_eq!(
            carries(&local, first),
            [format!("knowledge show {belief:x}")]
        );
        assert_eq!(carries(&local, "Bicycle brake pads").len(), 1, "{local:?}");

        let edited = knowledge
            .edit(&format!("{belief:x}"), Some(second), None, &[], false)
            .unwrap();
        let brief = "Oil the bicycle brakes.";
        f.spawn.run(&f.request(brief)).unwrap();
        let prompt = prompt_of(&f, 1);
        assert!(standing(&prompt).contains(second), "{prompt}");
        assert!(!prompt.contains(first), "{prompt}");
        let local = local_pairs(brief);
        assert_eq!(
            carries(&local, second),
            [format!("knowledge show {edited:x}")]
        );
        assert!(carries(&local, first).is_empty(), "{local:?}");
        // The first launch's input is still the one it was given.
        let recorded = f.spawn.show(&launched.name).unwrap().runs[0].prompt[0];
        assert_eq!(recorded, super::super::text_handle(&prompt_of(&f, 0)));
        assert!(prompt_of(&f, 0).contains(first));
    }

    #[test]
    fn a_tint_that_fails_keeps_the_lexical_cue() {
        let f = fixture_full(
            FakeLauncher::default(),
            StubRenderer {
                refuse_tint: true,
                ..Default::default()
            },
            "export TRIBLESPACE_PEERS=none\n",
        );
        let launched = f.spawn.run(&f.request("Tint refused.")).unwrap();
        let why = launched.lexical_fallback.clone().unwrap();
        assert!(why.contains("WeMM"), "{why}");
        let prompt = std::fs::read_to_string(
            f.launcher.started.lock().unwrap()[0]
                .script
                .with_extension("prompt"),
        )
        .unwrap();
        assert!(prompt.contains("STUB-WAKE about Tint refused."));
        assert_eq!(prompt.matches("STUB-WAKE").count(), 1);
        let run = &f.spawn.show(&launched.name).unwrap().runs[0];
        assert!(run.untinted.is_empty());
        assert_eq!(run.lexical_fallback, [why]);
    }

    #[test]
    fn a_tint_that_panics_keeps_the_lexical_cue() {
        let f = fixture_full(
            FakeLauncher::default(),
            StubRenderer {
                panic_tint: true,
                ..Default::default()
            },
            "export TRIBLESPACE_PEERS=none\n",
        );
        let launched = f.spawn.run(&f.request("Tint panics.")).unwrap();
        let why = launched.lexical_fallback.clone().unwrap();
        assert!(why.contains("tint panicked"), "{why}");
        assert!(why.contains("BufferTooBig"), "{why}");
        let prompt = std::fs::read_to_string(
            f.launcher.started.lock().unwrap()[0]
                .script
                .with_extension("prompt"),
        )
        .unwrap();
        assert!(prompt.contains("STUB-WAKE about Tint panics."));
        let run = &f.spawn.show(&launched.name).unwrap().runs[0];
        assert!(run.untinted.is_empty());
        assert_eq!(run.lexical_fallback, [why]);
    }

    #[test]
    fn a_launch_refuses_when_the_colony_file_routes_what_it_did_not_resolve() {
        let f = fixture_full(
            FakeLauncher::default(),
            StubRenderer::default(),
            &format!(
                "export TRIBLESPACE_COLLECTION_SPAWN=blake3:{}\n",
                "0".repeat(64)
            ),
        );
        let error = f.spawn.run(&f.request("Unrouted.")).unwrap_err();
        let text = format!("{error:#}");
        assert!(text.contains("TRIBLESPACE_COLLECTION_SPAWN"), "{text}");
        assert!(text.contains("signer-private"), "{text}");
        assert!(f.launcher.started.lock().unwrap().is_empty());
        assert!(f.spawn.list().unwrap().is_empty());
    }

    #[test]
    fn the_unit_script_pins_no_route_the_launch_did_not_resolve() {
        // The fixture has no routes: the script exports none, so its zooid
        // and settlement open the same private collections the launch did.
        let f = fixture();
        f.spawn.run(&f.request("No routes.")).unwrap();
        let script = f.script(0);
        assert!(
            !script.contains("export TRIBLESPACE_COLLECTION_"),
            "{script}"
        );
        assert!(script.contains("--strict-mcp-config"));
        assert!(script.contains("--output-format stream-json < <("));
    }

    #[test]
    fn a_claude_zooid_gets_its_own_faculties_server_and_nothing_ambient() {
        let f = fixture();
        let launched = f.spawn.run(&f.request("MCP task.")).unwrap();
        let script = f.script(0);
        let unit = f.launcher.started.lock().unwrap()[0].clone();
        let config = f
            .directory
            .path()
            .join("state")
            .join(format!("{}.mcp.json", launched.name));
        // The per-run config, under strict mode, so nothing ambient loads.
        assert!(
            script.contains(&format!(
                "--strict-mcp-config --mcp-config {} ",
                config.display()
            )),
            "{script}"
        );
        let parsed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
        assert_eq!(
            parsed,
            serde_json::json!({"mcpServers": {"faculties": {
                "type": "stdio",
                "command": "/bin/bash",
                "args": [unit.script.display().to_string(), "mcp"],
            }}})
        );
        // The server is the script itself, so it gets the CLI's environment:
        // the colony file, the pinned routes, PILE, the key and the persona.
        // Its stderr goes to the run's log, so a failed start is visible;
        // its stdout is untouched, because it is the protocol channel.
        let faculties = f.directory.path().join("bin").join("faculties");
        let mcp = script
            .find(&format!(
                "if [ \"${{1:-}}\" = mcp ]; then exec {} mcp 2>> {}; fi\n",
                faculties.display(),
                unit.log.display()
            ))
            .unwrap_or_else(|| panic!("{script}"));
        assert!(script.find(&format!("PERSONA={}", launched.name)).unwrap() < mcp);
        assert!(script.find(". ").unwrap() < mcp);
        assert!(!f
            .directory
            .path()
            .join("state")
            .join("empty-mcp.json")
            .exists());
        let run = &f.spawn.show(&launched.name).unwrap().runs[0];
        assert_eq!(run.model, ["claude-opus-5-5"]);
        assert!(run.model_unset.is_empty());
        assert_eq!(launched.model.as_deref(), Some("claude-opus-5-5"));
    }

    fn hook(
        f: &Fixture,
        launched: &Launched,
        hook: InboxHook,
        active: bool,
        now: u64,
    ) -> InboxAnswer {
        f.spawn.inbox(&InboxRequest {
            name: launched.name.clone(),
            run: launched.run,
            hook,
            stop_hook_active: active,
            now,
        })
    }

    fn context(answer: &InboxAnswer) -> String {
        let output = answer.output.as_ref().expect("an answer");
        assert_eq!(output["hookSpecificOutput"]["hookEventName"], "PostToolUse");
        output["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    fn blocked(answer: &InboxAnswer) -> String {
        let output = answer.output.as_ref().expect("an answer");
        assert_eq!(output["decision"], "block");
        assert_eq!(output.as_object().unwrap().len(), 2, "{output}");
        output["reason"].as_str().unwrap().to_owned()
    }

    #[test]
    fn the_inbox_hooks_show_unread_messages_without_acknowledging_them() {
        let f = fixture();
        let launched = f.spawn.run(&f.request("Mail while working.")).unwrap();
        let t = 1_800_000_000;
        // Nothing unread: both hooks print nothing.
        assert_eq!(
            hook(&f, &launched, InboxHook::Stop, false, t),
            InboxAnswer::default()
        );
        assert_eq!(
            hook(&f, &launched, InboxHook::Post, false, t),
            InboxAnswer::default()
        );

        let messages = crate::message::Message::with_storage(f.storage.clone());
        let send = |text: &str| {
            messages
                .send(&crate::message::SendOptions {
                    from: "agent-cc",
                    to: &launched.name,
                    text,
                })
                .unwrap()
                .id
        };
        let first = send("Stay source-only: no hardware.");
        // Within a minute of the last read, post opens nothing and says nothing.
        assert_eq!(
            hook(&f, &launched, InboxHook::Post, false, t + 59),
            InboxAnswer::default()
        );
        // A minute on, it shows the new message once.
        let shown = context(&hook(&f, &launched, InboxHook::Post, false, t + 60));
        assert!(
            shown.contains(&format!(
                "message {first:x} from agent-cc:\nStay source-only: no hardware."
            )),
            "{shown}"
        );
        assert!(shown.contains("message_ack"), "{shown}");
        // Already shown: a later read finds nothing new to show.
        assert_eq!(
            hook(&f, &launched, InboxHook::Post, false, t + 200),
            InboxAnswer::default()
        );
        // A newer message is shown alone.
        let second = send("And one more thing.");
        let shown = context(&hook(&f, &launched, InboxHook::Post, false, t + 300));
        assert!(
            shown.contains(&format!("{second:x}")) && !shown.contains(&format!("{first:x}")),
            "{shown}"
        );

        // Showing acknowledged nothing: stop blocks once, naming both.
        let reason = blocked(&hook(&f, &launched, InboxHook::Stop, false, t + 301));
        for (id, text) in [
            (first, "Stay source-only: no hardware."),
            (second, "And one more thing."),
        ] {
            assert!(
                reason.contains(&format!("message {id:x} from agent-cc:\n{text}")),
                "{reason}"
            );
        }
        assert!(
            reason.contains("2 message(s)") && reason.contains("give the whole report again"),
            "{reason}"
        );
        // Continuing from that block, the end is allowed.
        assert_eq!(
            hook(&f, &launched, InboxHook::Stop, true, t + 302),
            InboxAnswer::default()
        );

        // Acknowledged by the zooid, nothing blocks.
        messages.ack(&format!("{first:x}"), &launched.name).unwrap();
        messages
            .ack(&format!("{second:x}"), &launched.name)
            .unwrap();
        assert_eq!(
            hook(&f, &launched, InboxHook::Stop, false, t + 303),
            InboxAnswer::default()
        );
    }

    #[test]
    fn a_new_run_of_the_same_zooid_starts_its_inbox_state_afresh() {
        let f = fixture();
        let launched = f.spawn.run(&f.request("Run twice.")).unwrap();
        let messages = crate::message::Message::with_storage(f.storage.clone());
        let id = messages
            .send(&crate::message::SendOptions {
                from: "agent-cc",
                to: &launched.name,
                text: "Read me.",
            })
            .unwrap()
            .id;
        let t = 1_800_000_000;
        assert!(
            context(&hook(&f, &launched, InboxHook::Post, false, t)).contains(&format!("{id:x}"))
        );
        // A later run under the same name is neither throttled by nor
        // silenced by the earlier run's state.
        let mut later = launched.clone();
        later.run = Id::new([0x42; 16]).unwrap();
        assert!(
            context(&hook(&f, &later, InboxHook::Post, false, t + 1)).contains(&format!("{id:x}"))
        );
        // A clock that went back is not throttled forever.
        assert_eq!(
            hook(&f, &later, InboxHook::Post, false, t - 1000),
            InboxAnswer::default()
        );
        // An unreadable state file is logged and replaced.
        let state = f
            .directory
            .path()
            .join("state")
            .join(format!("{}.inbox.json", launched.name));
        std::fs::write(&state, "not json").unwrap();
        let answer = hook(&f, &later, InboxHook::Post, false, t + 2);
        assert!(context(&answer).contains(&format!("{id:x}")));
        assert!(answer.warning.unwrap().contains("unreadable"));
    }

    #[test]
    fn an_unreadable_inbox_blocks_a_stop_once_and_is_only_logged_by_a_post() {
        let f = fixture();
        let launched = f.spawn.run(&f.request("Broken inbox.")).unwrap();
        let broken = Spawn::new(
            Storage::new(f.directory.path().join("no-such.pile"), None),
            f.spawn.launch.clone(),
        );
        let request = |hook, active| InboxRequest {
            name: launched.name.clone(),
            run: launched.run,
            hook,
            stop_hook_active: active,
            now: 1_800_000_000,
        };
        let stop = broken.inbox(&request(InboxHook::Stop, false));
        let reason = blocked(&stop);
        assert!(
            reason.contains("could not be read") && reason.contains("No such file"),
            "{reason}"
        );
        assert!(stop.warning.is_some());
        assert_eq!(
            broken.inbox(&request(InboxHook::Stop, true)),
            InboxAnswer::default()
        );
        let post = broken.inbox(&request(InboxHook::Post, false));
        assert_eq!(post.output, None);
        assert!(post.warning.unwrap().contains("could not be read"));
    }

    #[test]
    fn a_long_message_is_cut_and_says_where_the_rest_is() {
        let f = fixture();
        let launched = f.spawn.run(&f.request("Long mail.")).unwrap();
        crate::message::Message::with_storage(f.storage.clone())
            .send(&crate::message::SendOptions {
                from: "agent-cc",
                to: &launched.name,
                text: &"x".repeat(INBOX_BODY_CHARS + 10),
            })
            .unwrap();
        let reason = blocked(&hook(&f, &launched, InboxHook::Stop, false, 1));
        assert!(reason.contains(&format!(
            "{}\n[cut at {INBOX_BODY_CHARS} characters",
            "x".repeat(INBOX_BODY_CHARS)
        )));
        assert!(!reason.contains(&"x".repeat(INBOX_BODY_CHARS + 1)));
    }

    #[test]
    fn the_launching_build_comes_first_on_the_zooid_path() {
        let home = Path::new("/h");
        let mut config = LaunchConfig::under_home(home);
        let installed = config.path.clone();
        assert_eq!(config.next_context_path(), installed);
        config.own_build_first(Path::new("/g/releases/x/bin"));
        assert_eq!(config.path, format!("/g/releases/x/bin:{installed}"));
        // A next context starts from the installed build, the launching one last.
        assert_eq!(
            config.next_context_path(),
            format!("{installed}:/g/releases/x/bin")
        );
        // Launching again from the same build does not stack it twice.
        config.own_build_first(Path::new("/g/releases/x/bin"));
        assert_eq!(config.path, format!("/g/releases/x/bin:{installed}"));
        assert_eq!(
            config.next_context_path(),
            format!("{installed}:/g/releases/x/bin")
        );
        // And `faculties` is then found in that build, not on the host.
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("faculties");
        std::fs::write(&bin, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&bin, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        config.own_build_first(dir.path());
        assert_eq!(config.faculties_binary().unwrap(), bin);
    }

    /// A resident's next context is a new launch: its waiter runs the host's
    /// installed `zooid`, so the next context pins the activated build, not
    /// the one that launched the ended context. The ended context's own
    /// settlement stays on the build that launched it. A host with no
    /// installed `zooid` still gets its next context, from the launching
    /// build.
    #[test]
    fn a_next_context_starts_from_the_installed_zooid_and_settlement_from_the_launching_build() {
        use std::os::unix::fs::PermissionsExt as _;
        let f = fixture();
        let dir = f.directory.path();
        let fake_zooid = |bin: &Path, said: &str| {
            std::fs::create_dir_all(bin).unwrap();
            let file = bin.join("zooid");
            std::fs::write(&file, format!("#!/bin/sh\necho \"{said} $*\"\n")).unwrap();
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
            file
        };
        let installed = dir.join("installed");
        let built = dir.join("releases").join("x").join("bin");
        let installed_zooid = fake_zooid(&installed, "installed");
        fake_zooid(&built, "launching");
        let spawn = f.relaunch(|launch| {
            launch.path = format!(
                "{}:/usr/bin:/bin:{}",
                installed.display(),
                dir.join("bin").display()
            );
            launch.own_build_first(&built);
        });
        let launched = spawn.run(&f.request("Next context.")).unwrap();
        // The run records the build that launched it.
        assert_eq!(
            newest_run(&spawn, &launched).launched_by,
            [built.display().to_string()]
        );
        let script = f.launcher.started.lock().unwrap()[0].script.clone();
        let run_as = |arg: &str| {
            let output = std::process::Command::new("/bin/bash")
                .arg(&script)
                .arg(arg)
                .env_clear()
                .output()
                .unwrap();
            String::from_utf8(output.stdout).unwrap()
        };
        let after = format!("{:x}", launched.run);
        let next = run_as("next");
        assert_eq!(
            next,
            format!("installed next-context {} --after {after}\n", launched.name),
            "{}",
            f.script(0)
        );
        let settle = run_as("settle");
        assert!(
            settle.starts_with(&format!("launching settle {} --run {after}", launched.name)),
            "{settle}"
        );
        // Without an installed zooid the launching build starts it.
        std::fs::remove_file(&installed_zooid).unwrap();
        assert_eq!(
            run_as("next"),
            format!("launching next-context {} --after {after}\n", launched.name)
        );
    }

    #[test]
    fn a_launch_without_a_faculties_binary_starts_nothing() {
        let f = fixture();
        let spawn = f.relaunch(|launch| launch.faculties = PathBuf::from("no-such-faculties"));
        let error = format!("{:#}", spawn.run(&f.request("No server.")).unwrap_err());
        assert!(error.contains("no executable no-such-faculties"), "{error}");
        let spawn = f.relaunch(|launch| launch.faculties = PathBuf::from("/nowhere/faculties"));
        let error = format!("{:#}", spawn.run(&f.request("No server.")).unwrap_err());
        assert!(error.contains("not an executable file"), "{error}");
        assert!(f.launcher.started.lock().unwrap().is_empty());
        assert!(f
            .persona(&super::super::name_for(super::super::text_handle(
                "No server."
            )))
            .is_none());
    }

    /// Records one quota reading of `account` at `used` percent, read a
    /// minute ago, its window resetting in an hour.
    fn read_quota(f: &Fixture, provider: Id, account: &str, used: f64) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        crate::quota::operations::Quota::with_storage(f.storage.clone())
            .record(crate::quota::Observation {
                provider,
                account: account.to_owned(),
                window_secs: 604_800,
                used_percent: used,
                resets_at: now + 3_600,
                observed_at: now - 60,
                host: "test".to_owned(),
                bucket: None,
            })
            .unwrap();
    }

    /// `auto` runs on the free codex account's own login, and every codex
    /// run records the account its login draws on.
    #[test]
    fn auto_runs_on_the_chosen_accounts_login_and_the_run_records_it() {
        use crate::schemas::quota::{PROVIDER_CLAUDE, PROVIDER_CODEX};
        let f = fixture();
        let (spent_login, spent) = codex_login(f.directory.path(), "spent.json", "acct-spent");
        let (free_login, free) = codex_login(f.directory.path(), "free.json", "acct-free");
        let spawn = f.relaunch(|launch| {
            launch.codex_auth = vec![spent_login.clone(), free_login.clone()];
        });
        read_quota(&f, PROVIDER_CLAUDE, "claude-account", 50.0);
        read_quota(&f, PROVIDER_CODEX, &spent, 100.0);
        read_quota(&f, PROVIDER_CODEX, &free, 0.0);
        let mut request = f.request("Auto task on accounts.");
        request.provider = Provider::Auto;
        let launched = spawn.run(&request).unwrap();
        assert_eq!(
            launched.provider,
            Provider::Codex,
            "{}",
            launched.provider_reason
        );
        let home = hosted::codex_home(&spawn.launch.state_dir, &launched.name, launched.run);
        assert_eq!(
            std::fs::read_link(home.join("auth.json")).unwrap(),
            free_login
        );
        let run = &spawn.show(&launched.name).unwrap().runs[0];
        assert_eq!(run.account, [free.clone()]);
        assert!(
            run.provider_reason[0].starts_with(&format!("auto chose codex account {}", &free[..8])),
            "{:?}",
            run.provider_reason
        );
        assert!(render_show(&spawn.show(&launched.name).unwrap(), false)
            .contains(&format!("account: {free}")));

        // Asked for by name, codex runs on the default login, and records it.
        let mut request = f.request("Codex task on the default login.");
        request.provider = Provider::Codex;
        let launched = spawn.run(&request).unwrap();
        let home = hosted::codex_home(&spawn.launch.state_dir, &launched.name, launched.run);
        assert_eq!(
            std::fs::read_link(home.join("auth.json")).unwrap(),
            spent_login
        );
        assert_eq!(spawn.show(&launched.name).unwrap().runs[0].account, [spent]);

        // A claude run draws on no codex account.
        let launched = spawn.run(&f.request("Claude task.")).unwrap();
        assert!(spawn.show(&launched.name).unwrap().runs[0]
            .account
            .is_empty());
    }

    #[test]
    fn codex_writes_its_own_report_and_local_is_refused() {
        let f = fixture();
        let mut request = f.request("Codex task.");
        request.provider = Provider::Codex;
        request.effort = "max".to_owned();
        let launched = f.spawn.run(&request).unwrap();
        assert_eq!(launched.provider, Provider::Codex);
        let script = f.script(0);
        assert!(
            script.contains(&format!(
                "exec {} exec --dangerously-bypass-approvals-and-sandbox \
             --skip-git-repo-check -c model_reasoning_effort=xhigh -o {} - < ",
                f.spawn.launch.codex.display(),
                launched.report.display()
            )),
            "{script}"
        );
        assert!(!script.contains(&format!("> {}", launched.report.display())));
        // The inbox hooks are claude's; codex gets neither the flag nor a file.
        assert!(!script.contains("--settings"), "{script}");
        assert!(!f
            .directory
            .path()
            .join("state")
            .join(format!("{}.settings.json", launched.name))
            .exists());
        // Its run's CODEX_HOME: the login linked in, nothing ambient copied.
        let home = hosted::codex_home(&f.spawn.launch.state_dir, &launched.name, launched.run);
        assert!(
            script.contains(&format!("export CODEX_HOME={}\n", home.display())),
            "{script}"
        );
        assert_eq!(
            std::fs::read_link(home.join("auth.json")).unwrap(),
            f.directory.path().join("codex-auth.json")
        );
        let mut entries: Vec<_> = std::fs::read_dir(&home)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        entries.sort();
        assert_eq!(entries, ["auth.json", "config.toml"]);
        // Its config is the faculties server and nothing else.
        let unit = f.launcher.started.lock().unwrap()[0].clone();
        assert_eq!(
            std::fs::read_to_string(home.join("config.toml")).unwrap(),
            codex_mcp_config(&unit.script)
        );
        assert!(script.contains("= mcp ]; then exec "), "{script}");
        // codex writes no claude MCP config.
        assert!(!f
            .directory
            .path()
            .join("state")
            .join(format!("{}.mcp.json", launched.name))
            .exists());
        let run = &f.spawn.show(&launched.name).unwrap().runs[0];
        assert_eq!(run.provider, ["codex"]);
        // No codex model is configured: none is passed, and the run says so.
        assert!(!script.contains(" -m "), "{script}");
        assert!(run.model.is_empty());
        assert_eq!(run.model_unset.len(), 1);
        assert!(run.model_unset[0].contains("SPAWN_CODEX_MODEL"));
        // The provider is not part of the name.
        assert_eq!(
            launched.name,
            super::super::name_for(super::super::text_handle("Codex task."))
        );

        // Without a login nothing starts, and the brief stays relaunchable.
        std::fs::remove_file(f.directory.path().join("codex-auth.json")).unwrap();
        let mut request = f.request("Codex task without a login.");
        request.provider = Provider::Codex;
        let error = format!("{:#}", f.spawn.run(&request).unwrap_err());
        assert!(error.contains("codex is not logged in"), "{error}");
        assert_eq!(f.launcher.started.lock().unwrap().len(), 1);
        assert!(f
            .persona(&super::super::name_for(super::super::text_handle(
                "Codex task without a login."
            )))
            .is_none());

        // A configured codex model is passed and recorded.
        let spawn = f.relaunch(|launch| {
            launch.codex_model = Some("gpt-test".to_owned());
            launch.codex_context_window = Some(872_000);
        });
        let mut request = f.request("Codex task with a model.");
        request.provider = Provider::Codex;
        std::fs::write(f.directory.path().join("codex-auth.json"), "fake login\n").unwrap();
        let launched = spawn.run(&request).unwrap();
        let script = f.script(1);
        assert!(
            script.contains("--skip-git-repo-check -m gpt-test -c model_context_window=872000 -c model_reasoning_effort="),
            "{script}"
        );
        let run = &spawn.show(&launched.name).unwrap().runs[0];
        assert_eq!(run.model, ["gpt-test"]);
        assert!(run.model_unset.is_empty());

        let mut request = f.request("Local task.");
        request.provider = Provider::Local;
        let error = f.spawn.run(&request).unwrap_err();
        assert!(format!("{error:#}").contains("SPAWN_LOCAL_EXECUTOR"));
        assert_eq!(f.launcher.started.lock().unwrap().len(), 2);
        assert!(f
            .persona(&super::super::name_for(super::super::text_handle(
                "Local task."
            )))
            .is_none());
    }

    #[test]
    fn codex_model_and_login_come_from_the_environment_when_set() {
        let home = Path::new("/h");
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| (*value).to_owned())
            }
        };
        let mut config = LaunchConfig::under_home(home);
        config.override_from(env(&[])).unwrap();
        assert_eq!(config.codex_model, None);
        assert_eq!(config.codex_context_window, None);
        assert_eq!(config.codex_auth, [home.join(".codex/auth.json")]);
        let mut window = LaunchConfig::under_home(home);
        window
            .override_from(env(&[("SPAWN_CODEX_CONTEXT_WINDOW", " 872000 ")]))
            .unwrap();
        assert_eq!(window.codex_context_window, Some(872_000));
        // codex reads the window as an i64: 2^63 and above are refused here,
        // not by codex's thread/start.
        for bad in [
            &[("SPAWN_CODEX_CONTEXT_WINDOW", "0")][..],
            &[("SPAWN_CODEX_CONTEXT_WINDOW", "872k")][..],
            &[("SPAWN_CODEX_CONTEXT_WINDOW", "9223372036854775808")][..],
        ] {
            let mut config = LaunchConfig::under_home(home);
            assert!(config.override_from(env(bad)).is_err(), "{bad:?}");
        }
        let mut largest = LaunchConfig::under_home(home);
        largest
            .override_from(env(&[(
                "SPAWN_CODEX_CONTEXT_WINDOW",
                "9223372036854775807",
            )]))
            .unwrap();
        assert_eq!(largest.codex_context_window, Some(i64::MAX as u64));
        let mut config = LaunchConfig::under_home(home);
        config
            .override_from(env(&[
                ("SPAWN_CODEX_MODEL", " gpt-5.2-codex "),
                ("SPAWN_CODEX_AUTH", " /other/auth.json "),
            ]))
            .unwrap();
        assert_eq!(config.codex_model.as_deref(), Some("gpt-5.2-codex"));
        assert_eq!(config.codex_auth, [PathBuf::from("/other/auth.json")]);
        // Several logins, separated as on a PATH; the first is the default.
        let mut several = LaunchConfig::under_home(home);
        several
            .override_from(env(&[(
                "SPAWN_CODEX_AUTH",
                " /a/auth.json: /b/auth.json :",
            )]))
            .unwrap();
        assert_eq!(
            several.codex_auth,
            [PathBuf::from("/a/auth.json"), PathBuf::from("/b/auth.json")]
        );
        // Blank is unset: the default login stays.
        let mut config = LaunchConfig::under_home(home);
        config
            .override_from(env(&[("SPAWN_CODEX_AUTH", "  ")]))
            .unwrap();
        assert_eq!(config.codex_auth, [home.join(".codex/auth.json")]);
    }

    #[test]
    fn mistral_settings_come_from_the_environment_and_a_bad_price_is_refused() {
        let home = Path::new("/h");
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| (*value).to_owned())
            }
        };
        let mut config = LaunchConfig::under_home(home);
        config.override_from(env(&[])).unwrap();
        assert_eq!(config.vibe, PathBuf::from("vibe"));
        assert_eq!(config.mistral_model, "mistral-large-4");
        assert_eq!(
            config.mistral_key_secret,
            "c2c7b31676a61315928103941b04d487"
        );
        assert_eq!(config.mistral_max_price, 2.0);
        config
            .override_from(env(&[
                ("SPAWN_VIBE", " /v/bin/vibe "),
                (
                    "SPAWN_MISTRAL_KEY_SECRET",
                    " 00112233445566778899aabbccddeeff ",
                ),
                ("SPAWN_MISTRAL_MAX_PRICE", " 0.5 "),
            ]))
            .unwrap();
        assert_eq!(config.vibe, PathBuf::from("/v/bin/vibe"));
        assert_eq!(
            config.mistral_key_secret,
            "00112233445566778899aabbccddeeff"
        );
        assert_eq!(config.mistral_max_price, 0.5);
        for bad in ["0", "-1", "lots", "inf", "NaN"] {
            let mut config = LaunchConfig::under_home(home);
            let pairs: &'static [(&'static str, &'static str)] = match bad {
                "0" => &[("SPAWN_MISTRAL_MAX_PRICE", "0")],
                "-1" => &[("SPAWN_MISTRAL_MAX_PRICE", "-1")],
                "lots" => &[("SPAWN_MISTRAL_MAX_PRICE", "lots")],
                "inf" => &[("SPAWN_MISTRAL_MAX_PRICE", "inf")],
                _ => &[("SPAWN_MISTRAL_MAX_PRICE", "NaN")],
            };
            assert!(config.override_from(env(pairs)).is_err(), "{bad}");
        }
    }

    #[test]
    fn mistral_parses_and_auto_never_chooses_it() {
        assert_eq!(Provider::parse(" Mistral ").unwrap(), Provider::Mistral);
        assert_eq!(Provider::Mistral.name(), "mistral");
        for name in Provider::NAMES {
            assert_eq!(Provider::parse(name).unwrap().name(), name);
        }
        use crate::schemas::quota::PROVIDER_CLAUDE;
        let hour = 3_600 * 1_000_000_000_i128;
        let now = 100 * hour;
        let view = |groups| crate::quota::operations::QuotaView {
            now,
            examined: 0,
            groups,
            status_examined: 0,
            statuses: vec![],
            status_error: None,
        };
        // A provider with all its quota left that is not claude or codex is
        // never a candidate: auto picks the nearly spent claude.
        let other = Id::new([9; 16]).unwrap();
        let Choice {
            provider: chosen,
            reason: why,
            ..
        } = choose_provider(
            &view(vec![
                group(PROVIDER_CLAUDE, 99.0, now - hour, now + hour),
                group(other, 0.0, now - hour, now + hour),
            ]),
            &ambient_offers(),
        )
        .unwrap();
        assert_eq!(chosen, Provider::Claude);
        assert!(!why.contains("mistral"), "{why}");
        // With nothing known, auto refuses rather than falling to mistral.
        let error = format!(
            "{:#}",
            choose_provider(&view(vec![]), &ambient_offers()).unwrap_err()
        );
        assert!(!error.contains("mistral"), "{error}");
    }

    #[test]
    fn a_policy_provider_never_reaches_an_agent_command_line() {
        let f = fixture();
        let files = RunFiles {
            name: "n".to_owned(),
            workdir: PathBuf::from("/w"),
            script: PathBuf::from("/s/n.sh"),
            prompt: PathBuf::from("/s/n.prompt"),
            report: PathBuf::from("/s/n.report"),
            mcp_config: PathBuf::from("/s/n.mcp.json"),
            settings: PathBuf::from("/s/n.settings.json"),
            codex_home: PathBuf::from("/s/n.codex"),
            vibe_home: PathBuf::from("/s/n.vibe"),
            vibe_out: PathBuf::from("/s/n.vibe-out"),
            agy_home: PathBuf::from("/s/n.agy"),
            agy_conversation: None,
            resume: None,
            brief: PathBuf::from("/s/n.brief"),
            spawner: "s".to_owned(),
            fed: false,
            claude_session: None,
        };
        for provider in [Provider::Auto, Provider::Local] {
            assert!(f.spawn.agent(provider, "high", &files).is_err());
        }
        let line = f.spawn.agent(Provider::Mistral, "high", &files).unwrap();
        assert_eq!(line.argv[0], f.spawn.launch.vibe.display().to_string());
        assert!(!line.argv.iter().any(|word| word.contains("claude")));
        // The key is named by its Secrets version only: no argument and no
        // exported variable carries a key.
        assert!(!line
            .argv
            .iter()
            .any(|word| word.contains("MISTRAL_API_KEY")));
        assert_eq!(line.env, [("VIBE_HOME".to_owned(), "/s/n.vibe".to_owned())]);
        assert_eq!(
            line.secrets,
            [(
                "MISTRAL_API_KEY".to_owned(),
                "c2c7b31676a61315928103941b04d487".to_owned()
            )]
        );
        assert!(line.stdout_is_report);
    }

    #[test]
    fn a_mistral_zooid_runs_vibe_with_its_own_home_and_the_key_read_in_the_unit() {
        let f = fixture();
        let mut request = f.request("Mistral task.");
        request.provider = Provider::Mistral;
        let state = f.directory.path().join("state");
        let name = super::super::name_for(super::super::text_handle("Mistral task."));
        let legacy = state.join(format!("{name}.vibe-out"));
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("export.json"), "stale").unwrap();
        let launched = f.spawn.run(&request).unwrap();
        assert_eq!(launched.provider, Provider::Mistral);
        assert_eq!(launched.provider_reason, "mistral was asked for");
        let home = state
            .canonicalize()
            .unwrap()
            .join(format!("{name}.{:x}.vibe", launched.run));
        let out = home.join("output");
        assert!(!out.join("export.json").exists());
        assert_eq!(
            std::fs::read_to_string(legacy.join("export.json")).unwrap(),
            "stale"
        );
        let script = f.script(0);
        let prompt = state.join(format!("{name}.prompt"));
        let workdir = std::fs::canonicalize(f.directory.path().join("lane")).unwrap();
        assert!(
            script.contains(&format!(
                "exec {} --workdir {} --trust --auto-approve --model mistral-large-4 \
                 --max-price 2 --output text --output-dir {} --prompt-file {} < {} > {}\n",
                f.spawn.launch.vibe.display(),
                workdir.display(),
                out.display(),
                prompt.display(),
                prompt.display(),
                launched.report.display()
            )),
            "{script}"
        );
        // The key: unset for every branch, read from Secrets for the agent
        // only, after settlement and the MCP server have branched off.
        let unset = script
            .find("unset CLAUDECODE CLAUDE_CODE_ENTRYPOINT MISTRAL_API_KEY ${!TRIBLESPACE_@}\n")
            .unwrap();
        let read = script
            .find("MISTRAL_API_KEY=$(secrets get --secret c2c7b31676a61315928103941b04d487) && ")
            .unwrap();
        let settle = script.find("= settle ]").unwrap();
        let mcp = script.find("= mcp ]").unwrap();
        let exec = script
            .find(&format!("exec {}", f.spawn.launch.vibe.display()))
            .unwrap();
        assert!(
            unset < settle && settle < mcp && mcp < read && read < exec,
            "{script}"
        );
        assert!(
            script.contains(
                " || { echo \"zooid: reading MISTRAL_API_KEY from Secrets failed\" >&2; \
                 exit 77; }\nexport MISTRAL_API_KEY\n"
            ),
            "{script}"
        );
        assert_eq!(script.matches("MISTRAL_API_KEY=").count(), 1, "{script}");
        assert!(script.contains(&format!("export VIBE_HOME={}\n", home.display())));
        // Settlement reads vibe's export for the usage.
        assert!(
            script.contains(&format!(" --usage {}\n", out.join("export.json").display())),
            "{script}"
        );
        // The vibe home holds only the configuration spawn wrote.
        let unit = f.launcher.started.lock().unwrap()[0].clone();
        let config = std::fs::read_to_string(home.join("config.toml")).unwrap();
        assert_eq!(config, vibe_config(&unit.script, "mistral-large-4", "high"));
        assert!(!state.join(format!("{name}.mcp.json")).exists());
        assert!(!state.join(format!("{name}.codex")).exists());
        let run = &f.spawn.show(&launched.name).unwrap().runs[0];
        assert_eq!(run.provider, ["mistral"]);
        assert_eq!(run.model, ["mistral-large-4"]);
        assert_eq!(run.vibe_home, [home.to_str().unwrap()]);

        // Settlement records usage and imports the exact session together.
        use crate::archive_vibe::tests::{finished_native, SESSION};
        finished_native(&out.join("session"));
        std::fs::write(
            out.join("export.json"),
            serde_json::json!({
                "schema_version": 1, "session_id": SESSION, "journal_dir": "session",
                "outcome": "finished", "cost_usd": 0.0904,
                "usage": {"input_tokens": 520386, "output_tokens": 1243,
                          "cached_input_tokens": 518144, "total_tokens": 521629},
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(&launched.report, "done\n").unwrap();
        f.spawn
            .settle(&SettleRequest {
                name: launched.name.clone(),
                run: launched.run,
                exit: Exit::from_systemd("exited", "0", "success"),
                report: Some(launched.report.clone()),
                usage: Some(out.join("export.json")),
            })
            .unwrap();
        let view = f.spawn.show(&launched.name).unwrap();
        let run = &view.runs[0];
        assert_eq!(run.input_tokens, [520386]);
        assert_eq!(run.cached_input_tokens, [518144]);
        assert_eq!(run.output_tokens, [1243]);
        assert_eq!(run.cost_usd, [0.0904]);
        assert!(run.settle_failure.is_empty());
        let locator = format!("session/{SESSION}");
        assert_eq!(run.source_locator, [locator.clone()]);
        assert!(!run.archive_imported.is_empty());
        assert_eq!(run.archive_imported, run.archive_end);
        assert!(run.archive_outcome[0].contains("complete coverage"));
        assert!(archived_text(&f, &locator).contains("synthetic answer"));
        let shown = render_show(&view, false);
        assert!(
            shown.contains("tokens: 520386 in (518144 cached), 1243 out"),
            "{shown}"
        );
        assert!(shown.contains("cost: $0.0904"), "{shown}");
    }

    #[test]
    fn a_mistral_settlement_archives_native_partial_and_replays_only_its_bound_inputs() {
        use crate::archive_vibe::{
            tests::{finished_native_for, PREDECESSOR as OTHER_SESSION, SESSION},
            NATIVE_SESSIONS,
        };
        let f = fixture();
        let mut request = f.request("Two Vibe lives.");
        request.provider = Provider::Mistral;
        let first = f.spawn.run(&request).unwrap();
        let first_home = PathBuf::from(&newest_run(&f.spawn, &first).vibe_home[0]);
        let native = first_home.join(NATIVE_SESSIONS).join(SESSION);
        finished_native_for(&native, SESSION);
        set_unit(&f, "inactive");
        settle_as(&f, &first, killed()).unwrap();
        let held = newest_run(&f.spawn, &first);
        assert!(held.archive_outcome[0].contains("partial coverage"));
        assert!(held.archive_imported.is_empty());
        assert_eq!(held.archive_digest.len(), 1);
        let first_locator = format!("session/{SESSION}");
        assert!(archived_text(&f, &first_locator).contains("synthetic answer"));

        let second = f.spawn.run(&request).unwrap();
        let second_home = PathBuf::from(&newest_run(&f.spawn, &second).vibe_home[0]);
        assert_ne!(first_home, second_home);
        let second_native = second_home.join(NATIVE_SESSIONS).join(OTHER_SESSION);
        finished_native_for(&second_native, OTHER_SESSION);
        settle_as(&f, &first, killed()).unwrap();
        let second_locator = format!("session/{OTHER_SESSION}");
        assert!(archived_text(&f, &second_locator).is_empty());
        let first_view = || {
            f.spawn
                .show(&first.name)
                .unwrap()
                .runs
                .into_iter()
                .find(|run| run.id == first.run)
                .unwrap()
        };
        let replay = first_view();
        assert_eq!(replay.archive_digest, held.archive_digest);
        assert_eq!(replay.archive_outcome, held.archive_outcome);
        assert_eq!(told_all(&f, &first.name).len(), 1);

        // A valid JSON metadata change leaves the same UUID and calls, but
        // it is a change to the immutable inputs and settlement must see it.
        std::fs::write(
            native.join("meta.json"),
            serde_json::json!({"session_id": SESSION}).to_string(),
        )
        .unwrap();
        settle_as(&f, &first, killed()).unwrap();
        let replay = first_view();
        assert_eq!(replay.archive_digest, held.archive_digest);
        assert_eq!(replay.signal, held.signal);
        assert!(replay
            .settle_failure
            .iter()
            .any(|why| why.contains("differs from the recorded run inputs")));
        assert!(archived_text(&f, &second_locator).is_empty());

        let output = second_home.join("output");
        finished_native_for(&output.join("session"), OTHER_SESSION);
        std::fs::write(
            output.join("export.json"),
            serde_json::json!({
                "schema_version": 1, "session_id": OTHER_SESSION,
                "journal_dir": "session", "outcome": "price_limit",
            })
            .to_string(),
        )
        .unwrap();
        set_unit(&f, "inactive");
        let exit = Exit::from_systemd("exited", "3", "exit-code");
        settle_as(&f, &second, exit).unwrap();
        let ended = newest_run(&f.spawn, &second);
        assert_eq!(ended.exit_code, [3]);
        assert_eq!(ended.source_locator, [second_locator.clone()]);
        assert!(ended.archive_outcome[0].contains("partial coverage"));
        assert!(ended.archive_outcome[0].contains("price_limit"));
        assert!(ended.archive_imported.is_empty());
        assert!(ended.settle_failure.is_empty());
        assert!(archived_text(&f, &second_locator).contains("synthetic answer"));
    }

    #[test]
    fn a_vibe_export_can_extend_a_bound_prefix_but_cannot_rewrite_it() {
        use crate::archive_vibe::{
            tests::{
                finished_native, finished_with_answer, finished_with_rewritten_prefix,
                partial_native, write_export, SESSION,
            },
            NATIVE_SESSIONS,
        };
        let f = fixture();
        let mut request = f.request("A Vibe prefix followed by an export.");
        request.provider = Provider::Mistral;
        let launched = f.spawn.run(&request).unwrap();
        let home = PathBuf::from(&newest_run(&f.spawn, &launched).vibe_home[0]);
        let native = home.join(NATIVE_SESSIONS).join(SESSION);
        partial_native(&native);
        let locator = format!("session/{SESSION}");
        let settle = || {
            settle_as(&f, &launched, Exit::from_systemd("exited", "0", "success")).unwrap();
            newest_run(&f.spawn, &launched)
        };
        let initial = settle();
        assert!(initial.archive_imported.is_empty());
        assert!(initial.settle_failure.is_empty());
        let before = archived_text(&f, &locator);
        assert!(before.contains("synthetic question"));
        assert!(!before.contains("synthetic answer"));
        assert!(initial.archive_outcome[0].ends_with("trailing bytes held: 1)."));

        // The proof must come from the bound prefix even after the native
        // copy is gone. Both export candidates carry a valid UUID and chain.
        std::fs::remove_dir_all(&native).unwrap();
        let output = home.join("output");
        write_export(&output, SESSION);
        let exported = output.join("session");
        finished_with_rewritten_prefix(&exported);
        let rejected = settle();
        assert!(rejected.archive_imported.is_empty());
        assert_eq!(
            rejected.settle_failure,
            [format!(
                "The Vibe source for session {SESSION} differs from the recorded run inputs. \
                 Nothing was archived by this attempt."
            )]
        );
        assert_eq!(archived_text(&f, &locator), before);

        finished_native(&exported);
        let complete = settle();
        assert_eq!(complete.exit_code, [0]);
        assert_eq!(complete.archive_end, initial.archive_end);
        assert_eq!(complete.archive_digest, initial.archive_digest);
        assert_eq!(complete.archive_imported.len(), 1);
        assert!(complete.archive_imported[0] > initial.archive_end[0]);
        assert!(complete.archive_outcome.iter().any(
            |why| why.contains("complete coverage") && why.contains("export outcome: finished")
        ));
        let after = archived_text(&f, &locator);
        assert!(after.contains("synthetic question") && after.contains("synthetic answer"));
        assert!(!after.contains("rewritten question"));
        assert_eq!(told_all(&f, &launched.name).len(), 1);
        let replay = settle();
        assert_eq!(replay.archive_imported, complete.archive_imported);
        assert_eq!(replay.archive_outcome, complete.archive_outcome);
        assert_eq!(replay.settle_failure, complete.settle_failure);
        assert_eq!(archived_text(&f, &locator), after);

        finished_with_answer(&exported, SESSION, "rewritten answer");
        let replay = settle();
        assert_eq!(replay.archive_imported, complete.archive_imported);
        assert_eq!(replay.settle_failure, rejected.settle_failure);
        assert_eq!(archived_text(&f, &locator), after);
        assert_eq!(told_all(&f, &launched.name).len(), 1);
    }

    #[test]
    fn a_vibe_capture_with_only_the_old_document_digest_can_upgrade_with_its_native_copy() {
        use crate::archive_vibe::{
            self,
            tests::{finished_native, partial_native, write_export, SESSION},
            NATIVE_SESSIONS,
        };
        let f = fixture();
        let mut request = f.request("Upgrade an older Vibe binding.");
        request.provider = Provider::Mistral;
        let launched = f.spawn.run(&request).unwrap();
        let home = PathBuf::from(&newest_run(&f.spawn, &launched).vibe_home[0]);
        partial_native(&home.join(NATIVE_SESSIONS).join(SESSION));
        let held = archive_vibe::project_native_inputs(&home, SESSION, |_| Ok(()))
            .unwrap()
            .unwrap()
            .capture;
        let hash = blake3::Hash::from_hex(&held.documents).unwrap();
        let digest: DigestValue = Inline::new(*hash.as_bytes());
        f.spawn
            .publish(
                entity! { ExclusiveId::force_ref(&launched.run) @
                    attrs::archive_end: held.bytes,
                    attrs::archive_digest: digest,
                }
                .into(),
            )
            .unwrap();
        let output = home.join("output");
        write_export(&output, SESSION);
        finished_native(&output.join("session"));
        settle_as(&f, &launched, killed()).unwrap();
        let run = newest_run(&f.spawn, &launched);
        assert_eq!(run.archive_end, [held.bytes]);
        assert_eq!(run.archive_digest, [digest]);
        assert_eq!(run.archive_imported.len(), 1);
        assert!(run.settle_failure.is_empty());
        assert!(archived_text(&f, &format!("session/{SESSION}")).contains("synthetic answer"));
    }

    #[test]
    fn an_unsupported_vibe_export_preserves_only_matching_native_evidence() {
        use crate::archive_vibe::{
            tests::{finished_native, PREDECESSOR as OTHER_SESSION, SESSION},
            NATIVE_SESSIONS,
        };
        let f = fixture();
        let mut request = f.request("Unsupported Vibe export with a native journal.");
        request.provider = Provider::Mistral;
        let launched = f.spawn.run(&request).unwrap();
        let home = PathBuf::from(&newest_run(&f.spawn, &launched).vibe_home[0]);
        finished_native(&home.join(NATIVE_SESSIONS).join(SESSION));
        let output = home.join("output");
        std::fs::create_dir_all(&output).unwrap();
        let export = output.join("export.json");
        let write_unknown = |session| {
            std::fs::write(
                &export,
                serde_json::json!({
                    "schema_version": 1, "session_id": session, "journal_dir": "session",
                    "outcome": "a_new_outcome",
                })
                .to_string(),
            )
            .unwrap();
        };
        let settle = || {
            settle_as(&f, &launched, Exit::from_systemd("exited", "0", "success")).unwrap();
            newest_run(&f.spawn, &launched)
        };
        write_unknown(SESSION);
        let native = settle();
        assert_eq!(native.exit_code, [0]);
        assert!(native.settle_failure.is_empty());
        assert!(native.archive_imported.is_empty());
        assert!(native.archive_outcome[0].contains("partial coverage"));
        assert!(native.archive_outcome[0]
            .ends_with("The export metadata is unsupported; coverage is from the native journal."));
        let locator = format!("session/{SESSION}");
        let archived = archived_text(&f, &locator);
        assert!(archived.contains("synthetic answer"));

        std::fs::write(&export, "{").unwrap();
        let replay = settle();
        assert_eq!(replay.archive_outcome, native.archive_outcome);
        assert!(replay.settle_failure.is_empty());
        assert_eq!(archived_text(&f, &locator), archived);

        write_unknown(OTHER_SESSION);
        let conflicting = settle();
        assert!(conflicting.archive_imported.is_empty());
        assert!(conflicting.settle_failure[0].ends_with("identify different sessions"));
        assert!(archived_text(&f, &format!("session/{OTHER_SESSION}")).is_empty());
        assert_eq!(archived_text(&f, &locator), archived);
        assert_eq!(told_all(&f, &launched.name).len(), 1);
    }

    /// A stand-in for what agy leaves after one run: its result object as
    /// the report, and the conversation's transcript in the zooid's home.
    fn agy_ran(home: &Path, report: &Path, conversation: &str, occupancies: &[u64]) {
        let path = super::super::agy::transcript(home, conversation).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut lines = vec![format!(
            r#"{{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-11-26T00:00:00Z","content":"brief of {conversation}"}}"#
        )];
        lines.extend(occupancies.iter().enumerate().map(|(step, &occupancy)| {
            if occupancy == SUMMARY {
                return checkpoint(step as u64 + 1);
            }
            format!(
                r#"{{"step_index":{},"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-26T00:00:0{}Z","content":"reply at {occupancy}","input_tokens":1000,"cache_read_tokens":{},"output_tokens":10}}"#,
                step + 1,
                step + 1,
                occupancy - 1000
            )
        }));
        std::fs::write(&path, lines.join("\n") + "\n").unwrap();
        std::fs::write(
            report,
            format!(
                r#"{{"conversation_id":"{conversation}","status":"SUCCESS","response":"the report","num_turns":1,"usage":{{"input_tokens":3000,"output_tokens":30,"thinking_tokens":0,"cache_read_tokens":40000,"total_tokens":43030}}}}"#
            ),
        )
        .unwrap();
    }

    fn archive_thread(f: &Fixture, locator: &str) -> String {
        let mut text = String::new();
        let mut collect = |part: Part| {
            if let Part::Text { text: part } = part {
                text.push_str(&part);
            }
            Ok(())
        };
        crate::archive::Archive::with_storage(f.spawn.storage.clone())
            .thread(
                locator,
                100,
                None,
                crate::archive::Reading::default(),
                &mut Out::new(&mut collect),
            )
            .unwrap();
        text
    }

    #[test]
    fn an_agy_zooid_runs_in_its_own_home_and_resumes_its_conversation_while_it_has_room() {
        let f = fixture();
        let mut request = f.request("Agy task.");
        request.provider = Provider::Agy;
        let launched = f.spawn.run(&request).unwrap();
        assert_eq!(launched.provider, Provider::Agy);
        assert_eq!(launched.agy_resume.conversation, None);
        assert!(launched.agy_resume.reason.contains("no earlier agy run"));
        let state = f.directory.path().join("state");
        let name = launched.name.clone();
        let home = state.join(format!("{name}.agy"));
        let script = f.script(0);
        let workdir = std::fs::canonicalize(f.directory.path().join("lane")).unwrap();
        let settings = state.join(format!("{name}.settings.json"));
        // Every agy zooid is fed (no kinds of zooid): its input is the
        // feeder's stream, never a `--print=` argument.
        assert!(
            script.contains(&format!(
                "exec {} --input-format stream-json --output-format stream-json \
                 --dangerously-skip-permissions --disable-slash-commands --effort high \
                 --settings {} ",
                f.spawn.launch.agy.display(),
                settings.display(),
            )),
            "{script}"
        );
        assert!(!script.contains("--print="), "{script}");
        // The real home first, for settlement, the inbox and the MCP
        // server; the zooid's own only for agy.
        let real = f.directory.path().display().to_string();
        let restore = script.find(&format!("export HOME={real}\n")).unwrap();
        let settle = script.find("= settle ]").unwrap();
        let own = script
            .find(&format!("export HOME={}\n", home.display()))
            .unwrap();
        assert!(restore < settle && settle < own, "{script}");
        assert!(
            script.contains("export AGY_CLI_AUTO_COMPACT_OVERRIDE='100%'\n"),
            "{script}"
        );
        assert_eq!(
            std::fs::read_to_string(&settings).unwrap(),
            super::super::agy::settings(&workdir)
        );
        let unit = f.launcher.started.lock().unwrap()[0].clone();
        assert_eq!(
            std::fs::read_to_string(home.join(".gemini/config/hooks.json")).unwrap(),
            super::super::agy::hooks_config(&unit.script, true, 0)
        );
        assert_eq!(
            std::fs::read_link(home.join(".gitconfig")).unwrap(),
            f.directory.path().join(".gitconfig")
        );
        assert!(!home.join(format!("state/{name}.agy")).exists());

        // Settlement: the reply, agy's usage and its conversation.
        agy_ran(&home, &launched.report, "c-1", &[50_000, 120_000]);
        f.spawn
            .settle(&SettleRequest {
                name: name.clone(),
                run: launched.run,
                exit: Exit::from_systemd("exited", "0", "success"),
                report: Some(launched.report.clone()),
                usage: None,
            })
            .unwrap();
        let run = &f.spawn.show(&name).unwrap().runs[0];
        assert_eq!(run.report_text.as_deref(), Some("the report"));
        assert_eq!(run.source_locator, ["session/c-1"]);
        assert_eq!(run.input_tokens, [43000]);
        assert_eq!(run.cached_input_tokens, [40000]);
        assert_eq!(run.output_tokens, [30]);
        assert_eq!(run.first_call_input_tokens, [50_000]);
        assert!(run.settle_failure.is_empty(), "{:?}", run.settle_failure);
        // Archived as it ended, and found by the run's own locator.
        let told = f.told(&name);
        assert!(
            told.contains("Its conversation c-1 was archived ("),
            "{told}"
        );
        let thread = archive_thread(&f, "session/c-1");
        assert!(thread.contains("reply at 120000"), "{thread}");

        // The same zooid again, once its unit is gone: its context has room,
        // so it continues.
        set_unit(&f, "inactive");
        let again = f.spawn.run(&request).unwrap();
        assert_eq!(again.name, name);
        assert_eq!(again.agy_resume.conversation.as_deref(), Some("c-1"));
        // Its hooks judge only its own part of the conversation, from the
        // byte the transcript held at its launch.
        let start = again.agy_resume.start.unwrap();
        assert!(start > 0);
        let unit = f.launcher.started.lock().unwrap()[1].clone();
        assert_eq!(
            std::fs::read_to_string(home.join(".gemini/config/hooks.json")).unwrap(),
            super::super::agy::hooks_config(&unit.script, true, start)
        );
        let script = f.script(1);
        assert!(script.contains("--conversation c-1 < <("), "{script}");
        let prompt = std::fs::read_to_string(launched.report.with_extension("prompt")).unwrap();
        assert!(
            prompt.contains("your own conversation c-1, continued"),
            "{prompt}"
        );
        assert!(!prompt.contains("# Wake"), "{prompt}");
        let run = &f.spawn.show(&name).unwrap().runs[1];
        assert!(run.provider_reason[0].contains("continues conversation c-1"));

        // Settling the first run again (an archive retry) while the second
        // contexts leaves the second's persona live, and re-imports nothing new.
        f.spawn
            .settle(&SettleRequest {
                name: name.clone(),
                run: launched.run,
                exit: Exit::from_systemd("exited", "0", "success"),
                report: Some(launched.report.clone()),
                usage: None,
            })
            .unwrap();
        let state = Relations::with_storage(f.spawn.storage.clone())
            .person_state(&name)
            .unwrap()
            .unwrap();
        assert!(
            !state.retired,
            "a replayed settlement retired the live successor"
        );
        // Not at rest, so nothing would retire it: no guard was needed.
        assert!(archive_thread(&f, "session/c-1").contains("reply at 120000"));

        // agy summarises that context, which ends it: the next run wakes
        // fresh.
        agy_ran(
            &home,
            &again.report,
            "c-1",
            &[50_000, 120_000, 400_000, SUMMARY],
        );
        f.spawn
            .settle(&SettleRequest {
                name: name.clone(),
                run: again.run,
                exit: Exit::from_systemd("exited", "0", "success"),
                report: Some(again.report.clone()),
                usage: None,
            })
            .unwrap();
        let thread = archive_thread(&f, "session/c-1");
        assert!(thread.contains("reply at 400000"), "{thread}");
        set_unit(&f, "inactive");
        let third = f.spawn.run(&request).unwrap();
        assert_eq!(third.agy_resume.conversation, None);
        assert!(
            third.agy_resume.reason.contains(&format!(
                "ended its context: run {:x}'s settlement recorded that agy summarised it",
                again.run
            )),
            "{}",
            third.agy_resume.reason
        );
        assert!(!f.script(2).contains("--conversation"));
        let prompt = std::fs::read_to_string(third.report.with_extension("prompt")).unwrap();
        assert!(prompt.contains("# Wake"), "{prompt}");
    }

    #[test]
    fn an_agy_run_whose_transcript_will_not_import_still_ends_as_it_ended() {
        let f = fixture();
        let mut request = f.request("Agy task with a broken transcript.");
        request.provider = Provider::Agy;
        let launched = f.spawn.run(&request).unwrap();
        let home = f
            .directory
            .path()
            .join("state")
            .join(format!("{}.agy", launched.name));
        agy_ran(&home, &launched.report, "c-9", &[50_000]);
        let path = super::super::agy::transcript(&home, "c-9").unwrap();
        std::fs::write(&path, "{not json\n").unwrap();
        f.spawn
            .settle(&SettleRequest {
                name: launched.name.clone(),
                run: launched.run,
                exit: Exit::from_systemd("exited", "0", "success"),
                report: Some(launched.report.clone()),
                usage: None,
            })
            .unwrap();
        let run = &f.spawn.show(&launched.name).unwrap().runs[0];
        assert_eq!(run.exit_code, [0]);
        assert_eq!(run.result, ["success"]);
        assert_eq!(run.report_text.as_deref(), Some("the report"));
        assert!(
            run.settle_failure
                .iter()
                .any(|why| why.contains("Archiving its conversation c-9 failed")),
            "{:?}",
            run.settle_failure
        );
        let told = f.told(&launched.name);
        assert!(
            told.contains("Archiving its conversation c-9 failed"),
            "{told}"
        );
        assert!(!told.contains("was archived"), "{told}");
    }

    /// In a test transcript's occupancies: agy's CHECKPOINT record, the
    /// summary it writes when it compacts the conversation, where a model
    /// call's occupancy would be.
    const SUMMARY: u64 = u64::MAX;

    /// agy's CHECKPOINT record at `step`, in the shape of the one compaction
    /// seen on sky (conversation da37f211, step 156, 26 Nov 2026).
    fn checkpoint(step: u64) -> String {
        format!(
            r##"{{"step_index":{step},"source":"SYSTEM","type":"CHECKPOINT","status":"DONE","created_at":"2026-11-26T00:00:{step:02}Z","input_tokens":12639,"cache_read_tokens":500425,"output_tokens":4660,"content":"# Resuming from a compaction"}}"##
        )
    }

    /// One agy transcript line: the brief at step 0, a model call after it,
    /// or agy's CHECKPOINT for [`SUMMARY`].
    fn agy_line(step: u64, occupancy: u64) -> String {
        if occupancy == SUMMARY {
            return checkpoint(step);
        }
        if step == 0 {
            return r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-11-26T00:00:00Z","content":"the brief"}"#.to_owned();
        }
        format!(
            r#"{{"step_index":{step},"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-26T00:00:{step:02}Z","content":"reply at {occupancy}","input_tokens":1000,"cache_read_tokens":{},"output_tokens":10}}"#,
            occupancy - 1000
        )
    }

    /// Write a conversation's transcript in an agy home: whole lines, then
    /// `tail` as it is (an unfinished line, or nothing).
    fn agy_transcript(home: &Path, conversation: &str, lines: &[String], tail: &str) -> PathBuf {
        let path = super::super::agy::transcript(home, conversation).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut text: String = lines.iter().map(|line| format!("{line}\n")).collect();
        text.push_str(tail);
        std::fs::write(&path, text).unwrap();
        path
    }

    /// The archive's thread of `locator`, or nothing when no receipt carries
    /// it: for asserting what was not archived.
    fn archived_text(f: &Fixture, locator: &str) -> String {
        let mut text = String::new();
        let mut collect = |part: Part| {
            if let Part::Text { text: part } = part {
                text.push_str(&part);
            }
            Ok(())
        };
        match crate::archive::Archive::with_storage(f.spawn.storage.clone()).thread(
            locator,
            100,
            None,
            crate::archive::Reading::default(),
            &mut Out::new(&mut collect),
        ) {
            Ok(_) => text,
            Err(error) if format!("{error:#}").contains("no Archive receipt carries") => {
                String::new()
            }
            Err(error) => panic!("{error:#}"),
        }
    }

    fn append(path: &Path, line: &str) {
        use std::io::Write as _;
        let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
        writeln!(file, "{line}").unwrap();
    }

    /// Every settle message about `name`, oldest first.
    fn told_all(f: &Fixture, name: &str) -> Vec<String> {
        f.inbox()
            .into_iter()
            .filter_map(|body| match body {
                crate::message::MessageText::Text(text)
                    if text.starts_with(&format!("{name} finished")) =>
                {
                    Some(text)
                }
                _ => None,
            })
            .collect()
    }

    fn settle_as(f: &Fixture, launched: &Launched, exit: Exit) -> Result<Settled> {
        f.spawn.settle(&SettleRequest {
            name: launched.name.clone(),
            run: launched.run,
            exit,
            report: Some(launched.report.clone()),
            usage: None,
        })
    }

    fn killed() -> Exit {
        Exit::from_systemd("killed", "KILL", "signal")
    }

    fn agy_home_of(f: &Fixture, name: &str) -> PathBuf {
        f.directory.path().join("state").join(format!("{name}.agy"))
    }

    fn is_retired(f: &Fixture, name: &str) -> bool {
        Relations::with_storage(f.spawn.storage.clone())
            .person_state(name)
            .unwrap()
            .unwrap()
            .retired
    }

    #[test]
    fn a_replay_archives_only_the_part_the_run_reached_when_a_later_run_continues_it() {
        let f = fixture();
        let mut request = f.request("Agy task whose conversation goes on.");
        request.provider = Provider::Agy;
        let a = f.spawn.run(&request).unwrap();
        let name = a.name.clone();
        let home = agy_home_of(&f, &name);
        agy_ran(&home, &a.report, "c-1", &[50_000, 120_000]);
        settle_as(&f, &a, Exit::from_systemd("exited", "0", "success")).unwrap();
        let first = &f.spawn.show(&name).unwrap().runs[0];
        let path = super::super::agy::transcript(&home, "c-1").unwrap();
        let a_bytes = std::fs::metadata(&path).unwrap().len();
        assert_eq!(first.archive_end, [a_bytes]);
        assert_eq!(first.archive_digest.len(), 1);
        assert!(first.archive_withheld.is_empty());
        assert!(
            first.archive_outcome[0].contains("c-1 was archived ("),
            "{:?}",
            first.archive_outcome
        );

        // B continues c-1 and has appended a call when A's settlement is
        // replayed. A imports its own bytes and nothing of B's.
        set_unit(&f, "inactive");
        let b = f.spawn.run(&request).unwrap();
        assert_eq!(b.agy_resume.conversation.as_deref(), Some("c-1"));
        assert_eq!(b.agy_resume.start, Some(a_bytes));
        let second = &f.spawn.show(&name).unwrap().runs[1];
        assert_eq!(second.source_locator, ["session/c-1"]);
        assert_eq!(second.archive_start, [a_bytes]);
        assert!(second.cover_sizing.is_empty());
        append(&path, &agy_line(3, 200_000));
        settle_as(&f, &a, Exit::from_systemd("exited", "0", "success")).unwrap();
        let thread = archived_text(&f, "session/c-1");
        assert!(thread.contains("reply at 120000"), "{thread}");
        assert!(!thread.contains("reply at 200000"), "{thread}");
        let first = &f.spawn.show(&name).unwrap().runs[0];
        assert_eq!(first.archive_end, [a_bytes]);
        assert!(
            first
                .archive_outcome
                .iter()
                .all(|outcome| outcome.contains(&format!(", {a_bytes} bytes)"))),
            "{:?}",
            first.archive_outcome
        );
        assert!(!is_retired(&f, &name), "the replay retired B's persona");

        // B's own settlement archives what it added, and counts its own
        // first call, not A's.
        std::fs::write(
            &b.report,
            r#"{"conversation_id":"c-1","status":"SUCCESS","response":"b's report"}"#,
        )
        .unwrap();
        settle_as(&f, &b, Exit::from_systemd("exited", "0", "success")).unwrap();
        let second = &f.spawn.show(&name).unwrap().runs[1];
        assert_eq!(second.source_locator, ["session/c-1"]);
        assert_eq!(second.first_call_input_tokens, [200_000]);
        assert_eq!(
            second.archive_end,
            [std::fs::metadata(&path).unwrap().len()]
        );
        assert!(archive_thread(&f, "session/c-1").contains("reply at 200000"));

        // A file that no longer begins with A's bytes is refused, loudly.
        let mut changed = std::fs::read(&path).unwrap();
        changed[2] = b'X';
        std::fs::write(&path, changed).unwrap();
        settle_as(&f, &a, Exit::from_systemd("exited", "0", "success")).unwrap();
        let first = &f.spawn.show(&name).unwrap().runs[0];
        assert!(
            first
                .archive_outcome
                .iter()
                .any(|outcome| outcome.contains("no longer begins with")),
            "{:?}",
            first.archive_outcome
        );
        assert!(first
            .settle_failure
            .iter()
            .any(|why| why.contains("no longer begins with")));
    }

    #[test]
    fn a_run_that_recorded_no_conversation_never_takes_a_later_runs() {
        let f = fixture();
        let mut request = f.request("Agy task killed before it wrote anything.");
        request.provider = Provider::Agy;
        let a = f.spawn.run(&request).unwrap();
        let name = a.name.clone();
        let home = agy_home_of(&f, &name);
        // Killed before agy wrote a conversation or a result.
        settle_as(&f, &a, killed()).unwrap();
        let first = &f.spawn.show(&name).unwrap().runs[0];
        assert!(first.source_locator.is_empty());
        assert!(
            first.archive_outcome[0].contains("left no conversation"),
            "{:?}",
            first.archive_outcome
        );

        // B starts fresh and writes its own conversation. A's settlement,
        // replayed, does not take it.
        set_unit(&f, "inactive");
        let b = f.spawn.run(&request).unwrap();
        assert_eq!(b.agy_resume.conversation, None);
        agy_transcript(&home, "c-b", &[agy_line(0, 0), agy_line(1, 60_000)], "");
        settle_as(&f, &a, killed()).unwrap();
        let first = &f.spawn.show(&name).unwrap().runs[0];
        assert!(
            first.source_locator.is_empty(),
            "{:?}",
            first.source_locator
        );
        assert!(first.archive_end.is_empty());
        assert!(
            first
                .archive_outcome
                .iter()
                .any(|outcome| outcome.contains(&format!("run {:x}", b.run))),
            "{:?}",
            first.archive_outcome
        );
        assert!(!archived_text(&f, "session/c-b").contains("reply at 60000"));
        assert!(!is_retired(&f, &name));
    }

    #[test]
    fn a_run_whose_end_was_never_recorded_leaves_a_continued_conversation_to_the_run_that_continues_it(
    ) {
        let f = fixture();
        let mut request = f.request("Agy task whose first settlement never ran.");
        request.provider = Provider::Agy;
        let a = f.spawn.run(&request).unwrap();
        let name = a.name.clone();
        let home = agy_home_of(&f, &name);
        agy_ran(&home, &a.report, "c-1", &[50_000]);
        // Its settlement did not run: the run names its conversation (as
        // from its result) and someone retired the persona by hand.
        let mut fragment = Fragment::empty();
        let locator = fragment.put::<blobencodings::UTF8String, _>("session/c-1".to_owned());
        fragment += entity! { ExclusiveId::force_ref(&a.run) @
            crate::schemas::blockdag::source_projection::source_locator: locator,
        };
        f.spawn.publish(fragment).unwrap();
        Relations::with_storage(f.spawn.storage.clone())
            .retire(&name)
            .unwrap();
        let b = f.spawn.run(&request).unwrap();
        assert_eq!(b.agy_resume.conversation.as_deref(), Some("c-1"));
        let path = super::super::agy::transcript(&home, "c-1").unwrap();
        append(&path, &agy_line(2, 90_000));
        settle_as(&f, &a, Exit::from_systemd("exited", "0", "success")).unwrap();
        let first = &f.spawn.show(&name).unwrap().runs[0];
        assert!(first.archive_end.is_empty());
        assert!(
            first
                .archive_outcome
                .iter()
                .any(|outcome| outcome.contains("continues its conversation c-1")),
            "{:?}",
            first.archive_outcome
        );
        assert!(!archived_text(&f, "session/c-1").contains("reply at 90000"));
        assert!(!is_retired(&f, &name));
    }

    #[test]
    fn a_failed_search_of_the_home_is_retried_and_a_found_nothing_is_not() {
        use std::os::unix::fs::PermissionsExt as _;
        let f = fixture();
        let mut request = f.request("Agy task whose home could not be read.");
        request.provider = Provider::Agy;
        let a = f.spawn.run(&request).unwrap();
        let name = a.name.clone();
        let home = agy_home_of(&f, &name);
        agy_transcript(&home, "c-x", &[agy_line(0, 0), agy_line(1, 40_000)], "");
        let brain = home.join(".gemini/antigravity-cli/brain");
        std::fs::set_permissions(&brain, std::fs::Permissions::from_mode(0o000)).unwrap();
        settle_as(&f, &a, killed()).unwrap();
        std::fs::set_permissions(&brain, std::fs::Permissions::from_mode(0o755)).unwrap();
        let run = &f.spawn.show(&name).unwrap().runs[0];
        assert!(run.source_locator.is_empty());
        assert!(
            run.archive_outcome[0].contains("Reading the conversations in"),
            "{:?}",
            run.archive_outcome
        );
        // Recovered, and still no newer run: the search runs again.
        settle_as(&f, &a, killed()).unwrap();
        let run = &f.spawn.show(&name).unwrap().runs[0];
        assert_eq!(run.source_locator, ["session/c-x"]);
        assert!(archive_thread(&f, "session/c-x").contains("reply at 40000"));
    }

    #[test]
    fn a_late_first_settlement_never_takes_the_next_runs_report() {
        let f = fixture();
        let mut request = f.request("Agy task whose settlement was missed.");
        request.provider = Provider::Agy;
        let a = f.spawn.run(&request).unwrap();
        let name = a.name.clone();
        let home = agy_home_of(&f, &name);
        // A's settlement never ran; its persona was retired by hand and B
        // launched, then wrote its own result and conversation.
        Relations::with_storage(f.spawn.storage.clone())
            .retire(&name)
            .unwrap();
        set_unit(&f, "inactive");
        let b = f.spawn.run(&request).unwrap();
        assert_eq!(b.report, a.report, "the report file is the zooid's");
        agy_ran(&home, &b.report, "c-b", &[60_000]);
        settle_as(&f, &a, killed()).unwrap();
        let first = f
            .spawn
            .show(&name)
            .unwrap()
            .runs
            .into_iter()
            .find(|run| run.id == a.run)
            .unwrap();
        assert!(first.report.is_empty(), "A recorded B's report");
        assert!(
            first.source_locator.is_empty(),
            "{:?}",
            first.source_locator
        );
        assert!(first.input_tokens.is_empty());
        assert_eq!(first.signal, ["KILL"]);
        assert!(first
            .settle_failure
            .iter()
            .any(|why| why.contains("not reading") && why.contains(&format!("{:x}", b.run))));
        assert!(!archived_text(&f, "session/c-b").contains("reply at 60000"));
        assert!(!is_retired(&f, &name));
    }

    #[test]
    fn a_settlement_that_cannot_tell_whether_a_newer_run_started_does_not_retire() {
        let f = fixture();
        let mut request = f.request("Agy task whose run record is ambiguous.");
        request.provider = Provider::Agy;
        let a = f.spawn.run(&request).unwrap();
        let home = agy_home_of(&f, &a.name);
        agy_ran(&home, &a.report, "c-1", &[50_000]);
        // A second start time on the run: which runs are newer is unknown.
        f.spawn
            .publish(
                entity! { ExclusiveId::force_ref(&a.run) @
                    metadata::started_at: crate::clock::point(Epoch::from_unix_seconds(1.0)).unwrap(),
                }
                .into(),
            )
            .unwrap();
        let settled = settle_as(&f, &a, Exit::from_systemd("exited", "0", "success"));
        let error = format!("{:#}", settled.unwrap_err());
        assert!(error.contains("look for a newer run"), "{error}");
        assert!(!is_retired(&f, &a.name));
        let view = f.spawn.show(&a.name).unwrap();
        let run = view.runs.iter().find(|run| run.id == a.run).unwrap();
        // Nothing but why: no end, no report, no boundary, no message.
        assert!(
            run.settle_failure
                .iter()
                .any(|why| why.contains("not settled: whether a newer run")),
            "{:?}",
            run.settle_failure
        );
        assert!(run.finished.is_empty());
        assert!(run.report.is_empty());
        assert!(run.archive_end.is_empty());
        assert!(run.archive_outcome.is_empty());
        assert!(run.message.is_empty());
    }

    #[test]
    fn a_replayed_settlement_waits_for_a_launch_in_progress_and_sees_it() {
        let f = fixture();
        let mut request = f.request("Agy task replayed during a launch.");
        request.provider = Provider::Agy;
        let a = f.spawn.run(&request).unwrap();
        let name = a.name.clone();
        let home = agy_home_of(&f, &name);
        agy_ran(&home, &a.report, "c-1", &[50_000]);
        settle_as(&f, &a, Exit::from_systemd("exited", "0", "success")).unwrap();
        let spawn = f.spawn.show(&name).unwrap().id;
        // A launch holds the lock from the persona check until its run
        // record is out; a replay started meanwhile waits and then sees it.
        let held = f.spawn.zooid_lock(&name).unwrap();
        std::thread::scope(|scope| {
            let replay = scope
                .spawn(|| settle_as(&f, &a, Exit::from_systemd("exited", "0", "success")).unwrap());
            std::thread::sleep(Duration::from_millis(300));
            // Its persona was never retired (it does not rest): a launch
            // adopts it as it is.
            f.spawn
                .publish(
                    entity! { _ @
                        metadata::tag: KIND_RUN,
                        attrs::of: spawn,
                        metadata::started_at: crate::clock::point_now().unwrap(),
                    }
                    .into(),
                )
                .unwrap();
            drop(held);
            replay.join().unwrap();
        });
        assert!(
            !is_retired(&f, &name),
            "the replay retired a launching run's persona"
        );
        // Not at rest, so nothing would retire it: no guard was needed.
    }

    #[test]
    fn an_archive_outcome_is_recorded_on_the_run_after_the_spawner_was_messaged() {
        let f = fixture();
        let mut request = f.request("Agy task whose transcript goes missing.");
        request.provider = Provider::Agy;
        let a = f.spawn.run(&request).unwrap();
        let home = agy_home_of(&f, &a.name);
        agy_ran(&home, &a.report, "c-1", &[50_000]);
        settle_as(&f, &a, Exit::from_systemd("exited", "0", "success")).unwrap();
        let path = super::super::agy::transcript(&home, "c-1").unwrap();
        std::fs::remove_file(&path).unwrap();
        settle_as(&f, &a, Exit::from_systemd("exited", "0", "success")).unwrap();
        // One message: the replay's text went nowhere, but its outcome is on the run.
        assert_eq!(told_all(&f, &a.name).len(), 1);
        let run = &f.spawn.show(&a.name).unwrap().runs[0];
        assert_eq!(run.archive_outcome.len(), 2, "{:?}", run.archive_outcome);
        assert!(run
            .archive_outcome
            .iter()
            .any(|outcome| outcome.contains("has no transcript")));
        assert!(run
            .settle_failure
            .iter()
            .any(|why| why.contains("has no transcript")));
        let shown = render_show(&f.spawn.show(&a.name).unwrap(), false);
        assert!(shown.contains("archive: "), "{shown}");
    }

    #[test]
    fn a_killed_runs_complete_lines_are_archived_and_its_unfinished_line_withheld() {
        let f = fixture();
        let mut request = f.request("Agy task killed mid-line.");
        request.provider = Provider::Agy;
        let a = f.spawn.run(&request).unwrap();
        let name = a.name.clone();
        let home = agy_home_of(&f, &name);
        let tail = r#"{"step_index":2,"source":"MODEL","type":"PLANNER_RES"#;
        agy_transcript(&home, "c-k", &[agy_line(0, 0), agy_line(1, 50_000)], tail);
        settle_as(&f, &a, killed()).unwrap();
        let run = &f.spawn.show(&name).unwrap().runs[0];
        assert_eq!(run.source_locator, ["session/c-k"]);
        assert_eq!(run.archive_withheld, [tail.len() as u64]);
        assert!(run.settle_failure.is_empty(), "{:?}", run.settle_failure);
        let told = f.told(&name);
        assert!(told.contains("c-k was archived ("), "{told}");
        assert!(
            told.contains(&format!(
                "unfinished last line of {} bytes was withheld",
                tail.len()
            )),
            "{told}"
        );
        assert!(archive_thread(&f, "session/c-k").contains("reply at 50000"));
        // Again: nothing new, the same tail withheld.
        settle_as(&f, &a, killed()).unwrap();
        let run = &f.spawn.show(&name).unwrap().runs[0];
        assert!(run
            .archive_outcome
            .iter()
            .all(|outcome| outcome.contains("c-k was archived") && outcome.contains("withheld")));
        assert_eq!(run.archive_withheld, [tail.len() as u64]);
        assert!(run.settle_failure.is_empty(), "{:?}", run.settle_failure);

        // Its context had room, but a cut transcript is not continued.
        set_unit(&f, "inactive");
        let b = f.spawn.run(&request).unwrap();
        assert_eq!(b.agy_resume.conversation, None);
        assert!(
            b.agy_resume.reason.contains("ends in an unfinished line"),
            "{}",
            b.agy_resume.reason
        );
    }

    #[test]
    fn a_malformed_complete_line_inside_a_transcript_fails_its_archive_visibly() {
        let f = fixture();
        let mut request = f.request("Agy task with a damaged interior line.");
        request.provider = Provider::Agy;
        let a = f.spawn.run(&request).unwrap();
        let home = agy_home_of(&f, &a.name);
        agy_ran(&home, &a.report, "c-d", &[50_000]);
        agy_transcript(
            &home,
            "c-d",
            &[agy_line(0, 0), "{not json".to_owned(), agy_line(2, 70_000)],
            "",
        );
        settle_as(&f, &a, Exit::from_systemd("exited", "0", "success")).unwrap();
        let run = &f.spawn.show(&a.name).unwrap().runs[0];
        assert!(run
            .settle_failure
            .iter()
            .any(|why| why.contains("Archiving its conversation c-d failed")));
        assert!(run.archive_withheld.is_empty());
        assert!(!archived_text(&f, "session/c-d").contains("reply at 70000"));
    }

    #[test]
    fn agy_needs_a_login_and_auto_never_chooses_it() {
        assert_eq!(Provider::parse(" Agy ").unwrap(), Provider::Agy);
        assert_eq!(Provider::Agy.name(), "agy");
        let f = fixture();
        std::fs::remove_file(f.directory.path().join("agy-token")).unwrap();
        let mut request = f.request("Agy task without a login.");
        request.provider = Provider::Agy;
        let error = f.spawn.run(&request).unwrap_err();
        assert!(format!("{error:#}").contains("not logged in"), "{error:#}");
        assert!(f.launcher.started.lock().unwrap().is_empty());
    }

    #[test]
    fn a_mistral_run_without_an_export_says_so_at_settlement() {
        let f = fixture();
        let mut request = f.request("Mistral task that never started vibe.");
        request.provider = Provider::Mistral;
        let launched = f.spawn.run(&request).unwrap();
        let missing = f.directory.path().join("state").join("absent.json");
        let error = f
            .spawn
            .settle(&SettleRequest {
                name: launched.name.clone(),
                run: launched.run,
                exit: Exit::from_systemd("exited", "77", "exit-code"),
                report: None,
                usage: Some(missing),
            })
            .unwrap_err();
        assert!(format!("{error:#}").contains("usage"), "{error:#}");
        let run = &f.spawn.show(&launched.name).unwrap().runs[0];
        // The end and the message are recorded anyway; the gap is named.
        assert_eq!(run.exit_code, [77]);
        assert_eq!(run.message.len(), 1);
        assert!(run.input_tokens.is_empty() && run.cost_usd.is_empty());
        assert!(run.source_locator.is_empty());
        assert!(run.archive_imported.is_empty());
        assert_eq!(
            run.archive_outcome,
            ["Vibe archive coverage is missing: the launch left no session UUID"]
        );
        assert!(f.told(&launched.name).contains("coverage is missing"));
        assert!(
            run.settle_failure.iter().any(|why| why.contains("usage")),
            "{:?}",
            run.settle_failure
        );
    }

    #[test]
    fn a_legacy_mistral_settlement_cannot_claim_a_session_from_the_shared_home() {
        use crate::archive_vibe::{tests::finished_native, tests::SESSION, NATIVE_SESSIONS};
        let f = fixture();
        let mut request = f.request("Vibe with a legacy life.");
        request.provider = Provider::Mistral;
        let current = f.spawn.run(&request).unwrap();
        let (legacy, run_id) = super::super::run_fragment(&RunFacts {
            spawn: current.spawn,
            started_at: crate::clock::point(Epoch::from_unix_seconds(1.0)).unwrap(),
            persona: current.persona,
            spawner: f.persona("agent-cc").unwrap().person,
            unit: current.unit.clone(),
            workdir: request.workdir.display().to_string(),
            effort: request.effort.clone(),
            prompt: request.brief.clone(),
            wake: None,
            provider: Provider::Mistral.name().to_owned(),
            provider_reason: "legacy launch".to_owned(),
            account: None,
            model: None,
            model_unset: None,
            untinted: None,
            resumes: None,
            cover: None,
            resident: false,
            previous_context: None,
        });
        f.spawn.publish(legacy).unwrap();
        let shared_home = f.spawn.launch.file(&current.name, "vibe");
        finished_native(&shared_home.join(NATIVE_SESSIONS).join(SESSION));

        let request = SettleRequest {
            name: current.name.clone(),
            run: run_id,
            exit: Exit::from_systemd("exited", "7", "exit-code"),
            report: None,
            usage: None,
        };
        f.spawn.settle(&request).unwrap();
        let view = f.spawn.show(&current.name).unwrap();
        let run = view.runs.iter().find(|run| run.id == run_id).unwrap();
        assert_eq!(run.exit_code, [7]);
        assert!(run.source_locator.is_empty() && run.archive_imported.is_empty());
        assert!(run.archive_outcome[0].contains("no unambiguous launch home"));
        assert!(archived_text(&f, &format!("session/{SESSION}")).is_empty());
    }

    #[test]
    fn vibe_thinking_is_never_off_and_its_config_is_large_4_at_list_price() {
        assert_eq!(vibe_thinking("low"), "low");
        assert_eq!(vibe_thinking("medium"), "medium");
        for effort in ["high", "xhigh", "max"] {
            assert_eq!(vibe_thinking(effort), "high");
        }
        let config = vibe_config(Path::new("/s/n.sh"), "mistral-large-4", "high");
        for line in [
            "active_model = \"mistral-large-4\"\n",
            "enable_telemetry = false\n",
            "enable_update_checks = false\n",
            "enable_auto_update = false\n",
            "enable_subagents = false\n",
            "api_key_env_var = \"MISTRAL_API_KEY\"\n",
            "alias = \"mistral-large-4\"\n",
            "input_price = 0.7\n",
            "output_price = 2.1\n",
            "thinking = \"high\"\n",
            "transport = \"stdio\"\n",
            "command = \"/bin/bash\"\n",
            "args = [\"/s/n.sh\", \"mcp\"]\n",
        ] {
            assert!(config.contains(line), "{line:?} in\n{config}");
        }
        // No cached price: vibe then bills cached input at the input price.
        assert!(!config.contains("cached_input_price"));
        assert_eq!(config.matches("[[mcp_servers]]").count(), 1);
        assert!(!config.contains("thinking = \"off\""));
    }

    #[test]
    fn a_codex_home_is_reused_and_its_login_link_replaced() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join("n.codex");
        let (old, new) = (directory.path().join("old"), directory.path().join("new"));
        codex_home_for_run(&home, Some(&old), "first\n").unwrap();
        std::fs::write(home.join("history.jsonl"), "earlier run\n").unwrap();
        codex_home_for_run(&home, Some(&new), "second\n").unwrap();
        assert_eq!(std::fs::read_link(home.join("auth.json")).unwrap(), new);
        assert!(home.join("history.jsonl").exists());
        // The config is written fresh each run, never kept from an earlier one.
        assert_eq!(
            std::fs::read_to_string(home.join("config.toml")).unwrap(),
            "second\n"
        );
        let bare = directory.path().join("bare.codex");
        codex_home_for_run(&bare, None, "only\n").unwrap();
        let entries: Vec<_> = std::fs::read_dir(&bare)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(entries, ["config.toml"]);
    }

    fn group(
        provider: Id,
        used: f64,
        observed: i128,
        resets_at: i128,
    ) -> crate::quota::operations::QuotaGroup {
        crate::quota::operations::QuotaGroup {
            event: Id::new([provider.raw()[0]; 16]).unwrap(),
            provider,
            provider_name: None,
            account: "a".to_owned(),
            window_secs: 604_800,
            bucket: None,
            observed,
            used_percent: vec![used],
            resets_at: vec![resets_at],
            host: vec![],
        }
    }

    #[test]
    fn auto_picks_the_most_headroom_and_treats_stale_readings_as_unknown() {
        use crate::schemas::quota::{PROVIDER_CLAUDE, PROVIDER_CODEX};
        let hour = 3_600 * 1_000_000_000_i128;
        let now = 100 * hour;
        let view = |groups| crate::quota::operations::QuotaView {
            now,
            examined: 0,
            groups,
            status_examined: 0,
            statuses: vec![],
            status_error: None,
        };
        let Choice {
            provider: chosen,
            reason: why,
            ..
        } = choose_provider(
            &view(vec![
                group(PROVIDER_CLAUDE, 80.0, now - hour, now + hour),
                group(PROVIDER_CLAUDE, 10.0, now - hour, now + hour),
                group(PROVIDER_CODEX, 30.0, now - hour, now + hour),
            ]),
            &ambient_offers(),
        )
        .unwrap();
        // claude's tightest window has 20% left, codex's 70%.
        assert_eq!(chosen, Provider::Codex);
        assert!(
            why.contains("codex 70.0% left") && why.contains("claude 20.0% left"),
            "{why}"
        );

        // A codex reading older than the stale age is unknown, never spare.
        let Choice {
            provider: chosen,
            reason: why,
            ..
        } = choose_provider(
            &view(vec![
                group(PROVIDER_CLAUDE, 90.0, now - hour, now + hour),
                group(PROVIDER_CODEX, 0.0, now - 7 * hour, now + hour),
            ]),
            &ambient_offers(),
        )
        .unwrap();
        assert_eq!(chosen, Provider::Claude);
        assert!(why.contains("codex unknown"), "{why}");

        // A window that already reset says nothing about now; nothing known refuses.
        let error = choose_provider(
            &view(vec![group(PROVIDER_CLAUDE, 5.0, now - hour, now - 1)]),
            &ambient_offers(),
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("no provider with known headroom"));
        assert!(choose_provider(&view(vec![]), &ambient_offers()).is_err());
    }

    /// A host's offers with no codex login file: one each, account unknown.
    fn ambient_offers() -> Vec<Offer> {
        LaunchConfig {
            codex_auth: Vec::new(),
            ..LaunchConfig::under_home(Path::new("/nonexistent-home"))
        }
        .offers()
    }

    /// A codex login file whose account id is `account`, and the quota
    /// digest that account is recorded under.
    fn codex_login(dir: &Path, file: &str, account: &str) -> (PathBuf, String) {
        use sha2::{Digest, Sha256};
        let path = dir.join(file);
        std::fs::write(
            &path,
            format!(r#"{{"tokens":{{"account_id":"{account}","access_token":"t"}}}}"#),
        )
        .unwrap();
        (path, hex::encode(Sha256::digest(account.as_bytes())))
    }

    fn account_group(
        provider: Id,
        account: &str,
        used: f64,
        observed: i128,
        resets_at: i128,
    ) -> crate::quota::operations::QuotaGroup {
        crate::quota::operations::QuotaGroup {
            account: account.to_owned(),
            ..group(provider, used, observed, resets_at)
        }
    }

    /// A host's claude login is named by its account file, the one its fed
    /// runs record readings under, so the claude offer is scored by that
    /// account alone: another host's spent claude account does not rule out
    /// this host's free one.
    #[test]
    fn the_claude_offer_is_scored_by_this_hosts_claude_account() {
        use crate::schemas::quota::{PROVIDER_CLAUDE, PROVIDER_CODEX};
        let dir = tempfile::tempdir().unwrap();
        let account_file = dir.path().join("claude-account.sha256");
        std::fs::write(&account_file, "c1a0de00\n").unwrap();
        let config = LaunchConfig {
            codex_auth: Vec::new(),
            claude_quota_account: Some(account_file),
            ..LaunchConfig::under_home(dir.path())
        };
        assert_eq!(config.claude_account().as_deref(), Some("c1a0de00"));
        let hour = 3_600 * 1_000_000_000_i128;
        let now = 100 * hour;
        let readings = crate::quota::operations::QuotaView {
            now,
            examined: 0,
            groups: vec![
                account_group(PROVIDER_CLAUDE, "c1a0de00", 0.0, now - hour, now + hour),
                account_group(PROVIDER_CLAUDE, "e15e0000", 100.0, now - hour, now + hour),
                group(PROVIDER_CODEX, 70.0, now - hour, now + hour),
            ],
            status_examined: 0,
            statuses: vec![],
            status_error: None,
        };
        let choice = choose_provider(&readings, &config.offers()).unwrap();
        assert_eq!(choice.provider, Provider::Claude, "{}", choice.reason);
        assert_eq!(choice.account.as_deref(), Some("c1a0de00"));
        assert!(
            choice
                .reason
                .contains("claude account c1a0de00 100.0% left"),
            "{}",
            choice.reason
        );
        // Without the file the claude offer may draw on any claude account,
        // so it is scored by the tightest of them, as before.
        let ambient = LaunchConfig {
            claude_quota_account: None,
            ..config
        };
        assert_eq!(ambient.claude_account(), None);
        let choice = choose_provider(&readings, &ambient.offers()).unwrap();
        assert_eq!(choice.provider, Provider::Codex, "{}", choice.reason);
        assert!(
            choice.reason.contains("claude 0.0% left"),
            "{}",
            choice.reason
        );
    }

    /// JP, 14 Dec 2026: accounts are a flat list, not grouped by provider.
    /// One spent codex account leaves another codex account free.
    #[test]
    fn auto_scores_accounts_not_providers() {
        use crate::schemas::quota::{PROVIDER_CLAUDE, PROVIDER_CODEX};
        let dir = tempfile::tempdir().unwrap();
        let (spent_login, spent) = codex_login(dir.path(), "spent.json", "acct-spent");
        let (free_login, free) = codex_login(dir.path(), "free.json", "acct-free");
        assert_eq!(login_account(&spent_login).as_deref(), Some(spent.as_str()));
        assert_eq!(login_account(&dir.path().join("absent.json")), None);
        let config = LaunchConfig {
            codex_auth: vec![spent_login.clone(), free_login.clone()],
            ..LaunchConfig::under_home(dir.path())
        };
        let offers = config.offers();
        let hour = 3_600 * 1_000_000_000_i128;
        let now = 100 * hour;
        let view = |groups| crate::quota::operations::QuotaView {
            now,
            examined: 0,
            groups,
            status_examined: 0,
            statuses: vec![],
            status_error: None,
        };
        let readings = view(vec![
            group(PROVIDER_CLAUDE, 50.0, now - hour, now + hour),
            account_group(PROVIDER_CODEX, &spent, 100.0, now - hour, now + hour),
            account_group(PROVIDER_CODEX, &free, 0.0, now - hour, now + hour),
        ]);
        let choice = choose_provider(&readings, &offers).unwrap();
        assert_eq!(choice.provider, Provider::Codex, "{}", choice.reason);
        assert_eq!(choice.account.as_deref(), Some(free.as_str()));
        assert!(
            choice
                .reason
                .starts_with(&format!("auto chose codex account {}", &free[..8])),
            "{}",
            choice.reason
        );
        assert!(
            choice
                .reason
                .contains(&format!("codex account {} 0.0% left", &spent[..8])),
            "{}",
            choice.reason
        );
        // An account this host has no login for is never a candidate, however
        // free: the run could not draw on it (CC, 14 Dec).
        let elsewhere_free = view(vec![
            group(PROVIDER_CLAUDE, 50.0, now - hour, now + hour),
            account_group(PROVIDER_CODEX, &spent, 100.0, now - hour, now + hour),
            account_group(PROVIDER_CODEX, &free, 70.0, now - hour, now + hour),
            account_group(PROVIDER_CODEX, "elsewhere", 0.0, now - hour, now + hour),
        ]);
        let choice = choose_provider(&elsewhere_free, &offers).unwrap();
        assert_eq!(choice.provider, Provider::Claude, "{}", choice.reason);
        assert!(!choice.reason.contains("elsewhere"), "{}", choice.reason);
        // An account with no fresh reading is unknown, never spare, even
        // when another account of its provider is read.
        let only_spent = view(vec![
            group(PROVIDER_CLAUDE, 50.0, now - hour, now + hour),
            account_group(PROVIDER_CODEX, &spent, 100.0, now - hour, now + hour),
        ]);
        let choice = choose_provider(&only_spent, &offers).unwrap();
        assert_eq!(choice.provider, Provider::Claude, "{}", choice.reason);
        assert!(
            choice
                .reason
                .contains(&format!("codex account {} unknown", &free[..8])),
            "{}",
            choice.reason
        );
        // A rollover off claude is scored the same way: the free account.
        let failed = |provider, account: Option<&String>| Offer {
            provider,
            account: account.cloned(),
        };
        let claude = failed(Provider::Claude, None);
        let choice = choose_fallback_provider(&readings, &offers, &[claude.clone()]).unwrap();
        assert_eq!(choice.provider, Provider::Codex, "{}", choice.reason);
        assert_eq!(choice.account.as_deref(), Some(free.as_str()));
        // A run that failed on one codex account excludes that account
        // only: the other codex account is still eligible.
        let both_read = view(vec![
            group(PROVIDER_CLAUDE, 50.0, now - hour, now + hour),
            account_group(PROVIDER_CODEX, &spent, 10.0, now - hour, now + hour),
            account_group(PROVIDER_CODEX, &free, 0.0, now - hour, now + hour),
        ]);
        let choice =
            choose_fallback_provider(&both_read, &offers, &[failed(Provider::Codex, Some(&free))])
                .unwrap();
        assert_eq!(choice.provider, Provider::Codex, "{}", choice.reason);
        assert_eq!(choice.account.as_deref(), Some(spent.as_str()));
        assert!(
            choice
                .reason
                .contains(&format!("codex account {} excluded (failed)", &free[..8])),
            "{}",
            choice.reason
        );
        // A codex run whose account is unknown excludes every codex login,
        // and agy, unread, is next once claude has failed too.
        let codex = failed(Provider::Codex, None);
        let choice = choose_fallback_provider(&readings, &offers, &[codex.clone()]).unwrap();
        assert_eq!(choice.provider, Provider::Claude, "{}", choice.reason);
        let choice = choose_fallback_provider(&readings, &offers, &[codex, claude]).unwrap();
        assert_eq!((choice.provider, choice.account), (Provider::Agy, None));
    }

    #[test]
    fn auto_picks_agy_when_gemini_has_fresh_headroom_and_others_are_spent() {
        use crate::schemas::quota::{PROVIDER_CLAUDE, PROVIDER_CODEX, PROVIDER_GEMINI};
        let hour = 3_600 * 1_000_000_000_i128;
        let now = 100 * hour;
        let view = |groups| crate::quota::operations::QuotaView {
            now,
            examined: 0,
            groups,
            status_examined: 0,
            statuses: vec![],
            status_error: None,
        };
        let offers = ambient_offers();
        // Claude and Codex at 0% left, Gemini at 29.3% left -> auto chooses agy.
        let choice = choose_provider(
            &view(vec![
                group(PROVIDER_CLAUDE, 100.0, now - hour, now + hour),
                group(PROVIDER_CODEX, 100.0, now - hour, now + hour),
                group(PROVIDER_GEMINI, 70.7, now - hour, now + hour),
            ]),
            &offers,
        )
        .unwrap();
        assert_eq!(choice.provider, Provider::Agy, "{}", choice.reason);
        assert!(
            choice.reason.contains("agy 29.3% left"),
            "{}",
            choice.reason
        );

        // When Claude has more fresh headroom than Gemini, auto chooses Claude.
        let choice = choose_provider(
            &view(vec![
                group(PROVIDER_CLAUDE, 20.0, now - hour, now + hour),
                group(PROVIDER_GEMINI, 70.7, now - hour, now + hour),
            ]),
            &offers,
        )
        .unwrap();
        assert_eq!(choice.provider, Provider::Claude, "{}", choice.reason);

        // Stale Gemini reading is unknown, never spare.
        let err = choose_provider(
            &view(vec![
                group(PROVIDER_CLAUDE, 100.0, now - hour, now + hour),
                group(PROVIDER_GEMINI, 10.0, now - 7 * hour, now + hour),
            ]),
            &offers,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("agy unknown"), "{err:#}");
    }

    #[test]
    fn spawn_goal_renders_the_brief_records_the_revision_declares_and_notes_the_launch() {
        let f = fixture();
        let goals = Goals::with_storage(f.storage.clone());
        let parent = goals
            .add("The larger aim", crate::goals::AddOptions::default())
            .unwrap();
        let parent_hex = format!("{:x}", parent.goal);
        let goal = goals
            .add(
                "Build the widget",
                crate::goals::AddOptions {
                    status: "committed",
                    parent: Some(&parent_hex),
                    note: Some("Decided: use the small design."),
                    ..Default::default()
                },
            )
            .unwrap();
        let goal_hex = format!("{:x}", goal.goal);
        let request = GoalRequest {
            goal: goal_hex.clone(),
            extra: Some("Work in the lane.".to_owned()),
            place: super::super::PlaceWish::Here,
            declare: super::super::DeclareWish::default(),
            spawner: "agent-cc".to_owned(),
        };
        let spawned = f.spawn.goal(&request).unwrap();
        // Spawning is declaring: nothing started.
        assert!(f.launcher.started.lock().unwrap().is_empty());
        assert!(spawned.warnings.is_empty(), "{:?}", spawned.warnings);
        let view = f.spawn.show(&spawned.name).unwrap();
        assert!(view.runs.is_empty());
        let brief = view.brief_text.clone().unwrap();
        assert!(brief.starts_with("# Goal: Build the widget\n"), "{brief}");
        assert!(brief.contains("The larger aim"));
        assert!(brief.contains("Decided: use the small design."));
        assert!(
            brief.contains("check off") || brief.contains("to `achieved` with an outcome note")
        );
        assert!(brief.trim_end().ends_with("Work in the lane."));
        assert_eq!(view.goal, [goal.goal]);
        let mut revision = view.goal_revision.clone();
        revision.sort();
        let mut expected = vec![goal.status_event, goal.note.unwrap()];
        expected.sort();
        assert_eq!(revision, expected);
        // The spawner noted the declaration on the goal.
        let declared = spawned.goal_note.expect("a declaration note");
        let reading = goals.reading(&goal_hex).unwrap();
        let declared_note = reading.notes.iter().find(|n| n.id == declared).unwrap();
        assert!(
            declared_note
                .text
                .starts_with(&format!("spawned {} from goal revision", spawned.name)),
            "{}",
            declared_note.text
        );

        assert!(declared_note
            .text
            .contains(&format!("zooid show {}", spawned.name)));
        assert!(declared_note.text.contains("zooid_show"));
        assert!(!declared_note.text.contains("realise"));

        // Realised here, the run notes its launch on the goal, as itself.
        let super::super::Realised::Started(launched) = f
            .spawn
            .realise(&super::super::RealiseRequest {
                name: spawned.name.clone(),
                workdir: Some(f.directory.path().join("lane")),
                effort: None,
                provider: None,
                cover: CoverWish::default(),
                resident: false,
                spawner: None,
                declaration: Some(spawned.declaring.declaration),
                first_only: true,
                occurrence: None,
                workdir_root: None,
            })
            .unwrap()
        else {
            panic!("not realised")
        };
        // The tint is the title and its purpose, not the brief's opening.
        let prompt = std::fs::read_to_string(
            f.launcher.started.lock().unwrap()[0]
                .script
                .with_extension("prompt"),
        )
        .unwrap();
        assert!(prompt.contains("STUB-WAKE about Build the widget. Serves: The larger aim"));
        let note = launched.goal_note.expect("a launch note");
        assert!(launched.warnings.is_empty(), "{:?}", launched.warnings);
        let view = f.spawn.show(&launched.name).unwrap();
        assert_eq!(view.runs[0].goal_note, [note]);
        let reading = goals.reading(&goal_hex).unwrap();
        let launch_note = reading.notes.iter().find(|n| n.id == note).unwrap();
        assert!(launch_note.text.starts_with(&format!(
            "spawned {} run {:x} from goal revision",
            launched.name, launched.run
        )));
        assert_eq!(launch_note.by, [launched.persona]);

        // Settling does not move the goal.
        f.settle(&launched.name, &launched).unwrap();
        let after = goals.reading(&goal_hex).unwrap();
        assert_eq!(after.heads, [(goal.status_event, "committed".to_owned())]);

        // The notes are a new revision: the same goal renders a new zooid.
        let again = f.spawn.goal(&request).unwrap();
        assert_ne!(again.name, launched.name);
    }

    #[test]
    fn the_unit_pins_every_route_the_launch_resolved_and_settles_through_them() {
        let f = fixture();
        let routes: crate::storage::CollectionRoutes = f
            .storage
            .with_store(|store, signer, _| {
                crate::collection_names::table()
                    .into_iter()
                    .map(|(scope, name)| {
                        let policy =
                            crate::collection_names::private_policy(signer.verifying_key());
                        Ok((scope, store.collection(name, policy)?.handle()))
                    })
                    .collect()
            })
            .unwrap();
        let routed = f.storage.clone().with_collections(routes.clone());
        let spawn = Spawn::new(routed, f.spawn.launch.clone())
            .with_launcher(f.launcher.clone())
            .with_renderer(Arc::new(StubRenderer::default()));
        let launched = spawn.run(&f.request("Routed task.")).unwrap();
        let script = f.script(0);
        for (scope, handle) in &routes {
            let line = format!(
                "export {}=blake3:{}\n",
                crate::collection_names::override_env_name(*scope),
                hex::encode(handle.raw)
            );
            assert!(script.contains(&line), "missing {line}");
        }
        spawn
            .settle(&SettleRequest {
                name: launched.name.clone(),
                run: launched.run,
                exit: Exit::from_systemd("exited", "0", "success"),
                report: None,
                usage: None,
            })
            .unwrap();
        assert!(spawn.show(&launched.name).unwrap().runs[0].message.len() == 1);
    }

    // Colony prefixes (goal 9b274eb2). A colony is a Relations group marked
    // with KIND_COLONY; a new zooid's name starts with its label.

    fn colony(f: &Fixture, name: &str, members: &[&str]) -> Id {
        let relations = Relations::with_storage(f.storage.clone());
        let group = relations.group_create(name).unwrap().group;
        for member in members {
            relations.group_add(name, member).unwrap();
        }
        assert!(matches!(
            relations.group_colony(name).unwrap(),
            crate::relations::ColonyMark::Marked(id) if id == group
        ));
        group
    }

    fn retire(f: &Fixture, name: &str) {
        Relations::with_storage(f.storage.clone())
            .retire(name)
            .unwrap();
    }

    fn proquints_of(brief: &str) -> String {
        super::super::name_for(super::super::text_handle(brief))
    }

    #[test]
    fn a_spawner_in_one_colony_names_its_zooid_after_it() {
        let f = fixture();
        let group = colony(&f, "aurora", &["agent-cc"]);
        let launched = f.spawn.run(&f.request("Colony task.")).unwrap();
        assert_eq!(
            launched.name,
            format!("aurora-{}", proquints_of("Colony task."))
        );
        assert_eq!(launched.unprefixed, None);
        assert_eq!(
            f.launcher.started.lock().unwrap()[0].unit,
            format!("spawn-aurora-{}", proquints_of("Colony task."))
        );
        // The persona and the stored name are the prefixed name.
        assert!(f.persona(&launched.name).is_some());
        let view = f.spawn.show(&launched.name).unwrap();
        assert_eq!(view.names, [launched.name.clone()]);
        assert_eq!(view.origin_colony, [group]);
        assert!(render_show(&view, false).contains(&format!("origin colony: {group:x}")));
        // The prefix grants nothing: the zooid is not enrolled in the group.
        let zooid = f.persona(&launched.name).unwrap().person;
        let membership = Relations::with_storage(f.storage.clone())
            .colonies_of(zooid)
            .unwrap();
        assert!(membership.colonies.is_empty());
        // An unmarked group the spawner is in does not count.
        Relations::with_storage(f.storage.clone())
            .group_create("crew")
            .unwrap();
        Relations::with_storage(f.storage.clone())
            .group_add("crew", "agent-cc")
            .unwrap();
        let other = f.spawn.run(&f.request("Another colony task.")).unwrap();
        assert!(other.name.starts_with("aurora-"), "{}", other.name);
    }

    #[test]
    fn no_colony_or_two_colonies_give_no_prefix_and_say_why() {
        let f = fixture();
        let none = f.spawn.run(&f.request("Lonely task.")).unwrap();
        assert_eq!(none.name, proquints_of("Lonely task."));
        let why = none.unprefixed.expect("the missing prefix is explained");
        assert!(why.contains("no colony group"), "{why}");
        assert!(f.spawn.show(&none.name).unwrap().origin_colony.is_empty());

        colony(&f, "aurora", &["agent-cc"]);
        colony(&f, "juno", &["agent-cc"]);
        let two = f.spawn.run(&f.request("Torn task.")).unwrap();
        assert_eq!(two.name, proquints_of("Torn task."));
        let why = two.unprefixed.expect("the missing prefix is explained");
        assert!(why.contains("2 colony groups"), "{why}");
        assert!(why.contains("aurora") && why.contains("juno"), "{why}");
        assert!(f.spawn.show(&two.name).unwrap().origin_colony.is_empty());
    }

    #[test]
    fn a_colony_name_unfit_for_a_zooid_name_gives_no_prefix() {
        let f = fixture();
        colony(&f, "the colony", &["agent-cc"]);
        let launched = f.spawn.run(&f.request("Spaced task.")).unwrap();
        assert_eq!(launched.name, proquints_of("Spaced task."));
        assert!(launched.unprefixed.unwrap().contains("not fit"));
    }

    #[test]
    fn a_relaunch_reuses_the_stored_name() {
        let f = fixture();
        colony(&f, "aurora", &["agent-cc"]);
        let first = f.spawn.run(&f.request("Twice task.")).unwrap();
        assert!(first.name.starts_with("aurora-"));
        retire(&f, &first.name);
        // The colony is renamed and the spawner leaves it: the name stays.
        let relations = Relations::with_storage(f.storage.clone());
        relations.group_rename("aurora", "sol").unwrap();
        relations.group_remove("sol", "agent-cc").unwrap();
        set_unit(&f, "inactive");
        let again = f.spawn.run(&f.request("Twice task.")).unwrap();
        assert_eq!(again.name, first.name);
        assert_eq!(again.persona, first.persona);
        assert_eq!(again.unprefixed, None);
        let view = f.spawn.show(&first.name).unwrap();
        assert_eq!(view.names, [first.name.clone()]);
        assert_eq!(view.runs.len(), 2);
    }

    #[test]
    fn an_old_unprefixed_zooid_keeps_its_name_on_relaunch() {
        let f = fixture();
        // Named before any colony existed, as every zooid before today was.
        let old = f.spawn.run(&f.request("Old task.")).unwrap();
        assert_eq!(old.name, proquints_of("Old task."));
        retire(&f, &old.name);
        colony(&f, "aurora", &["agent-cc"]);
        set_unit(&f, "inactive");
        let again = f.spawn.run(&f.request("Old task.")).unwrap();
        assert_eq!(again.name, old.name);
        assert_eq!(again.unprefixed, None);
        let view = f.spawn.show(&old.name).unwrap();
        assert_eq!(view.names, [old.name.clone()]);
        assert!(view.origin_colony.is_empty());
    }

    #[test]
    fn a_child_of_a_task_zooid_inherits_the_origin_colony() {
        let f = fixture();
        let group = colony(&f, "aurora", &["agent-cc"]);
        let parent = f.spawn.run(&f.request("Parent task.")).unwrap();
        assert!(parent.name.starts_with("aurora-"));
        // The parent is not a colony member; its child is named from the
        // parent's recorded origin colony, not from its name.
        let mut child_request = f.request("Child task.");
        child_request.spawner = parent.name.clone();
        let child = f.spawn.run(&child_request).unwrap();
        assert_eq!(
            child.name,
            format!("aurora-{}", proquints_of("Child task."))
        );
        assert_eq!(child.unprefixed, None);
        assert_eq!(f.spawn.show(&child.name).unwrap().origin_colony, [group]);
        // A grandchild inherits it through the child.
        let mut grandchild_request = f.request("Grandchild task.");
        grandchild_request.spawner = child.name.clone();
        let grandchild = f.spawn.run(&grandchild_request).unwrap();
        assert!(
            grandchild.name.starts_with("aurora-"),
            "{}",
            grandchild.name
        );
        // A zooid with no recorded origin passes none on.
        let mut orphan_spawner = f.request("Unnamed parent.");
        orphan_spawner.spawner = "agent-cc".to_owned();
        Relations::with_storage(f.storage.clone())
            .group_remove("aurora", "agent-cc")
            .unwrap();
        let unprefixed = f.spawn.run(&orphan_spawner).unwrap();
        assert!(unprefixed.unprefixed.is_some());
        let mut orphan_child = f.request("Orphan child.");
        orphan_child.spawner = unprefixed.name.clone();
        let orphan = f.spawn.run(&orphan_child).unwrap();
        assert_eq!(orphan.name, proquints_of("Orphan child."));
        assert!(orphan.unprefixed.unwrap().contains("no zooid it ran as"));
    }

    #[test]
    fn two_names_from_a_merge_are_both_shown_and_none_is_picked() {
        let f = fixture();
        colony(&f, "aurora", &["agent-cc"]);
        let here = f.spawn.run(&f.request("Merged task.")).unwrap();
        retire(&f, &here.name);
        // A disconnected host named the same brief under its own colony.
        let elsewhere = format!("juno-{}", proquints_of("Merged task."));
        f.spawn
            .publish(super::super::name_fragment(here.spawn, &elsewhere, None))
            .unwrap();
        let mut both = vec![here.name.clone(), elsewhere.clone()];
        both.sort();
        for name in [&here.name, &elsewhere] {
            let view = f.spawn.show(name).unwrap();
            assert_eq!(view.id, here.spawn);
            assert_eq!(view.names, both);
            assert_eq!(view.name, both.join(" | "));
            let shown = render_show(&view, false);
            assert!(shown.contains("name conflict"), "{shown}");
            assert!(
                shown.contains(&here.name) && shown.contains(&elsewhere),
                "{shown}"
            );
        }
        let listed = render_list(&f.spawn.list().unwrap());
        assert!(listed.contains("name conflict: 2 names"), "{listed}");
        // A relaunch refuses to pick one.
        let started = f.launcher.started.lock().unwrap().len();
        let error = f.spawn.run(&f.request("Merged task.")).unwrap_err();
        assert!(format!("{error:#}").contains("2 names"), "{error:#}");
        assert_eq!(f.launcher.started.lock().unwrap().len(), started);
    }

    // ---- Resident zooids: a given name, a persona that outlives its runs,
    // the limit observed, the archived-first gate and the news feeder.

    /// A launch request for the zooid named `name`, seeded first as a zooid
    /// given that name before names came only from briefs, when none of
    /// that name is here.
    fn named(f: &Fixture, brief: &str, name: &str, resident: bool) -> RunRequest {
        f.existing_named(brief, name);
        let mut request = f.request(brief);
        request.zooid = ZooidWish {
            name: Some(name.to_owned()),
            resident,
            ..Default::default()
        };
        request
    }

    fn add_person(f: &Fixture, label: &str) -> Id {
        Relations::with_storage(f.storage.clone())
            .add(
                ProfileInput {
                    label: label.to_owned(),
                    ..Default::default()
                },
                None,
                &[],
            )
            .unwrap()
            .person
    }

    fn set_unit(f: &Fixture, state: &str) {
        *f.launcher.state.lock().unwrap() = state.to_owned();
    }

    /// A name addresses a zooid that exists; it never names a new one. A
    /// new zooid's name comes from its brief (decided 14 Dec 2026: "A name is a
    /// powerful thing that can carry a lot of implicit baggage and
    /// expectations").
    #[test]
    fn a_launch_by_name_starts_only_a_zooid_that_exists_and_never_renames_it() {
        let f = fixture();
        // A name no zooid holds refuses, starts nothing and writes nothing.
        for unknown in ["solo-test", "Bad", "bad name", ""] {
            let error = f
                .spawn
                .run(&f.request_named("Named task.", unknown))
                .unwrap_err();
            let error = format!("{error:#}");
            assert!(error.contains("no zooid is named"), "{unknown}: {error}");
            assert!(error.contains("from its brief"), "{unknown}: {error}");
        }
        assert!(f.launcher.started.lock().unwrap().is_empty());
        assert!(f.spawn.list().unwrap().is_empty(), "nothing was written");
        // A zooid that was given its name before is launched by it.
        f.existing_named("Named task.", "solo-test");
        let launched = f
            .spawn
            .run(&named(&f, "Named task.", "solo-test", false))
            .unwrap();
        assert_eq!(launched.name, "solo-test");
        assert_eq!(launched.unit, "spawn-solo-test");
        assert_eq!(launched.unprefixed, None);
        set_unit(&f, "inactive");
        f.settle("solo-test", &launched).unwrap();
        assert!(!f.persona("solo-test").unwrap().retired);
        // The stored name is the zooid's: without a name it keeps it.
        let again = f.spawn.run(&f.request("Named task.")).unwrap();
        assert_eq!(again.name, "solo-test");
        set_unit(&f, "inactive");
        f.settle("solo-test", &again).unwrap();
        // Another zooid's name refuses, and starts nothing: a relaunch never
        // renames a zooid.
        f.existing_named("Other task.", "other-name");
        let started = f.launcher.started.lock().unwrap().len();
        let error = f
            .spawn
            .run(&f.request_named("Named task.", "other-name"))
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("already the name of zooid"),
            "{error:#}"
        );
        assert_eq!(f.launcher.started.lock().unwrap().len(), started);
        // A changed brief may not take the name: it would be another zooid
        // on the same persona, and its runs, rest and show would not be
        // told apart from this one's.
        let error = f
            .spawn
            .run(&f.request_named("Named task, changed.", "solo-test"))
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("already the name of zooid"),
            "{error:#}"
        );
        assert_eq!(f.launcher.started.lock().unwrap().len(), started);
        assert_eq!(f.spawn.list().unwrap().len(), 2, "no zooid was added");
    }

    #[test]
    fn a_resident_adopts_a_live_persona_wakes_whole_and_settlement_keeps_it() {
        let f = fixture();
        let existing = add_person(&f, "agy-test");
        // No unit running: the live persona is the zooid's, with or without
        // the old flag (no kinds of zooid).
        let launched = f
            .spawn
            .run(&named(&f, "Live as agy.", "agy-test", true))
            .unwrap();
        assert_eq!(launched.persona, existing);
        let run = &f.spawn.show("agy-test").unwrap().runs[0];
        assert!(run.resident);
        // While its unit runs, a second context refuses.
        let error = f
            .spawn
            .run(&named(&f, "Live as agy.", "agy-test", true))
            .unwrap_err();
        assert!(format!("{error:#}").contains("is running"), "{error:#}");
        // Its brief colors the wake, and it was told the one lifecycle every
        // zooid has.
        let prompt = prompt_of(&f, 0);
        assert!(prompt.contains("STUB-WAKE about Live as agy."), "{prompt}");
        assert!(
            prompt.contains("Your persona outlives this run"),
            "{prompt}"
        );
        assert!(
            !prompt.contains("Your context ends when the task ends"),
            "{prompt}"
        );
        // Settled, it told its spawner and stays live.
        set_unit(&f, "inactive");
        f.settle("agy-test", &launched).unwrap();
        assert!(f.told("agy-test").starts_with("agy-test finished"));
        assert!(!f.persona("agy-test").unwrap().retired);
        let run = &f.spawn.show("agy-test").unwrap().runs[0];
        assert!(run.settle_failure.is_empty(), "{:?}", run.settle_failure);
        // Its next context starts while the persona is live.
        let next = f
            .spawn
            .run(&named(&f, "Live as agy.", "agy-test", true))
            .unwrap();
        assert_eq!(next.persona, existing);
    }

    #[test]
    fn both_launch_declarations_use_the_same_default_and_explicit_wake_budget() {
        let [task, resident] = [false, true].map(|resident| {
            let renderer = StubRenderer::default();
            let calls = renderer.calls.clone();
            let f = fixture_full(
                FakeLauncher::default(),
                renderer,
                "export TRIBLESPACE_PEERS=none\n",
            );
            f.spawn
                .run(&named(&f, "Whole wake.", "whole-test", resident))
                .unwrap();
            assert_eq!(*calls.lock().unwrap(), [PLAIN_MEMORY_CHARS]);
            calls.lock().unwrap().clear();
            let mut covered = named(&f, "Sized wake.", "cover-test", resident);
            covered.cover = CoverWish {
                percent: Some(20.0),
                window: Some(200_000),
            };
            f.spawn.run(&covered).unwrap();
            let budgets = calls.lock().unwrap().clone();
            assert!(matches!(budgets.as_slice(), [0, _]));
            budgets
        });
        assert_eq!(task, resident);
    }

    #[test]
    fn a_resident_launch_that_never_starts_leaves_a_live_persona_live() {
        let f = fixture_with(FakeLauncher {
            refuse: true,
            ..Default::default()
        });
        add_person(&f, "kept-test");
        assert!(f
            .spawn
            .run(&named(&f, "Never starts, kept.", "kept-test", true))
            .is_err());
        assert!(!f.persona("kept-test").unwrap().retired);
        // One the launch made live is retired again, as before.
        assert!(f
            .spawn
            .run(&named(&f, "Never starts, fresh.", "fresh-test", true))
            .is_err());
        assert!(f.persona("fresh-test").unwrap().retired);
    }

    #[test]
    fn an_agy_context_agy_summarised_is_observed_as_such() {
        let f = fixture();
        let mut request = f.request("Agy life to its summary.");
        request.provider = Provider::Agy;
        let launched = f.spawn.run(&request).unwrap();
        let home = agy_home_of(&f, &launched.name);
        agy_ran(&home, &launched.report, "c-1", &[50_000, 400_000, SUMMARY]);
        settle_as(&f, &launched, Exit::from_systemd("exited", "0", "success")).unwrap();
        let run = &f.spawn.show(&launched.name).unwrap().runs[0];
        assert!(run.compacted && !run.context_full);
        // No forecast is recorded any more (5 Dec 2026).
        assert!(run.context_occupancy.is_empty() && run.context_limit.is_empty());
        assert!(reached_its_limit(run).is_ok());
        let told = f.told(&launched.name);
        assert!(
            told.contains("Its provider summarised its conversation, so that context ended."),
            "{told}"
        );
        assert!(!told.contains("past its context limit"), "{told}");

        // Fixture (a) at settlement: a context that grew past the old limit
        // (388,170) and was never summarised records no end.
        let mut request = f.request("Agy life past the old limit.");
        request.provider = Provider::Agy;
        let grown = f.spawn.run(&request).unwrap();
        let home = agy_home_of(&f, &grown.name);
        agy_ran(&home, &grown.report, "c-2", &[50_000, 400_000, 505_786]);
        settle_as(&f, &grown, Exit::from_systemd("exited", "0", "success")).unwrap();
        let run = &f.spawn.show(&grown.name).unwrap().runs[0];
        assert!(!run.compacted && !run.context_full && !run.limit_ended);
        assert!(run.context_occupancy.is_empty() && run.context_limit.is_empty());
        assert!(reached_its_limit(run).is_err());
        assert!(!f.told(&grown.name).contains("Its provider summarised"));
        // It continues, however full.
        set_unit(&f, "inactive");
        let again = f.spawn.run(&request).unwrap();
        assert_eq!(
            again.agy_resume.conversation.as_deref(),
            Some("c-2"),
            "{}",
            again.agy_resume.reason
        );
        assert!(again.agy_resume.reason.contains("at 505786 tokens"));
    }

    /// A run settled before 5 Dec 2026 recorded its context past the
    /// forecast limit then kept. Today its transcript shows no summary, but
    /// its recorded end still stands: a context that ended stays ended.
    #[test]
    fn a_context_recorded_past_the_old_limit_stays_ended() {
        let f = fixture();
        let mut request = f.request("Agy context ended under the old limit.");
        request.provider = Provider::Agy;
        let a = f.spawn.run(&request).unwrap();
        let name = a.name.clone();
        let home = agy_home_of(&f, &name);
        agy_ran(&home, &a.report, "c-1", &[50_000, 400_000]);
        settle_as(&f, &a, Exit::from_systemd("exited", "0", "success")).unwrap();
        // What the old settlement wrote (growth 350,000, output 37,214).
        f.spawn
            .publish(entity! { ExclusiveId::force_ref(&a.run) @
                attrs::life_occupancy: 400_000u64,
                attrs::life_limit: 124_786u64,
            })
            .unwrap();
        let ended = &f.spawn.show(&name).unwrap().runs[0];
        assert_eq!(ended.context_occupancy, [400_000]);
        assert!(reached_its_limit(ended).is_ok());

        set_unit(&f, "inactive");
        let b = f.spawn.run(&request).unwrap();
        assert_eq!(b.name, name);
        assert_eq!(b.agy_resume.conversation, None, "{}", b.agy_resume.reason);
        let reason = &b.agy_resume.reason;
        assert!(
            reason.contains(&format!(
                "conversation c-1 ended its context: run {:x}'s settlement recorded that its \
                 context was past the limit then kept",
                a.run
            )),
            "{reason}"
        );
        assert!(!f.script(1).contains("--conversation"));
    }

    /// agy's own result reports the context full, with no sign of it in the
    /// transcript: the run's record ends the context, and its conversation
    /// is not continued even though the transcript alone would allow it.
    #[test]
    fn a_context_agy_reported_full_in_its_result_ends_and_stays_ended() {
        let f = fixture();
        let mut request = named(&f, "Resident full-test going on.", "full-test", true);
        request.provider = Provider::Agy;
        let launched = f.spawn.run(&request).unwrap();
        let home = agy_home_of(&f, "full-test");
        agy_ran(&home, &launched.report, "c-1", &[50_000, 120_000]);
        std::fs::write(
            &launched.report,
            hook_ended(
                "API error (attempt 1): INVALID_ARGUMENT: The input token count (530000) exceeds \
                 the maximum number of tokens allowed (512000).",
            ),
        )
        .unwrap();
        set_unit(&f, "deactivating");
        settle_as(
            &f,
            &launched,
            Exit::from_systemd("exited", "3", "exit-code"),
        )
        .unwrap();
        let run = newest_run(&f.spawn, &launched);
        assert!(
            run.context_full && !run.compacted && run.limit_ended,
            "{run:?}"
        );
        assert!(ended_clean(&run, false), "{}", describe_end(&run));
        let end = describe_end(&run);
        assert!(end.contains("reported its context full"), "{end}");
        let told = f.told("full-test");
        assert!(told.contains("reported its context full"), "{told}");
        assert!(told.contains("Its next context starts by itself"), "{told}");
        assert_eq!(f.launcher.waiters.lock().unwrap().len(), 1);
        set_unit(&f, "inactive");
        let NextContext::Started(second) = next(&f, "full-test", launched.run).unwrap() else {
            panic!("no next context started");
        };
        assert_eq!(
            second.agy_resume.conversation, None,
            "{}",
            second.agy_resume.reason
        );
        assert!(
            second.agy_resume.reason.contains("agy reported it full"),
            "{}",
            second.agy_resume.reason
        );
    }

    #[test]
    fn a_residents_fresh_life_waits_for_its_previous_context_in_the_archive() {
        let f = fixture();
        let mut request = named(&f, "Resident agy.", "res-test", true);
        request.provider = Provider::Agy;
        let first = f.spawn.run(&request).unwrap();
        let home = agy_home_of(&f, "res-test");
        // A run with no recorded end: nothing new starts.
        set_unit(&f, "inactive");
        let error = f.spawn.run(&request).unwrap_err();
        assert!(
            format!("{error:#}").contains("no recorded end"),
            "{error:#}"
        );
        // Its context ends at its limit and is archived: a fresh context starts.
        agy_ran(&home, &first.report, "c-1", &[50_000, 400_000, SUMMARY]);
        settle_as(&f, &first, Exit::from_systemd("exited", "0", "success")).unwrap();
        let run = &f.spawn.show("res-test").unwrap().runs[0];
        assert_eq!(run.archive_imported, run.archive_end);
        assert!(!run.archive_imported.is_empty());
        let second = f.spawn.run(&request).unwrap();
        assert_eq!(second.agy_resume.conversation, None);
        // That context's conversation will not import: the next waits.
        agy_ran(&home, &second.report, "c-2", &[50_000, 400_000, SUMMARY]);
        let path = super::super::agy::transcript(&home, "c-2").unwrap();
        std::fs::write(&path, "{not json\n").unwrap();
        set_unit(&f, "inactive");
        settle_as(&f, &second, Exit::from_systemd("exited", "0", "success")).unwrap();
        let run = &f.spawn.show("res-test").unwrap().runs[1];
        assert!(run.archive_imported.is_empty());
        let started = f.launcher.started.lock().unwrap().len();
        let error = f.spawn.run(&request).unwrap_err();
        assert!(
            format!("{error:#}").contains("not in the archive yet"),
            "{error:#}"
        );
        assert_eq!(f.launcher.started.lock().unwrap().len(), started);
        assert!(!f.persona("res-test").unwrap().retired);
    }

    // ---- A resident's next context: started by itself when a context ended
    // cleanly at its recorded limit, reported in every other case.

    /// A resident agy zooid named `name`, launched once, its context run to
    /// `occupancies` and settled with `exit`.
    fn resident_context(f: &Fixture, name: &str, occupancies: &[u64], exit: Exit) -> Launched {
        let mut request = named(f, &format!("Resident {name} going on."), name, true);
        request.provider = Provider::Agy;
        let launched = f.spawn.run(&request).unwrap();
        let home = agy_home_of(f, name);
        agy_ran(&home, &launched.report, "c-1", occupancies);
        settle_as(f, &launched, exit).unwrap();
        launched
    }

    fn clean() -> Exit {
        Exit::from_systemd("exited", "0", "success")
    }

    /// What the zooid told the spawner beside its settlement messages.
    fn told_otherwise(f: &Fixture, name: &str) -> Vec<String> {
        f.inbox()
            .into_iter()
            .filter_map(|body| match body {
                crate::message::MessageText::Text(text)
                    if text.starts_with(&format!("{name}'s next context")) =>
                {
                    Some(text)
                }
                _ => None,
            })
            .collect()
    }

    fn next(f: &Fixture, name: &str, after: Id) -> Result<NextContext> {
        f.spawn
            .next_context(name, after, Duration::ZERO, Duration::ZERO)
    }

    #[test]
    fn a_resident_at_its_limit_starts_its_next_context_by_itself() {
        let f = fixture();
        let first = resident_context(&f, "next-test", &[50_000, 400_000, SUMMARY], clean());
        let script = f.launcher.started.lock().unwrap()[0].script.clone();
        // Settlement told the spawner, and started the waiter in the ended
        // unit's own script, never a second environment.
        let told = f.told("next-test");
        assert!(
            told.contains("Its next context starts by itself once this unit is gone (unit spawn-next-test:next)."),
            "{told}"
        );
        let waiters = f.launcher.waiters.lock().unwrap().clone();
        assert_eq!(
            waiters,
            [WaiterSpec {
                unit: "spawn-next-test:next".to_owned(),
                workdir: std::fs::canonicalize(f.directory.path().join("lane")).unwrap(),
                script: script.clone(),
                log: first.log.clone(),
            }]
        );
        assert!(waiters[0].systemd_run_args().ends_with(&[
            "/bin/bash".to_owned(),
            script.display().to_string(),
            "next".to_owned()
        ]));
        // The waiter, once the unit is gone: the same zooid, brief, provider,
        // effort, working directory and spawner, its record naming the context
        // that started it.
        set_unit(&f, "inactive");
        let NextContext::Started(second) = next(&f, "next-test", first.run).unwrap() else {
            panic!("no next context started");
        };
        assert_eq!(second.spawn, first.spawn);
        let view = f.spawn.show("next-test").unwrap();
        let [one, two] = view.runs.as_slice() else {
            panic!("{} runs", view.runs.len());
        };
        assert_eq!(two.id, second.run);
        assert_eq!(two.previous_context, [first.run]);
        assert!(one.previous_context.is_empty());
        assert!(two.resident);
        for (a, b) in [
            (&one.provider, &two.provider),
            (&one.effort, &two.effort),
            (&one.workdir, &two.workdir),
        ] {
            assert_eq!(a, b);
        }
        assert_eq!(one.spawner, two.spawner);
        // It woke as a resident started by its spawner's label, not its id,
        // and its own script carries the waiter for its own end.
        let prompt = std::fs::read_to_string(f.spawn.launch.file("next-test", "prompt")).unwrap();
        assert!(prompt.contains("started by agent-cc"), "{prompt}");
        assert!(f
            .script(1)
            .contains(&format!("next-context next-test --after {:x}", second.run)));
        assert!(render_show(&view, false)
            .contains(&format!("started by itself after: {:x}", first.run)));
        // A second waiter for the same end finds that context and starts none.
        set_unit(&f, "inactive");
        let started = f.launcher.started.lock().unwrap().len();
        assert!(matches!(
            next(&f, "next-test", first.run).unwrap(),
            NextContext::AlreadyStarted(run) if run == second.run
        ));
        assert_eq!(f.launcher.started.lock().unwrap().len(), started);
        assert!(told_otherwise(&f, "next-test").is_empty());
    }

    #[test]
    fn a_resident_told_to_rest_gets_no_next_context() {
        let f = fixture();
        let mut request = named(&f, "Resident going on.", "rest-test", true);
        request.provider = Provider::Agy;
        let launched = f.spawn.run(&request).unwrap();
        f.spawn
            .declare(&super::super::DeclareRequest {
                name: "rest-test".to_owned(),
                place: super::super::PlaceWish::At(super::super::Place::Rest),
                model_spec: None,
                model_label: None,
                reason: Some("goodbye".to_owned()),
                persona: "agent-cc".to_owned(),
            })
            .unwrap();
        agy_ran(
            &agy_home_of(&f, "rest-test"),
            &launched.report,
            "c-1",
            &[50_000, 400_000, SUMMARY],
        );
        settle_as(&f, &launched, clean()).unwrap();
        let told = f.told("rest-test");
        assert!(
            told.contains("Its next context does not start by itself: it was told to rest"),
            "{told}"
        );
        assert!(f.launcher.waiters.lock().unwrap().is_empty());
        // A waiter that runs anyway (the rest came after it started) stops,
        // and says so.
        set_unit(&f, "inactive");
        let started = f.launcher.started.lock().unwrap().len();
        let error = format!("{:#}", next(&f, "rest-test", launched.run).unwrap_err());
        assert!(error.contains("it was told to rest"), "{error}");
        assert_eq!(f.launcher.started.lock().unwrap().len(), started);
        // Its persona rests with it (settlement retired it), so the waiter's
        // refusal is returned, not sent: settlement's notice already said
        // it was told to rest.
        assert!(told_otherwise(&f, "rest-test").is_empty());
    }

    /// A fed agy resident whose conversation is past its limit, transcript
    /// only: no result event was written for its last turn.
    fn agy_at_limit_without_result(f: &Fixture, name: &str) -> Launched {
        let mut request = named(f, &format!("Resident {name} going on."), name, true);
        request.provider = Provider::Agy;
        let launched = f.spawn.run(&request).unwrap();
        let _ = std::fs::remove_file(&launched.report);
        let path = agy_transcript(
            &agy_home_of(f, name),
            "c-1",
            &[
                agy_line(0, 0),
                agy_line(1, 50_000),
                agy_line(2, 400_000),
                agy_line(3, SUMMARY),
            ],
            "",
        );
        // Changed after the run started, as a live conversation is.
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(std::time::SystemTime::now() + Duration::from_secs(1))
            .unwrap();
        launched
    }

    #[test]
    fn a_life_at_its_limit_with_no_result_event_still_goes_on() {
        let f = fixture();
        let first = agy_at_limit_without_result(&f, "noresult-test");
        set_unit(&f, "deactivating");
        settle_as(&f, &first, clean()).unwrap();
        let run = newest_run(&f.spawn, &first);
        assert!(run.compacted);
        assert_eq!(run.source_locator, ["session/c-1"]);
        assert_eq!(f.launcher.waiters.lock().unwrap().len(), 1);
        set_unit(&f, "inactive");
        let NextContext::Started(second) = next(&f, "noresult-test", first.run).unwrap() else {
            panic!("no next context started");
        };
        assert_eq!(second.persona, first.persona);
        assert_eq!(newest_run(&f.spawn, &second).previous_context, [first.run]);
    }

    /// agy's own result when the context-limit hook ended the turn (agy 1.5.20,
    /// probed on sky 29 Nov 2026: status ERROR, the hook's message as the
    /// error, exit 3).
    fn hook_ended(error: &str) -> String {
        serde_json::json!({"event": "result", "result": {
            "conversation_id": "c-1", "status": "ERROR", "response": "",
            "error": error, "num_turns": 3, "finished_reason": "error",
            "usage": {"input_tokens": 0, "output_tokens": 0, "thinking_tokens": 0,
                      "cache_read_tokens": 0, "total_tokens": 0}}})
        .to_string()
            + "\n"
    }

    #[test]
    fn a_life_the_limit_hook_ended_is_a_clean_end_at_its_limit() {
        let f = fixture();
        let first = agy_at_limit_without_result(&f, "hookend-test");
        std::fs::write(
            &first.report,
            hook_ended("zooid context limit: this context ends here, its conversation archived"),
        )
        .unwrap();
        set_unit(&f, "deactivating");
        settle_as(&f, &first, Exit::from_systemd("exited", "3", "exit-code")).unwrap();
        let run = newest_run(&f.spawn, &first);
        assert_eq!(run.exit_code, [3], "the exit is kept as it was");
        assert!(ended_clean(&run, false), "{}", describe_end(&run));
        assert_eq!(f.launcher.waiters.lock().unwrap().len(), 1);
        let told = f.told("hookend-test");
        assert!(told.contains("Its next context starts by itself"), "{told}");
        set_unit(&f, "inactive");
        assert!(matches!(
            next(&f, "hookend-test", first.run).unwrap(),
            NextContext::Started(_)
        ));
    }

    /// A resident agy context its provider summarised between its second
    /// and third model call, with no CHECKPOINT record: the third reads
    /// less than the second. The fall is the fallback signal; the one real
    /// compaction on sky (da37f211) shows both.
    fn agy_summarised_without_result(f: &Fixture, name: &str) -> Launched {
        let launched = agy_at_limit_without_result(f, name);
        let path = agy_transcript(
            &agy_home_of(f, name),
            "c-1",
            &[
                agy_line(0, 0),
                agy_line(1, 50_000),
                agy_line(2, 300_000),
                agy_line(3, 120_000),
            ],
            "",
        );
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(std::time::SystemTime::now() + Duration::from_secs(1))
            .unwrap();
        launched
    }

    #[test]
    fn a_context_the_provider_summarised_ends_cleanly_and_goes_on() {
        let f = fixture();
        let first = agy_summarised_without_result(&f, "summary-test");
        // What the hook told the zooid, as agy writes it back: read from
        // the same transcript the hook read.
        let home = agy_home_of(&f, "summary-test");
        let text =
            std::fs::read_to_string(super::super::agy::transcript(&home, "c-1").unwrap()).unwrap();
        let fill = super::super::agy::context_fill(text.lines()).unwrap();
        std::fs::write(
            &first.report,
            hook_ended(&super::super::agy::context_over_reason(&fill)),
        )
        .unwrap();
        set_unit(&f, "deactivating");
        settle_as(&f, &first, Exit::from_systemd("exited", "3", "exit-code")).unwrap();
        let run = newest_run(&f.spawn, &first);
        assert_eq!(run.exit_code, [3], "the exit is kept as it was");
        assert!(ended_clean(&run, false), "{}", describe_end(&run));
        assert!(
            reached_its_limit(&run).is_ok(),
            "{:?}",
            reached_its_limit(&run)
        );
        // Read apart from a context that ran to its limit.
        let end = describe_end(&run);
        assert!(end.contains("summarised"), "{end}");
        assert!(!end.contains("at its limit"), "{end}");
        assert!(run.compacted && run.limit_ended && !run.context_full);
        let told = f.told("summary-test");
        assert!(told.contains("summarised its conversation"), "{told}");
        assert!(!told.contains("past its context limit"), "{told}");
        assert!(told.contains("Its next context starts by itself"), "{told}");
        assert_eq!(f.launcher.waiters.lock().unwrap().len(), 1);
        set_unit(&f, "inactive");
        let NextContext::Started(second) = next(&f, "summary-test", first.run).unwrap() else {
            panic!("no next context started");
        };
        assert_eq!(newest_run(&f.spawn, &second).previous_context, [first.run]);
        assert_eq!(second.agy_resume.conversation, None);
    }

    #[test]
    fn a_summarised_context_that_exited_by_itself_still_goes_on() {
        let f = fixture();
        let first = resident_context(
            &f,
            "summary-exit-test",
            &[50_000, 300_000, 120_000],
            clean(),
        );
        let run = newest_run(&f.spawn, &first);
        assert!(
            reached_its_limit(&run).is_ok(),
            "{:?}",
            reached_its_limit(&run)
        );
        assert!(
            describe_end(&run).contains("summarised"),
            "{}",
            describe_end(&run)
        );
        set_unit(&f, "inactive");
        assert!(matches!(
            next(&f, "summary-exit-test", first.run).unwrap(),
            NextContext::Started(_)
        ));
    }

    #[test]
    fn a_summarised_conversation_is_never_continued() {
        let f = fixture();
        let mut request = f.request("Agy task summarised.");
        request.provider = Provider::Agy;
        let launched = f.spawn.run(&request).unwrap();
        let home = agy_home_of(&f, &launched.name);
        agy_ran(&home, &launched.report, "c-1", &[50_000, 300_000, 120_000]);
        settle_as(&f, &launched, clean()).unwrap();
        set_unit(&f, "inactive");
        let again = f.spawn.run(&request).unwrap();
        assert_eq!(again.name, launched.name);
        assert_eq!(
            again.agy_resume.conversation, None,
            "{}",
            again.agy_resume.reason
        );
        assert!(
            again.agy_resume.reason.contains("summarised"),
            "{}",
            again.agy_resume.reason
        );
    }

    #[test]
    fn an_exit_without_the_limit_marker_or_below_the_limit_stays_an_unclean_end() {
        for (case, error, over, exit) in [
            (
                "other-error",
                "tool execution crashed",
                true,
                Exit::from_systemd("exited", "3", "exit-code"),
            ),
            (
                "signal",
                "zooid context limit: this context ends here",
                true,
                Exit::from_systemd("killed", "TERM", "signal"),
            ),
            (
                "not-over",
                "zooid context limit: this context ends here",
                false,
                Exit::from_systemd("exited", "3", "exit-code"),
            ),
        ] {
            let f = fixture();
            let name = format!("{case}-test");
            let first = agy_at_limit_without_result(&f, &name);
            if !over {
                agy_transcript(
                    &agy_home_of(&f, &name),
                    "c-1",
                    &[agy_line(0, 0), agy_line(1, 50_000)],
                    "",
                );
            }
            std::fs::write(&first.report, hook_ended(error)).unwrap();
            set_unit(&f, "inactive");
            settle_as(&f, &first, exit).unwrap();
            let run = newest_run(&f.spawn, &first);
            assert!(!ended_clean(&run, false), "{case}: {}", describe_end(&run));
            assert!(!run.provider_error_ended, "{case}: {run:?}");
            if !over {
                assert!(
                    !run.compacted && !run.context_full && !run.limit_ended,
                    "{case}: {run:?}"
                );
            }
            assert!(f.launcher.waiters.lock().unwrap().is_empty(), "{case}");
            assert!(next(&f, &name, first.run).is_err(), "{case}");
            assert_eq!(f.launcher.started.lock().unwrap().len(), 1, "{case}");
        }

        // Agy provider errors (quota exhausted, HTTP 503 Unavailable) stay
        // unclean and non-limit ends, and arm provider-error rollover instead.
        for (case, error) in [
            ("quota-exhausted", "quota exhausted"),
            (
                "capacity-503",
                "API error (attempt 5): transport error (Unavailable, HTTP 503): No capacity \
                 available for model gemini-4-neon-high on the server",
            ),
        ] {
            let f = fixture();
            let name = format!("{case}-test");
            let first = agy_at_limit_without_result(&f, &name);
            agy_transcript(
                &agy_home_of(&f, &name),
                "c-1",
                &[agy_line(0, 0), agy_line(1, 50_000)],
                "",
            );
            std::fs::write(&first.report, hook_ended(error)).unwrap();
            set_unit(&f, "inactive");
            settle_as(&f, &first, Exit::from_systemd("exited", "3", "exit-code")).unwrap();
            let run = newest_run(&f.spawn, &first);
            assert!(!ended_clean(&run, false), "{case}: {}", describe_end(&run));
            assert!(
                !run.compacted && !run.context_full && !run.limit_ended,
                "{case}: {run:?}"
            );
            assert!(run.provider_error_ended, "{case}: {run:?}");
            assert_eq!(f.launcher.waiters.lock().unwrap().len(), 1, "{case}");
        }
    }

    #[test]
    fn a_next_context_is_told_its_predecessor_and_how_to_read_it() {
        let f = fixture();
        let first = resident_context(&f, "pred-test", &[50_000, 400_000, SUMMARY], clean());
        let opening = std::fs::read_to_string(f.spawn.launch.file("pred-test", "prompt")).unwrap();
        assert!(!opening.contains("Your previous context"), "{opening}");
        set_unit(&f, "inactive");
        let NextContext::Started(second) = next(&f, "pred-test", first.run).unwrap() else {
            panic!("no next context started");
        };
        let prompt = std::fs::read_to_string(f.spawn.launch.file("pred-test", "prompt")).unwrap();
        assert_eq!(
            newest_run(&f.spawn, &second).prompt,
            [super::super::text_handle(&prompt)]
        );
        assert!(prompt.contains(&format!("run {:x}", first.run)), "{prompt}");
        assert!(
            prompt.contains("in the Archive as `session/c-1`"),
            "{prompt}"
        );
        // The archive is offered, not a read it must make.
        assert!(prompt.contains("on demand"), "{prompt}");
        assert!(!prompt.contains("--tail"), "{prompt}");
        // Who it is comes first, then its previous context, then the brief.
        let at = |needle: &str| prompt.find(needle).unwrap();
        assert!(at("# Who you are") < at("Your previous context"));
        assert!(at("Your previous context") < at("# Brief"));
        // Nothing asks it to report on the ended context.
        assert!(!prompt.contains("closing reply"), "{prompt}");
    }

    #[test]
    fn a_rest_recorded_after_a_clean_end_still_stops_the_next_context() {
        let f = fixture();
        let first = resident_context(&f, "late-rest", &[50_000, 400_000, SUMMARY], clean());
        assert_eq!(f.launcher.waiters.lock().unwrap().len(), 1);
        f.spawn
            .declare(&super::super::DeclareRequest {
                name: "late-rest".to_owned(),
                place: super::super::PlaceWish::At(super::super::Place::Rest),
                model_spec: None,
                model_label: None,
                reason: None,
                persona: "agent-cc".to_owned(),
            })
            .unwrap();
        set_unit(&f, "inactive");
        let error = format!("{:#}", next(&f, "late-rest", first.run).unwrap_err());
        assert!(error.contains("told to rest"), "{error}");
        assert_eq!(f.launcher.started.lock().unwrap().len(), 1);
    }

    fn despawn(
        f: &Fixture,
        name: &str,
        persona: &str,
        report: Option<&str>,
    ) -> Result<super::super::Despawning> {
        f.spawn.despawn(&super::super::DespawnRequest {
            name: name.to_owned(),
            persona: persona.to_owned(),
            report: report.map(str::to_owned),
            reason: None,
        })
    }

    #[test]
    fn a_bare_despawn_by_the_zooid_ends_it_with_no_next_context_even_at_its_limit() {
        let f = fixture();
        let mut request = named(&f, "Resident despawning.", "bye-test", true);
        request.provider = Provider::Agy;
        let launched = f.spawn.run(&request).unwrap();
        // The zooid's own word, with nothing more asked of it.
        let said = despawn(&f, "bye-test", "bye-test", None).unwrap();
        assert!(!said.already && !said.report);
        assert!(said.line("bye-test").contains("no report"));
        // Asked again, nothing new is written.
        assert!(despawn(&f, "bye-test", "bye-test", None).unwrap().already);
        // The feeder of the context under way feeds nothing more.
        let (end, texts) = feed_once(&f.spawn, "bye-test", launched.run, 3);
        assert_eq!(end, FeedEnd::Despawned);
        assert_eq!(texts.len(), 1, "only the prompt: {texts:?}");
        // The context then ends at its limit, cleanly: still no next context.
        agy_ran(
            &agy_home_of(&f, "bye-test"),
            &launched.report,
            "c-1",
            &[50_000, 400_000, SUMMARY],
        );
        set_unit(&f, "deactivating");
        settle_as(&f, &launched, clean()).unwrap();
        let told = f.told("bye-test");
        assert!(
            told.contains(&format!(
                "It despawned by its own word (declaration {:x}), with no report",
                said.declaration
            )),
            "{told}"
        );
        assert!(
            told.contains("Its next context does not start by itself: it despawned"),
            "{told}"
        );
        assert!(f.launcher.waiters.lock().unwrap().is_empty());
        set_unit(&f, "inactive");
        let error = format!("{:#}", next(&f, "bye-test", launched.run).unwrap_err());
        assert!(error.contains("it despawned"), "{error}");
        assert_eq!(f.launcher.started.lock().unwrap().len(), 1);
        let shown = render_show(&f.spawn.show("bye-test").unwrap(), false);
        assert!(shown.contains("declares: despawned, at rest"), "{shown}");
        assert!(shown.contains("  no report"), "{shown}");
    }

    #[test]
    fn a_spawner_may_despawn_its_zooid_with_a_report_and_no_one_else_may_give_one() {
        let f = fixture();
        let first = resident_context(&f, "spawned-bye", &[50_000], clean());
        add_person(&f, "stranger");
        let error = format!(
            "{:#}",
            despawn(&f, "spawned-bye", "stranger", Some("no")).unwrap_err()
        );
        assert!(
            error.contains("neither spawned-bye nor the spawner"),
            "{error}"
        );
        assert!(f
            .spawn
            .show("spawned-bye")
            .unwrap()
            .declared
            .heads
            .is_empty());
        let said = despawn(
            &f,
            "spawned-bye",
            "agent-cc",
            Some("Its purpose is fulfilled."),
        )
        .unwrap();
        assert!(said.report && !said.already);
        let view = f.spawn.show("spawned-bye").unwrap();
        let [head] = view.declared.heads.as_slice() else {
            panic!("{:?}", view.declared);
        };
        assert!(head.despawn);
        assert_eq!(head.report, ["Its purpose is fulfilled."]);
        assert!(
            render_show(&view, false).contains("--- despawn report\n  Its purpose is fulfilled.")
        );
        // The context it ended was over before the despawn: its notice says nothing of it.
        assert!(!f.told("spawned-bye").contains("despawned"));
        assert!(next(&f, "spawned-bye", first.run).is_err());
    }

    #[test]
    fn a_despawn_followed_by_a_new_place_no_longer_ends_the_feeder() {
        let f = fixture();
        let mut request = named(&f, "Resident placed again.", "back-test", true);
        request.provider = Provider::Agy;
        let launched = f.spawn.run(&request).unwrap();
        despawn(&f, "back-test", "back-test", None).unwrap();
        f.spawn
            .declare(&super::super::DeclareRequest {
                name: "back-test".to_owned(),
                place: super::super::PlaceWish::Here,
                model_spec: None,
                model_label: None,
                reason: None,
                persona: "agent-cc".to_owned(),
            })
            .unwrap();
        let (end, _) = feed_once(&f.spawn, "back-test", launched.run, 2);
        assert_eq!(end, FeedEnd::Rounds);
    }

    /// No kinds of zooid (JP, 29 Nov): a zooid spawned with no resident
    /// flag that runs out of context goes on exactly as any other.
    #[test]
    fn a_plain_zooid_at_its_limit_goes_on_like_any_other() {
        let f = fixture();
        let mut request = f.request("A plain agy zooid, spawned with no flag.");
        request.provider = Provider::Agy;
        let first = f.spawn.run(&request).unwrap();
        agy_ran(
            &agy_home_of(&f, &first.name),
            &first.report,
            "c-1",
            &[50_000, 400_000, SUMMARY],
        );
        set_unit(&f, "deactivating");
        settle_as(&f, &first, clean()).unwrap();
        assert!(!f.persona(&first.name).unwrap().retired);
        assert_eq!(f.launcher.waiters.lock().unwrap().len(), 1);
        set_unit(&f, "inactive");
        let NextContext::Started(second) = next(&f, &first.name, first.run).unwrap() else {
            panic!("no next context started");
        };
        assert_eq!((second.spawn, second.persona), (first.spawn, first.persona));
        let prompt = std::fs::read_to_string(second.report.with_extension("prompt")).unwrap();
        assert!(
            prompt.contains("in the Archive as `session/c-1`"),
            "{prompt}"
        );
    }

    /// A next context names its predecessor's tail, so it waits for that tail
    /// in the archive even when its persona was retired by hand.
    #[test]
    fn a_next_context_waits_for_its_predecessors_archive_even_when_revived() {
        let f = fixture();
        let mut request = named(&f, "Revived by hand.", "revived-test", false);
        request.provider = Provider::Agy;
        let first = f.spawn.run(&request).unwrap();
        let home = agy_home_of(&f, "revived-test");
        agy_ran(&home, &first.report, "c-1", &[50_000, 400_000, SUMMARY]);
        // Its context measures past its limit, but its conversation will not
        // import: one line in it is not JSON.
        let path = super::super::agy::transcript(&home, "c-1").unwrap();
        append(&path, "{not json");
        set_unit(&f, "deactivating");
        settle_as(&f, &first, clean()).unwrap();
        let ended = newest_run(&f.spawn, &first);
        assert!(ended.compacted);
        assert!(
            ended.archive_imported.is_empty(),
            "{:?}",
            ended.archive_outcome
        );
        retire(&f, "revived-test");
        set_unit(&f, "inactive");
        let error = format!("{:#}", next(&f, "revived-test", first.run).unwrap_err());
        assert!(error.contains("not in the archive yet"), "{error}");
        assert_eq!(f.launcher.started.lock().unwrap().len(), 1);
    }

    #[test]
    fn settlement_retires_a_zooid_only_once_it_rests() {
        let f = fixture();
        let launched = f.spawn.run(&f.request("It rests at its end.")).unwrap();
        despawn(&f, &launched.name, "agent-cc", None).unwrap();
        set_unit(&f, "inactive");
        f.settle(&launched.name, &launched).unwrap();
        assert!(f.persona(&launched.name).unwrap().retired);
    }

    #[test]
    fn a_resident_that_failed_or_ended_early_is_reported_not_restarted() {
        let f = fixture();
        resident_context(
            &f,
            "failed-test",
            &[50_000, 400_000, SUMMARY],
            Exit::from_systemd("exited", "3", "exit-code"),
        );
        let told = f.told("failed-test");
        assert!(
            told.contains(
                "Its next context does not start by itself: it did not end cleanly (exit 3, \
                 after its provider summarised its conversation)."
            ),
            "{told}"
        );
        resident_context(&f, "early-test", &[50_000, 120_000], clean());
        let told = f.told("early-test");
        assert!(
            told.contains(
                "Its next context does not start by itself: its context did not end (agy \
                 neither compacted it nor found it full)."
            ),
            "{told}"
        );
        resident_context(
            &f,
            "killed-test",
            &[50_000, 400_000, SUMMARY],
            Exit::from_systemd("killed", "TERM", "signal"),
        );
        assert!(f
            .told("killed-test")
            .contains("Its next context does not start by itself: it did not end cleanly"));
        assert!(f.launcher.waiters.lock().unwrap().is_empty());
        // A zooid spawned without the old flag that reaches its limit goes
        // on like any other: a_plain_zooid_at_its_limit_goes_on_like_any_other.
    }

    #[test]
    fn a_waiter_whose_unit_still_runs_starts_nothing_and_says_so() {
        let f = fixture();
        let first = resident_context(&f, "busy-test", &[50_000, 400_000, SUMMARY], clean());
        set_unit(&f, "deactivating");
        let started = f.launcher.started.lock().unwrap().len();
        let error = format!("{:#}", next(&f, "busy-test", first.run).unwrap_err());
        assert!(
            error.contains("its unit spawn-busy-test is still deactivating"),
            "{error}"
        );
        assert_eq!(f.launcher.started.lock().unwrap().len(), started);
        let said = told_otherwise(&f, "busy-test");
        assert!(
            said.len() == 1 && said[0].starts_with("busy-test's next context was not started"),
            "{said:?}"
        );
    }

    #[test]
    fn lives_that_keep_ending_within_minutes_stop_starting_by_themselves() {
        let f = fixture();
        let mut context = resident_context(&f, "quick-test", &[50_000, 400_000, SUMMARY], clean());
        // Each context in a test lasts milliseconds: the first two go on.
        for conversation in ["c-2", "c-3"] {
            set_unit(&f, "inactive");
            let NextContext::Started(next_context) = next(&f, "quick-test", context.run).unwrap()
            else {
                panic!("no next context");
            };
            context = next_context;
            agy_ran(
                &agy_home_of(&f, "quick-test"),
                &context.report,
                conversation,
                &[50_000, 400_000, SUMMARY],
            );
            settle_as(&f, &context, clean()).unwrap();
        }
        // The inbox is not in time order: count what was said.
        let told = told_all(&f, "quick-test");
        assert_eq!(told.len(), 3);
        let going_on = told
            .iter()
            .filter(|text| text.contains("Its next context starts by itself"))
            .count();
        assert_eq!(going_on, 2, "{told:?}");
        let stopped = format!(
            "Its next context does not start by itself: its last {QUICK_CONTEXTS} contexts each ended \
             within {} minutes.",
            QUICK_CONTEXT.as_secs() / 60
        );
        let stopping: Vec<_> = told.iter().filter(|text| text.contains(&stopped)).collect();
        assert!(
            stopping.len() == 1 && stopping[0].contains("Its conversation c-3"),
            "{told:?}"
        );
        assert_eq!(f.launcher.waiters.lock().unwrap().len(), 2);
    }

    #[test]
    fn a_resident_placed_on_another_host_goes_on_there_not_here() {
        let f = fixture();
        let mut request = named(&f, "Resident going on.", "away-test", true);
        request.provider = Provider::Agy;
        let launched = f.spawn.run(&request).unwrap();
        let elsewhere = other_host();
        f.spawn
            .declare(&super::super::DeclareRequest {
                name: "away-test".to_owned(),
                place: super::super::PlaceWish::At(super::super::Place::Host(elsewhere)),
                model_spec: None,
                model_label: None,
                reason: None,
                persona: "agent-cc".to_owned(),
            })
            .unwrap();
        agy_ran(
            &agy_home_of(&f, "away-test"),
            &launched.report,
            "c-1",
            &[50_000, 400_000, SUMMARY],
        );
        settle_as(&f, &launched, clean()).unwrap();
        let told = f.told("away-test");
        assert!(
            told.contains(
                "Its next context does not start by itself: it declares that it lives on host"
            ),
            "{told}"
        );
        assert!(f.launcher.waiters.lock().unwrap().is_empty());
        // Declared here, it goes on here.
        f.spawn
            .declare(&super::super::DeclareRequest {
                name: "away-test".to_owned(),
                place: super::super::PlaceWish::Here,
                model_spec: None,
                model_label: None,
                reason: None,
                persona: "agent-cc".to_owned(),
            })
            .unwrap();
        set_unit(&f, "inactive");
        assert!(matches!(
            next(&f, "away-test", launched.run).unwrap(),
            NextContext::Started(_)
        ));
    }

    /// Whether an agy home's hooks give Stop exactly one handler, and it
    /// is `inbox agy-idle` (which never continues a turn); `None` without one.
    fn idle_only_stop(hooks: &serde_json::Value) -> Option<bool> {
        let stop = hooks["zooid-inbox"].get("Stop")?.as_array()?;
        Some(
            stop.len() == 1
                && stop[0]["command"]
                    .as_str()
                    .is_some_and(|command| command.ends_with(" inbox agy-idle")),
        )
    }

    #[test]
    fn a_fed_resident_reads_its_feeder_and_writes_events() {
        let f = fixture();
        let mut request = named(&f, "Fed agy.", "fed-test", true);
        request.provider = Provider::Agy;
        let launched = f.spawn.run(&request).unwrap();
        let script = f.script(0);
        let real = f.directory.path().display().to_string();
        let line = script
            .lines()
            .find(|line| line.contains(" feed fed-test "))
            .unwrap_or_else(|| panic!("no feeder: {script}"));
        // The agent is the unit's process, its input the feeder's: when
        // the agent ends the unit ends, however quiet the feeder is.
        assert!(
            line.starts_with(&format!(
                "exec {} --input-format stream-json --output-format stream-json ",
                f.spawn.launch.agy.display()
            )),
            "{line}"
        );
        // Its prompts come as stream-json on stdin: agy refuses `-p`
        // beside `--input-format stream-json` (exit 2).
        assert!(!line.split_whitespace().any(|word| word == "-p"), "{line}");
        assert!(
            line.contains(&format!(
                " < <(HOME={real} exec zooid feed fed-test --run {:x} --agent $$ 2>> ",
                launched.run
            )),
            "{line}"
        );
        assert!(
            line.ends_with(&format!(") > {}", launched.report.display())),
            "{line}"
        );
        // News reaches a fed resident between its turns, so a turn's end
        // forces no continuation: its only Stop hook is `agy-idle`, which
        // stamps idleness and answers nothing. Its context hooks stay.
        let hooks: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(agy_home_of(&f, "fed-test").join(".gemini/config/hooks.json"))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(idle_only_stop(&hooks), Some(true), "{hooks:#}");
        assert!(
            hooks["zooid-inbox"].get("PreInvocation").is_some(),
            "{hooks:#}"
        );
        assert!(
            hooks["zooid-context"].get("PreToolUse").is_some(),
            "{hooks:#}"
        );
        let mut request = f.request("Plain agy.");
        request.provider = Provider::Agy;
        let plain_run = f.spawn.run(&request).unwrap();
        let hooks: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(
                agy_home_of(&f, &plain_run.name).join(".gemini/config/hooks.json"),
            )
            .unwrap(),
        )
        .unwrap();
        // No kinds of zooid: one spawned without the old flag is fed alike.
        assert_eq!(idle_only_stop(&hooks), Some(true), "{hooks:#}");
        let plain = f.script(1);
        assert!(plain.contains(" feed "), "{plain}");
        assert!(
            plain.contains(&format!(
                "exec {} --input-format stream-json ",
                f.spawn.launch.agy.display()
            )),
            "{plain}"
        );
    }

    /// A news source that answers each read with the next list it holds,
    /// the last one again once they run out.
    #[derive(Default)]
    struct ScriptedNews {
        reads: Mutex<Vec<Vec<NewsItem>>>,
    }

    impl NewsSource for ScriptedNews {
        fn news(&self, _storage: &Storage, _persona: &str) -> Result<Vec<NewsItem>> {
            let mut reads = self.reads.lock().unwrap();
            Ok(if reads.len() > 1 {
                reads.remove(0)
            } else {
                reads.first().cloned().unwrap_or_default()
            })
        }
    }

    fn item(id: Id, text: &str, unread_message: bool) -> NewsItem {
        NewsItem {
            id,
            text: text.to_owned(),
            unread_message,
            at: None,
        }
    }

    /// The user events a feeder wrote, as their texts.
    fn fed_texts(bytes: &[u8]) -> Vec<String> {
        std::str::from_utf8(bytes)
            .unwrap()
            .lines()
            .map(|line| {
                let event: serde_json::Value = serde_json::from_str(line).unwrap();
                assert_eq!(event["event"], "user", "{line}");
                event["message"]["content"].as_str().unwrap().to_owned()
            })
            .collect()
    }

    fn feed_once(spawn: &Spawn, name: &str, run: Id, rounds: u64) -> (FeedEnd, Vec<String>) {
        let mut out = Vec::new();
        let end = spawn
            .feed(
                &FeedRequest {
                    name: name.to_owned(),
                    run,
                    interval: Duration::from_millis(1),
                    rounds: Some(rounds),
                    claimed: false,
                    provider: Provider::Agy,
                    context_percent: super::super::claude_feed::DEFAULT_CONTEXT_PERCENT,
                },
                &mut out,
            )
            .unwrap();
        (end, fed_texts(&out))
    }

    fn dated_item(id: Id, text: &str, unread_message: bool, at: Epoch) -> NewsItem {
        NewsItem {
            id,
            text: text.to_owned(),
            unread_message,
            at: Some(at),
        }
    }

    #[test]
    fn the_feeder_treats_pre_life_unread_messages_as_past_without_dropping_live_ones() {
        let f = fixture();
        let mut request = named(&f, "Fresh resident.", "backlog-first", true);
        request.provider = Provider::Agy;
        let launched = f.spawn.run(&request).unwrap();
        let (started, _, _) = f.spawn.run_started(launched.run).unwrap().unwrap();
        assert_eq!(
            f.spawn.unread_cutoff(launched.run, started).unwrap(),
            started
        );

        let ancient = dated_item(
            byte_id(101),
            "News: 30-day-old unread backlog",
            true,
            started - hifitime::Duration::from_seconds(30.0 * 86_400.0),
        );
        let at_start = dated_item(byte_id(102), "News: message right at start", true, started);
        let live = dated_item(
            byte_id(103),
            "News: live message after start",
            true,
            started + hifitime::Duration::from_seconds(10.0),
        );
        let undated = item(byte_id(104), "News: undated scripted message", true);

        let news = ScriptedNews::default();
        *news.reads.lock().unwrap() = vec![vec![
            ancient.clone(),
            at_start.clone(),
            live.clone(),
            undated.clone(),
        ]];
        let spawn = f.spawn.clone().with_news(Arc::new(news));
        let (end, texts) = feed_once(&spawn, "backlog-first", launched.run, 1);
        assert_eq!(end, FeedEnd::Rounds);
        assert_eq!(texts.len(), 2, "{texts:?}");
        assert!(
            !texts[1].contains("30-day-old unread backlog"),
            "{}",
            texts[1]
        );
        assert!(texts[1].contains("message right at start"), "{}", texts[1]);
        assert!(
            texts[1].contains("live message after start"),
            "{}",
            texts[1]
        );
        assert!(
            texts[1].contains("undated scripted message"),
            "{}",
            texts[1]
        );

        // A restarted feeder in the same run must not re-deliver the ancient backlog.
        let news = ScriptedNews::default();
        *news.reads.lock().unwrap() = vec![vec![ancient]];
        let spawn = f.spawn.clone().with_news(Arc::new(news));
        let (_, texts) = feed_once(&spawn, "backlog-first", launched.run, 1);
        assert_eq!(
            texts.len(),
            1,
            "ancient backlog must stay suppressed: {texts:?}"
        );
    }

    #[test]
    fn the_feeder_uses_previous_life_end_as_unread_cutoff_across_rollover() {
        let f = fixture();
        let mut req1 = named(&f, "Resident life.", "backlog-roll", true);
        req1.provider = Provider::Agy;
        let run1 = f.spawn.run(&req1).unwrap();
        let (start1, _, _) = f.spawn.run_started(run1.run).unwrap().unwrap();
        let end1 = start1 - hifitime::Duration::from_seconds(10.0);
        // Record Run 1's finished_at explicitly in the past relative to start2
        // so Run 2 starts after a known gap [end1, start2].
        let run1_id = ExclusiveId::force(run1.run);
        let end1_val = crate::clock::point(end1).unwrap();
        f.spawn
            .publish(entity! {
                &run1_id @
                metadata::finished_at: end1_val,
                attrs::archive_imported: 0u64,
            })
            .unwrap();
        *f.launcher.state.lock().unwrap() = "inactive".to_owned();

        let mut req2 = named(&f, "Resident life.", "backlog-roll", true);
        req2.provider = Provider::Agy;
        req2.zooid.previous_context = Some(run1.run);
        let run2 = f.spawn.run(&req2).unwrap();
        let (start2, _, _) = f.spawn.run_started(run2.run).unwrap().unwrap();
        assert!(end1 < start2, "end1={end1} start2={start2}");
        assert_eq!(f.spawn.unread_cutoff(run2.run, start2).unwrap(), end1);
        // Clock skew where previous_life finished_at is after started must clamp to started.
        let skewed_start = end1 - hifitime::Duration::from_seconds(2.0);
        assert_eq!(
            f.spawn.unread_cutoff(run2.run, skewed_start).unwrap(),
            skewed_start
        );

        let before_end1 = dated_item(
            byte_id(111),
            "News: left unacked in life 1",
            true,
            end1 - hifitime::Duration::from_seconds(30.0),
        );
        let in_gap = dated_item(
            byte_id(112),
            "News: arrived during rollover gap",
            true,
            end1 + hifitime::Duration::from_seconds(5.0),
        );
        assert!(in_gap.at.unwrap() < start2);
        let after_start2 = dated_item(
            byte_id(113),
            "News: arrived live in life 2",
            true,
            start2 + hifitime::Duration::from_seconds(5.0),
        );

        let news = ScriptedNews::default();
        *news.reads.lock().unwrap() = vec![vec![before_end1, in_gap, after_start2]];
        let spawn = f.spawn.clone().with_news(Arc::new(news));
        let (_, texts) = feed_once(&spawn, "backlog-roll", run2.run, 1);
        assert_eq!(texts.len(), 2, "{texts:?}");
        assert!(!texts[1].contains("left unacked in life 1"), "{}", texts[1]);
        assert!(
            texts[1].contains("arrived during rollover gap"),
            "{}",
            texts[1]
        );
        assert!(texts[1].contains("arrived live in life 2"), "{}", texts[1]);

        // Fallback when a fresh run of an existing persona has no previous_life
        // (e.g. re-declared after despawn / started by hand) or when
        // previous_life has no synced finished_at yet: cutoff falls back to the
        // persona's earliest recorded life start (start1), filtering pre-life
        // backlog while keeping live work.
        let run2_id = ExclusiveId::force(run2.run);
        let end2_val = crate::clock::point(start2 + hifitime::Duration::from_seconds(1.0)).unwrap();
        f.spawn
            .publish(entity! {
                &run2_id @
                metadata::finished_at: end2_val,
                attrs::archive_imported: 0u64,
            })
            .unwrap();
        *f.launcher.state.lock().unwrap() = "inactive".to_owned();
        let mut req3 = named(&f, "Resident life.", "backlog-roll", true);
        req3.provider = Provider::Agy;
        let run3 = f.spawn.run(&req3).unwrap();
        let (start3, _, _) = f.spawn.run_started(run3.run).unwrap().unwrap();
        assert_eq!(f.spawn.unread_cutoff(run3.run, start3).unwrap(), start1);
        // Even with an explicit previous_life link whose finished_at has not arrived yet:
        let run3_id = ExclusiveId::force(run3.run);
        let unsettled_prev = byte_id(119);
        f.spawn
            .publish(entity! { &run3_id @ attrs::previous_life: unsettled_prev })
            .unwrap();
        assert_eq!(f.spawn.unread_cutoff(run3.run, start3).unwrap(), start1);
    }

    #[test]
    fn the_feeder_gives_the_prompt_then_each_news_item_once() {
        let f = fixture();
        let mut request = named(&f, "Fed agy news.", "news-test", true);
        request.provider = Provider::Agy;
        let launched = f.spawn.run(&request).unwrap();
        // A message the PreInvocation hook has already shown.
        let shown = crate::message::Message::with_storage(f.storage.clone())
            .send(&crate::message::SendOptions {
                from: "agent-cc",
                to: "news-test",
                text: "shown by the hook",
            })
            .unwrap()
            .id;
        let answer = f.spawn.inbox(&InboxRequest {
            name: "news-test".to_owned(),
            run: launched.run,
            hook: InboxHook::Post,
            stop_hook_active: false,
            now: 1_000,
        });
        assert!(answer.output.is_some(), "{answer:?}");
        let (old, unread, new) = (byte_id(1), byte_id(2), byte_id(3));
        let news = ScriptedNews::default();
        *news.reads.lock().unwrap() = vec![
            vec![
                item(old, "News: an old Discord line", false),
                item(unread, "News: new message from cc", true),
                item(shown, "News: shown by the hook", true),
            ],
            vec![
                item(old, "News: an old Discord line", false),
                item(unread, "News: new message from cc", true),
                item(shown, "News: shown by the hook", true),
                item(new, "News: JP on Discord", false),
            ],
        ];
        let spawn = f.spawn.clone().with_news(Arc::new(news));
        let (end, texts) = feed_once(&spawn, "news-test", launched.run, 2);
        assert_eq!(end, FeedEnd::Rounds);
        assert_eq!(texts.len(), 3, "{texts:?}");
        assert_eq!(
            texts[0],
            std::fs::read_to_string(launched.report.with_extension("prompt")).unwrap()
        );
        // The unread message, not the context's past nor what the hook showed.
        assert!(texts[1].contains("new message from cc"), "{}", texts[1]);
        assert!(!texts[1].contains("old Discord line") && !texts[1].contains("shown by the hook"));
        assert!(
            texts[2].contains("JP on Discord") && !texts[2].contains("from cc"),
            "{}",
            texts[2]
        );
        // Fed again in the same run (a feeder restarted): nothing twice, and
        // nothing taken as the past again.
        let news = ScriptedNews::default();
        *news.reads.lock().unwrap() = vec![vec![
            item(new, "News: JP on Discord", false),
            item(byte_id(4), "News: a later line", false),
        ]];
        let spawn = f.spawn.clone().with_news(Arc::new(news));
        let (_, texts) = feed_once(&spawn, "news-test", launched.run, 1);
        assert_eq!(texts.len(), 2, "{texts:?}");
        assert!(texts[1].contains("a later line") && !texts[1].contains("JP on Discord"));
        // Nothing was acknowledged.
        assert!(f
            .spawn
            .unread("news-test")
            .unwrap()
            .entries
            .iter()
            .any(|m| m.id == shown));
    }

    /// A claimed feeder (the node delivers this zooid's news): it reads no
    /// news, takes its run's custody of the offer sidecar once the run is
    /// known, writes a prepared offer only once the Stop hook stamped the
    /// agent idle, and gives custody back when the context is over.
    #[test]
    fn a_claimed_feeder_hands_off_only_while_idle_and_ends_custody() {
        use super::super::handoff::{presented_text, Answer, Handoff, Offer, OfferState, Path};
        let f = fixture();
        let mut request = named(&f, "Fed agy, claimed.", "claimed-test", true);
        request.provider = Provider::Agy;
        let launched = f.spawn.run(&request).unwrap();
        let run = launched.run;
        let news = ScriptedNews::default();
        *news.reads.lock().unwrap() = vec![vec![item(byte_id(7), "News: old route", true)]];
        let spawn = f.spawn.clone().with_news(Arc::new(news));
        let claimed = |rounds| {
            let mut out = Vec::new();
            let end = spawn
                .feed(
                    &FeedRequest {
                        name: "claimed-test".to_owned(),
                        run,
                        interval: Duration::from_millis(1),
                        rounds: Some(rounds),
                        claimed: true,
                        provider: Provider::Agy,
                        context_percent: super::super::claude_feed::DEFAULT_CONTEXT_PERCENT,
                    },
                    &mut out,
                )
                .unwrap();
            (end, fed_texts(&out))
        };
        let handoff = Handoff::new(&f.spawn.launch.state_dir, "claimed-test");
        let (end, texts) = claimed(1);
        assert_eq!(end, FeedEnd::Rounds);
        assert_eq!(texts.len(), 1, "the prompt only, no news: {texts:?}");
        assert_eq!(handoff.custody().unwrap(), Some(run));
        let offer = Offer {
            delivery: byte_id(11),
            binding: byte_id(12),
            run,
            conversation: "c-now".to_owned(),
            from: 0,
            report: "News: JP on Discord.\n".to_owned(),
            state: OfferState::Prepared,
        };
        assert_eq!(handoff.deliver(offer.clone()).unwrap(), Answer::Pending);
        // Not idle yet: the PreInvocation hook may still present it.
        let (_, texts) = claimed(2);
        assert_eq!(texts.len(), 1, "{texts:?}");
        handoff.stopped(run, true).unwrap();
        let (_, texts) = claimed(2);
        assert_eq!(
            texts[1..],
            [presented_text(offer.delivery, &offer.report)],
            "once: {texts:?}"
        );
        assert_eq!(
            handoff.offer().unwrap().unwrap().state,
            OfferState::Handing(Path::Stdin)
        );
        // The context is over: custody ends with it.
        let home = agy_home_of(&f, "claimed-test");
        agy_transcript(
            &home,
            "c-now",
            &[agy_line(0, 0), agy_line(1, 450_000), agy_line(2, SUMMARY)],
            "",
        );
        let (end, _) = claimed(3);
        assert_eq!(end, FeedEnd::ContextOver);
        assert_eq!(handoff.custody().unwrap(), None);
    }

    /// One line of a fed agy's stream-json output.
    fn agy_init_event(conversation: &str) -> String {
        let event = serde_json::json!({
            "event": "init",
            "conversation_id": conversation,
            "init": { "model": "fixture" },
        });
        format!("{event}\n")
    }

    fn agy_result_event(conversation: &str) -> String {
        let event = serde_json::json!({
            "event": "result",
            "result": { "status": "SUCCESS", "conversation_id": conversation, "response": "done" },
        });
        format!("{event}\n")
    }

    fn append_text(path: &Path, text: &str) {
        use std::io::Write as _;
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap()
            .write_all(text.as_bytes())
            .unwrap();
    }

    /// A fed agy run of `name`, launched and not yet fed.
    fn observed_run(f: &Fixture, name: &str) -> Launched {
        let mut request = named(f, &format!("Fed agy {name}, observed."), name, true);
        request.provider = Provider::Agy;
        f.spawn.run(&request).unwrap()
    }

    /// A claimed feeder of `run` with an observer that records each call,
    /// the first `failing` of which fail.
    fn observed_feed(
        spawn: &Spawn,
        name: &str,
        run: Id,
        rounds: u64,
        stopped: bool,
        failing: usize,
    ) -> (FeedEnd, Vec<(Id, String)>) {
        let mut seen = Vec::new();
        let mut failing = failing;
        let stop = std::sync::atomic::AtomicBool::new(stopped);
        let end = spawn
            .feed_until_observed(
                &FeedRequest {
                    name: name.to_owned(),
                    run,
                    interval: Duration::from_millis(1),
                    rounds: Some(rounds),
                    claimed: true,
                    provider: Provider::Agy,
                    context_percent: super::super::claude_feed::DEFAULT_CONTEXT_PERCENT,
                },
                &mut Vec::new(),
                &stop,
                &mut |run, conversation: &str| {
                    seen.push((run, conversation.to_owned()));
                    if failing > 0 {
                        failing -= 1;
                        bail!("the node could not bind it yet");
                    }
                    Ok(())
                },
            )
            .unwrap();
        (end, seen)
    }

    /// A claimed feeder with an observer on its own thread, as a node runs
    /// it, until it is stopped.
    struct Feeding {
        stop: Arc<std::sync::atomic::AtomicBool>,
        seen: Arc<Mutex<Vec<(Id, String)>>>,
        thread: std::thread::JoinHandle<FeedEnd>,
    }

    impl Feeding {
        fn start(spawn: &Spawn, name: &str, run: Id) -> Self {
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let seen = Arc::new(Mutex::new(Vec::new()));
            let (spawn, name) = (spawn.clone(), name.to_owned());
            let (stopping, told) = (stop.clone(), seen.clone());
            let thread = std::thread::spawn(move || {
                spawn
                    .feed_until_observed(
                        &FeedRequest {
                            name,
                            run,
                            interval: Duration::from_millis(5),
                            rounds: None,
                            claimed: true,
                            provider: Provider::Agy,
                            context_percent: super::super::claude_feed::DEFAULT_CONTEXT_PERCENT,
                        },
                        &mut Vec::new(),
                        &stopping,
                        &mut |run, conversation: &str| {
                            told.lock().unwrap().push((run, conversation.to_owned()));
                            Ok(())
                        },
                    )
                    .unwrap()
            });
            Self { stop, seen, thread }
        }

        fn seen(&self) -> Vec<(Id, String)> {
            self.seen.lock().unwrap().clone()
        }

        fn end(self) -> (FeedEnd, Vec<(Id, String)>) {
            self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
            let end = self.thread.join().unwrap();
            let seen = self.seen.lock().unwrap().clone();
            (end, seen)
        }
    }

    fn wait_until(what: &str, done: impl Fn() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while !done() {
            assert!(std::time::Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Some sixty of a feeder's reads.
    fn some_reads() {
        std::thread::sleep(Duration::from_millis(300));
    }

    /// The node is told the run's conversation once, from the run's own
    /// agy, as soon as agy names it: before any turn's result, so the node
    /// can bind it and deliver during the first turn. A line still being
    /// written is read once it is whole; agy naming it again, or a result,
    /// tells nothing more.
    #[test]
    fn a_claimed_feeder_tells_the_node_its_runs_conversation_before_any_result() {
        use super::super::handoff::Handoff;
        let f = fixture();
        let launched = observed_run(&f, "observed-test");
        let run = launched.run;
        let handoff = Handoff::new(&f.spawn.launch.state_dir, "observed-test");
        let feeding = Feeding::start(&f.spawn, "observed-test", run);
        wait_until("the run takes custody", || {
            handoff.custody().unwrap() == Some(run)
        });
        let init = agy_init_event("c-first");
        let (head, tail) = init.split_at(25);
        append_text(&launched.report, head);
        some_reads();
        assert_eq!(feeding.seen(), [], "half a line names nothing");
        append_text(&launched.report, tail);
        wait_until("the node is told", || !feeding.seen().is_empty());
        assert_eq!(feeding.seen(), [(run, "c-first".to_owned())]);
        let report = std::fs::read_to_string(&launched.report).unwrap();
        assert!(!report.contains("\"result\""), "no turn ended: {report}");
        append_text(&launched.report, &agy_init_event("c-first"));
        append_text(&launched.report, &agy_result_event("c-first"));
        some_reads();
        let (end, seen) = feeding.end();
        assert_eq!(end, FeedEnd::Stopped);
        assert_eq!(seen, [(run, "c-first".to_owned())], "once");
        assert_eq!(handoff.custody().unwrap(), None);
    }

    /// A feeder whose run was finished (its custody fenced) and replaced
    /// tells nothing, whatever it reads afterwards: neither its own run's
    /// init completed late in the file it had open, nor the successor's
    /// init now at the report's path.
    #[test]
    fn an_old_feeder_waking_after_its_runs_replacement_tells_nothing() {
        use super::super::handoff::Handoff;
        let f = fixture();
        let launched = observed_run(&f, "replaced-test");
        let run = launched.run;
        let handoff = Handoff::new(&f.spawn.launch.state_dir, "replaced-test");
        let feeding = Feeding::start(&f.spawn, "replaced-test", run);
        wait_until("the run takes custody", || {
            handoff.custody().unwrap() == Some(run)
        });
        let init = agy_init_event("c-old");
        let (head, tail) = init.split_at(25);
        append_text(&launched.report, head);
        some_reads();
        let mut old = std::fs::OpenOptions::new()
            .append(true)
            .open(&launched.report)
            .unwrap();
        // Its parent finishes it, and the successor launches: the launch
        // removes the report, its agy writes a new one, and its feeder takes
        // custody.
        handoff.close(run).unwrap();
        std::fs::remove_file(&launched.report).unwrap();
        append_text(&launched.report, &agy_init_event("c-successor"));
        let successor = byte_id(99);
        handoff.open(successor, 0).unwrap();
        {
            use std::io::Write as _;
            old.write_all(tail.as_bytes()).unwrap();
        }
        some_reads();
        let (end, seen) = feeding.end();
        assert_eq!(end, FeedEnd::Stopped);
        assert_eq!(seen, [], "nothing of a fenced run");
        assert_eq!(handoff.custody().unwrap(), Some(successor));
    }

    /// The reader keeps the report it opened: once the path names another
    /// file, it reads nothing more, even while its run holds custody.
    #[test]
    fn a_report_replaced_under_its_reader_tells_nothing() {
        use super::super::handoff::Handoff;
        let f = fixture();
        let launched = observed_run(&f, "swapped-test");
        let run = launched.run;
        let handoff = Handoff::new(&f.spawn.launch.state_dir, "swapped-test");
        let feeding = Feeding::start(&f.spawn, "swapped-test", run);
        wait_until("the run takes custody", || {
            handoff.custody().unwrap() == Some(run)
        });
        append_text(&launched.report, "{\"event\":\"ini");
        some_reads();
        std::fs::remove_file(&launched.report).unwrap();
        append_text(&launched.report, &agy_init_event("c-swapped"));
        some_reads();
        let (end, seen) = feeding.end();
        assert_eq!(end, FeedEnd::Stopped);
        assert_eq!(seen, []);
    }

    /// Nothing is told for a run whose custody was fenced before its feeder
    /// read, for a feeder already stopped, or when a turn ended before agy
    /// named the conversation.
    #[test]
    fn a_fenced_stopped_or_unnamed_run_tells_nothing() {
        use super::super::handoff::Handoff;
        let f = fixture();
        let fenced = observed_run(&f, "fenced-test");
        append_text(&fenced.report, &agy_init_event("c-fenced"));
        Handoff::new(&f.spawn.launch.state_dir, "fenced-test")
            .close(fenced.run)
            .unwrap();
        let (end, seen) = observed_feed(&f.spawn, "fenced-test", fenced.run, 3, false, 0);
        assert_eq!(end, FeedEnd::Rounds);
        assert_eq!(seen, [], "a fenced run takes no custody and tells nothing");

        let stopped = observed_run(&f, "stopped-test");
        append_text(&stopped.report, &agy_init_event("c-stopped"));
        let (end, seen) = observed_feed(&f.spawn, "stopped-test", stopped.run, 3, true, 0);
        assert_eq!(end, FeedEnd::Stopped);
        assert_eq!(seen, []);

        let unnamed = observed_run(&f, "unnamed-test");
        append_text(&unnamed.report, &agy_result_event("c-late"));
        append_text(&unnamed.report, &agy_init_event("c-late"));
        let (end, seen) = observed_feed(&f.spawn, "unnamed-test", unnamed.run, 3, false, 0);
        assert_eq!(end, FeedEnd::Rounds);
        assert_eq!(seen, [], "no init before the first result: left unbound");
    }

    /// A run that continues a conversation is bound only to that one: an
    /// init naming another tells nothing.
    #[test]
    fn a_resumed_run_tells_only_the_conversation_it_continues() {
        let f = fixture();
        let launched = observed_run(&f, "resumed-test");
        let run = launched.run;
        let mut fragment = Fragment::empty();
        let locator = fragment.put::<blobencodings::UTF8String, _>("session/c-expected".to_owned());
        fragment += entity! { ExclusiveId::force_ref(&run) @
            crate::schemas::blockdag::source_projection::source_locator: locator,
        };
        f.spawn.publish(fragment).unwrap();
        append_text(&launched.report, &agy_init_event("c-other"));
        let (_, seen) = observed_feed(&f.spawn, "resumed-test", run, 3, false, 0);
        assert_eq!(seen, [], "another conversation's id binds nothing");
        std::fs::remove_file(&launched.report).unwrap();
        append_text(&launched.report, &agy_init_event("c-expected"));
        let (_, seen) = observed_feed(&f.spawn, "resumed-test", run, 3, false, 0);
        assert_eq!(seen, [(run, "c-expected".to_owned())]);
    }

    /// A bind that failed is told again on the next read, and once it
    /// held, never again.
    #[test]
    fn a_failed_bind_is_told_again_until_it_holds() {
        let f = fixture();
        let launched = observed_run(&f, "retried-test");
        append_text(&launched.report, &agy_init_event("c-retried"));
        let (_, seen) = observed_feed(&f.spawn, "retried-test", launched.run, 6, false, 2);
        assert_eq!(seen, vec![(launched.run, "c-retried".to_owned()); 3]);
    }

    /// A feeder without an observer (`zooid feed` under a unit, and
    /// [`Spawn::feed_until`]) feeds as it did, whatever its report says.
    #[test]
    fn a_feeder_without_an_observer_feeds_as_before() {
        use super::super::handoff::Handoff;
        let f = fixture();
        let launched = observed_run(&f, "unobserved-test");
        append_text(&launched.report, &agy_init_event("c-unobserved"));
        let request = FeedRequest {
            name: "unobserved-test".to_owned(),
            run: launched.run,
            interval: Duration::from_millis(1),
            rounds: Some(2),
            claimed: true,
            provider: Provider::Agy,
            context_percent: super::super::claude_feed::DEFAULT_CONTEXT_PERCENT,
        };
        let mut out = Vec::new();
        assert_eq!(f.spawn.feed(&request, &mut out).unwrap(), FeedEnd::Rounds);
        assert_eq!(fed_texts(&out).len(), 1, "the prompt only");
        let mut out = Vec::new();
        let stop = std::sync::atomic::AtomicBool::new(false);
        assert_eq!(
            f.spawn.feed_until(&request, &mut out, &stop).unwrap(),
            FeedEnd::Rounds
        );
        assert_eq!(fed_texts(&out).len(), 1, "the prompt only");
        assert_eq!(
            Handoff::new(&f.spawn.launch.state_dir, "unobserved-test")
                .custody()
                .unwrap(),
            Some(launched.run)
        );
    }

    /// A news source that records whether each read was given a store
    /// held open across reads.
    #[derive(Default)]
    struct OwnerNews {
        held: Mutex<Vec<bool>>,
    }

    impl NewsSource for OwnerNews {
        fn news(&self, storage: &Storage, _persona: &str) -> Result<Vec<NewsItem>> {
            self.held
                .lock()
                .unwrap()
                .push(format!("{storage:?}").contains("shared: true"));
            Ok(Vec::new())
        }
    }

    /// A feeder lasts a context and reads every few seconds: on a live pile an
    /// open costs seconds and takes the pile's lock, so it keeps one store
    /// open for its context, as a long-lived MCP server does.
    #[test]
    fn the_feeder_keeps_one_store_for_its_life() {
        let f = fixture();
        let mut request = named(&f, "Fed agy, held.", "held-test", true);
        request.provider = Provider::Agy;
        let launched = f.spawn.run(&request).unwrap();
        let news = Arc::new(OwnerNews::default());
        let spawn = f.spawn.clone().with_news(news.clone());
        let (end, _) = feed_once(&spawn, "held-test", launched.run, 3);
        assert_eq!(end, FeedEnd::Rounds);
        assert_eq!(*news.held.lock().unwrap(), [true, true, true]);
    }

    #[test]
    fn the_feeder_ends_at_the_life_limit_and_when_the_agent_is_gone() {
        let f = fixture();
        let mut request = named(&f, "Fed agy life.", "life-test", true);
        request.provider = Provider::Agy;
        let launched = f.spawn.run(&request).unwrap();
        let news = ScriptedNews::default();
        *news.reads.lock().unwrap() = vec![vec![item(byte_id(9), "News: a message", true)]];
        let spawn = f.spawn.clone().with_news(Arc::new(news));
        // An older conversation of the zooid was summarised long ago: not
        // this context.
        let home = agy_home_of(&f, "life-test");
        let old = agy_transcript(
            &home,
            "c-old",
            &[agy_line(0, 0), agy_line(1, 450_000), agy_line(2, SUMMARY)],
            "",
        );
        let file = std::fs::File::options().write(true).open(&old).unwrap();
        file.set_modified(std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000))
            .unwrap();
        let (end, texts) = feed_once(&spawn, "life-test", launched.run, 1);
        assert_eq!(end, FeedEnd::Rounds);
        assert_eq!(texts.len(), 2, "{texts:?}");
        // This context's conversation grows past the old limit (388,170):
        // nothing ends.
        agy_transcript(&home, "c-now", &[agy_line(0, 0), agy_line(1, 450_000)], "");
        let (end, _) = feed_once(&spawn, "life-test", launched.run, 1);
        assert_eq!(end, FeedEnd::Rounds);
        // agy summarises it: the input closes.
        agy_transcript(
            &home,
            "c-now",
            &[agy_line(0, 0), agy_line(1, 450_000), agy_line(2, SUMMARY)],
            "",
        );
        let (end, texts) = feed_once(&spawn, "life-test", launched.run, 5);
        assert_eq!(end, FeedEnd::ContextOver);
        // The prompt, and nothing after it: no closing turn, no news.
        assert_eq!(texts.len(), 1, "{texts:?}");

        // The agent is gone: the first write fails.
        struct Closed;
        impl std::io::Write for Closed {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let end = spawn
            .feed(
                &FeedRequest {
                    name: "life-test".to_owned(),
                    run: launched.run,
                    interval: Duration::from_millis(1),
                    rounds: None,
                    claimed: false,
                    provider: Provider::Agy,
                    context_percent: super::super::claude_feed::DEFAULT_CONTEXT_PERCENT,
                },
                &mut Closed,
            )
            .unwrap();
        assert_eq!(end, FeedEnd::AgentGone);
    }

    /// CC's loop case (5 Dec 2026): a run that continued a conversation
    /// whose transcript already held a CHECKPOINT and an occupancy fall
    /// before the run's launch byte. Its feeder and settlement judge only its
    /// own part, so the context is not over at once, and is once agy
    /// summarises it again.
    #[test]
    fn a_summary_before_the_resume_does_not_end_the_continued_context() {
        let f = fixture();
        let mut request = named(&f, "Fed agy continued.", "loop-test", true);
        request.provider = Provider::Agy;
        let launched = f.spawn.run(&request).unwrap();
        let _ = std::fs::remove_file(&launched.report);
        let home = agy_home_of(&f, "loop-test");
        let earlier = [
            agy_line(0, 0),
            agy_line(1, 400_000),
            agy_line(2, SUMMARY),
            agy_line(3, 30_000),
        ];
        let path = agy_transcript(&home, "c-1", &earlier, "");
        let start = std::fs::metadata(&path).unwrap().len();
        // The run names c-1 and its launch byte, as a resumed launch records.
        let mut fragment = Fragment::empty();
        let locator = fragment.put::<blobencodings::UTF8String, _>("session/c-1".to_owned());
        fragment += entity! { ExclusiveId::force_ref(&launched.run) @
            crate::schemas::blockdag::source_projection::source_locator: locator,
            attrs::archive_start: start,
        };
        f.spawn.publish(fragment).unwrap();
        append(&path, &agy_line(4, 40_000));
        append(&path, &agy_line(5, 41_000));
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(std::time::SystemTime::now() + Duration::from_secs(1))
            .unwrap();
        // Read whole, the conversation is over; its own part is not.
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(super::super::agy::context_fill(text.lines())
            .unwrap()
            .over());
        let (end, texts) = feed_once(&f.spawn, "loop-test", launched.run, 2);
        assert_eq!(end, FeedEnd::Rounds, "{texts:?}");
        // A summary inside its own part ends it.
        append(&path, &agy_line(6, SUMMARY));
        let (end, _) = feed_once(&f.spawn, "loop-test", launched.run, 2);
        assert_eq!(end, FeedEnd::ContextOver);
        // Settled with no summary in its part, nothing is recorded as over.
        agy_transcript(&home, "c-1", &earlier, "");
        append(&path, &agy_line(4, 40_000));
        set_unit(&f, "inactive");
        settle_as(&f, &launched, clean()).unwrap();
        let run = newest_run(&f.spawn, &launched);
        assert_eq!(run.archive_start, [start]);
        assert!(
            !run.compacted && !run.context_full && !run.limit_ended,
            "{run:?}"
        );
        assert_eq!(run.first_call_input_tokens, [40_000]);
    }

    /// A fake agy for a fed resident whose input has closed, as agy 1.5.x was
    /// in run e790ebeb (1 to 3 Dec 2026): it ignores the end of its input
    /// and writes empty error steps to its report until it is stopped.
    fn spinning_agent(report: &Path) -> Reaped {
        Reaped(
            std::process::Command::new("/bin/bash")
                .arg("-c")
                .arg(
                    "exec 0<&-; while :; do echo '{\"event\":\"step_update\",\"step_update\":\
                 {\"state\":\"DONE\",\"step_type\":\"error_message\"}}' >> \"$0\"; \
                 sleep 0.01; done",
                )
                .arg(report)
                .spawn()
                .unwrap(),
        )
    }

    /// A child killed and reaped when it goes out of scope, so a failed
    /// assertion leaves no fake agent spinning.
    struct Reaped(std::process::Child);

    impl Drop for Reaped {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// What agy 1.5.x writes when it is stopped (SIGTERM) after its context
    /// hook has ended a turn: the hook's stale error, interrupted, exit 1
    /// (run e790ebeb's last report line, 2 Dec 2026).
    fn interrupted(error: &str) -> String {
        serde_json::json!({"event": "result", "result": {
            "conversation_id": "c-1", "status": "ERROR", "response": "Waiting for a test.",
            "error": error, "num_turns": 1, "finished_reason": "interrupted",
            "usage": {"input_tokens": 0, "output_tokens": 0, "thinking_tokens": 0,
                      "cache_read_tokens": 0, "total_tokens": 0}}})
        .to_string()
            + "\n"
    }

    fn watch(name: &str, run: Id, agent: u32, grace: Duration) -> AgentWatch {
        AgentWatch {
            name: name.to_owned(),
            run,
            agent,
            grace,
            poll: Duration::from_millis(10),
        }
    }

    /// Stop `agent`, a fed agy whose input its feeder closed at the
    /// context limit and which did not exit, as `outlive_input` and systemd
    /// do: the run is tagged before the stop, agy writes the hook's stale
    /// error as interrupted and exits 1 (run e790ebeb's last report line,
    /// 2 Dec 2026), and settlement runs.
    fn stop_and_settle(f: &Fixture, name: &str, launched: &Launched, agent: Reaped) -> RunView {
        let (spawn, run, owned) = (f.spawn.clone(), launched.run, name.to_owned());
        *f.launcher.before_stop.lock().unwrap() = Some(Box::new(move |_unit: &str| {
            let view = spawn.show(&owned).unwrap();
            let run = view.runs.iter().find(|context| context.id == run).unwrap();
            assert!(run.stopped_unexited, "the stop came before the tag");
        }));
        set_unit(f, "active");
        let ended = f
            .spawn
            .outlive_input(&watch(
                name,
                launched.run,
                agent.0.id(),
                Duration::from_millis(300),
            ))
            .unwrap();
        assert_eq!(ended, AgentEnd::Stopped);
        assert_eq!(
            *f.launcher.stopped.lock().unwrap(),
            [format!("spawn-{name}")]
        );
        drop(agent);
        let mut report = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(&launched.report)
            .unwrap();
        std::io::Write::write_all(
            &mut report,
            interrupted("zooid context limit: this context ends here").as_bytes(),
        )
        .unwrap();
        set_unit(f, "deactivating");
        settle_as(f, launched, Exit::from_systemd("exited", "1", "exit-code")).unwrap();
        newest_run(&f.spawn, launched)
    }

    /// Runs 8118a74c and e90ba275 (3 Dec 2026): the hook ended the turn at
    /// the limit, but a background task of agy's was still running, so agy
    /// did not exit when its feeder closed its input, and the feeder had the
    /// unit stopped. The context still ended at its limit, so this is a clean
    /// end and the next context starts; the record says the agent was
    /// stopped, and never that the interrupted result was the hook's end.
    #[test]
    fn a_fed_agent_stopped_after_its_input_closed_at_its_limit_goes_on() {
        let f = fixture();
        let first = agy_at_limit_without_result(&f, "spin-test");
        // Past its limit: the feeder closes the agent's input.
        let (end, _) = feed_once(&f.spawn, "spin-test", first.run, 5);
        assert_eq!(end, FeedEnd::ContextOver);
        let run = stop_and_settle(&f, "spin-test", &first, spinning_agent(&first.report));
        assert!(run.stopped_unexited);
        assert!(
            !run.limit_ended,
            "the stale hook error is not the hook's end"
        );
        assert!(run.compacted);
        assert!(ended_clean(&run, false), "{}", describe_end(&run));
        let end = describe_end(&run);
        assert!(end.contains("did not exit after its input closed"), "{end}");
        assert!(end.contains("its context ended (a clean end)"), "{end}");
        // Not run e790ebeb's mislabel: the stop's interrupted result is not
        // the hook's end.
        assert!(!end.contains("context-limit hook"), "{end}");
        assert_eq!(f.launcher.waiters.lock().unwrap().len(), 1);
        set_unit(&f, "inactive");
        let NextContext::Started(second) = next(&f, "spin-test", first.run).unwrap() else {
            panic!("no next context started");
        };
        assert_eq!(newest_run(&f.spawn, &second).previous_context, [first.run]);
    }

    /// What the end says follows what the run's transcript shows: run
    /// e90ba275's hook ended the turn at 10:01:28Z while its background task
    /// task-146 was still running, so agy did not exit until it was stopped.
    #[test]
    fn a_stopped_end_says_what_its_transcript_shows() {
        let f = fixture();
        let mut request = named(&f, "Resident evidence going on.", "evidence-test", true);
        request.provider = Provider::Agy;
        let first = f.spawn.run(&request).unwrap();
        let _ = std::fs::remove_file(&first.report);
        let path = agy_transcript(
            &agy_home_of(&f, "evidence-test"),
            "c-1",
            &[
                agy_line(0, 0),
                agy_line(1, 50_000),
                r#"{"step_index":2,"source":"MODEL","type":"GENERIC","status":"RUNNING","content":"Tool is running as a background task with task id: c-1/task-2\nTask Description: wait"}"#.to_owned(),
                agy_line(3, 400_000),
                agy_line(4, SUMMARY),
                r#"{"step_index":5,"source":"SYSTEM_SDK","type":"ERROR_MESSAGE","status":"DONE","error":"zooid context limit: agy summarised this conversation"}"#.to_owned(),
            ],
            "",
        );
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(std::time::SystemTime::now() + Duration::from_secs(1))
            .unwrap();
        let run = stop_and_settle(&f, "evidence-test", &first, spinning_agent(&first.report));
        assert!(run.hook_ended_turn && run.task_unfinished);
        assert!(!run.limit_ended);
        assert!(ended_clean(&run, false));
        let end = describe_end(&run);
        assert!(
            end.contains("its context-limit hook ended its turn, but its agent did not exit")
                && end.contains("(a background task it started had not reported back)"),
            "{end}"
        );
    }

    #[test]
    fn a_stopped_context_is_quick_by_its_own_time_not_the_stops() {
        let quick = QUICK_CONTEXT.as_secs_f64();
        let grace = INPUT_CLOSED_GRACE.as_secs_f64();
        assert!(quick_context(quick - 1.0, false));
        assert!(!quick_context(quick + 1.0, false));
        // A stopped context waited the grace before its stop.
        assert!(quick_context(quick + grace - 1.0, true));
        assert!(!quick_context(quick + grace + 1.0, true));
    }

    /// A stopped agent whose recorded context is below its limit did not end
    /// at its limit: never a clean end, and no next context starts.
    #[test]
    fn a_fed_agent_stopped_below_its_limit_is_not_relaunched() {
        let f = fixture();
        let mut request = named(&f, "Resident below going on.", "below-test", true);
        request.provider = Provider::Agy;
        let first = f.spawn.run(&request).unwrap();
        let _ = std::fs::remove_file(&first.report);
        let path = agy_transcript(
            &agy_home_of(&f, "below-test"),
            "c-1",
            &[agy_line(0, 0), agy_line(1, 50_000), agy_line(2, 100_000)],
            "",
        );
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(std::time::SystemTime::now() + Duration::from_secs(1))
            .unwrap();
        let run = stop_and_settle(&f, "below-test", &first, spinning_agent(&first.report));
        assert!(run.stopped_unexited);
        assert!(!run.compacted && !run.context_full);
        assert!(!ended_clean(&run, false), "{}", describe_end(&run));
        let end = describe_end(&run);
        assert!(end.contains("did not exit after its input closed"), "{end}");
        assert!(!end.contains("(a clean end)"), "{end}");
        assert!(f.launcher.waiters.lock().unwrap().is_empty());
        let told = f.told("below-test");
        assert!(
            told.contains("Its next context does not start by itself")
                && told.contains("did not exit after its input closed"),
            "{told}"
        );
        set_unit(&f, "inactive");
        assert!(next(&f, "below-test", first.run).is_err());
    }

    #[test]
    fn a_fed_agent_that_exits_after_its_input_closed_is_left_alone() {
        let f = fixture();
        let first = agy_at_limit_without_result(&f, "exits-test");
        let agent = Reaped(
            std::process::Command::new("/bin/bash")
                .args(["-c", "sleep 0.1"])
                .spawn()
                .unwrap(),
        );
        // Exited and not reaped (a zombie) counts as exited.
        let ended = f
            .spawn
            .outlive_input(&watch(
                "exits-test",
                first.run,
                agent.0.id(),
                Duration::from_secs(30),
            ))
            .unwrap();
        assert_eq!(ended, AgentEnd::Exited);
        drop(agent);
        assert!(f.launcher.stopped.lock().unwrap().is_empty());
        let view = f.spawn.show("exits-test").unwrap();
        assert!(!view.runs.iter().any(|run| run.stopped_unexited));
    }

    /// The tag's write can fail: an interrupted result alone is still not
    /// read as the hook's end.
    #[test]
    fn an_interrupted_result_with_the_hooks_stale_error_is_not_a_limit_end() {
        let f = fixture();
        let first = agy_at_limit_without_result(&f, "stale-test");
        std::fs::write(
            &first.report,
            interrupted("zooid context limit: this context ends here"),
        )
        .unwrap();
        set_unit(&f, "deactivating");
        settle_as(&f, &first, Exit::from_systemd("exited", "1", "exit-code")).unwrap();
        let run = newest_run(&f.spawn, &first);
        assert!(!run.limit_ended);
        assert!(!ended_clean(&run, false), "{}", describe_end(&run));
        assert!(f.launcher.waiters.lock().unwrap().is_empty());
    }

    /// The shared-key case: two personas on one host sign with one key.
    /// One message to a group holding both, fed to the resident, is still
    /// news to the other in Orient (no receipt was written) and unread for
    /// both (nothing was acknowledged).
    #[test]
    fn feeding_one_persona_never_consumes_anothers_news_under_one_key() {
        let f = fixture();
        let mut request = named(&f, "Fed agy shared.", "shared-test", true);
        request.provider = Provider::Agy;
        let launched = f.spawn.run(&request).unwrap();
        let relations = Relations::with_storage(f.storage.clone());
        relations.group_create("both-test").unwrap();
        relations.group_add("both-test", "shared-test").unwrap();
        relations.group_add("both-test", "agent-cc").unwrap();
        add_person(&f, "sender-test");
        crate::message::Message::with_storage(f.storage.clone())
            .send(&crate::message::SendOptions {
                from: "sender-test",
                to: "both-test",
                text: "for both of you",
            })
            .unwrap();
        // The real source: Orient's attention set, no receipts.
        let (_, texts) = feed_once(&f.spawn, "shared-test", launched.run, 1);
        assert_eq!(texts.len(), 2, "{texts:?}");
        assert!(texts[1].contains("for both of you"), "{}", texts[1]);
        let mut text = String::new();
        let mut collect = |part: Part| {
            if let Part::Text { text: part } = part {
                text.push_str(&part);
            }
            Ok(())
        };
        crate::orient::Orient::with_storage(f.storage.clone())
            .poll("agent-cc", true, &mut Out::new(&mut collect))
            .unwrap();
        assert!(text.contains("for both of you"), "{text}");
        for persona in ["agent-cc", "shared-test"] {
            assert!(
                f.spawn
                    .unread(persona)
                    .unwrap()
                    .entries
                    .iter()
                    .any(|m| matches!(
                        &m.body,
                        crate::message::MessageText::Text(body) if body == "for both of you"
                    )),
                "{persona}"
            );
        }
    }

    #[test]
    fn a_residents_killed_life_whose_conversation_cannot_be_told_blocks_the_next() {
        let f = fixture();
        let mut request = named(&f, "Resident agy, killed.", "killed-test", true);
        request.provider = Provider::Agy;
        let first = f.spawn.run(&request).unwrap();
        let home = agy_home_of(&f, "killed-test");
        // Killed before its result, with two conversations changed during
        // it: which one it lived cannot be told, so nothing is archived.
        agy_transcript(&home, "c-a", &[agy_line(0, 0), agy_line(1, 60_000)], "");
        agy_transcript(&home, "c-b", &[agy_line(0, 0), agy_line(1, 70_000)], "");
        set_unit(&f, "inactive");
        let _ = settle_as(&f, &first, killed());
        let run = &f.spawn.show("killed-test").unwrap().runs[0];
        assert!(run.source_locator.is_empty());
        assert!(run.archive_imported.is_empty());
        let started = f.launcher.started.lock().unwrap().len();
        let error = f.spawn.run(&request).unwrap_err();
        assert!(
            format!("{error:#}").contains("not in the archive yet"),
            "{error:#}"
        );
        assert_eq!(f.launcher.started.lock().unwrap().len(), started);

        // Killed with nothing in its home: a context that is affirmatively
        // empty, and the next one starts.
        let f = fixture();
        let mut request = named(&f, "Resident agy, empty.", "empty-test", true);
        request.provider = Provider::Agy;
        let first = f.spawn.run(&request).unwrap();
        set_unit(&f, "inactive");
        settle_as(&f, &first, killed()).unwrap();
        let run = &f.spawn.show("empty-test").unwrap().runs[0];
        assert_eq!(run.archive_imported, [0]);
        f.spawn.run(&request).unwrap();
    }

    fn write_agy_conversation_db(home: &Path, conversation: &str, extra_sql: &str) {
        let db = super::super::agy::conversation_db(home, conversation).unwrap();
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        let sql = format!(
            "PRAGMA journal_mode=WAL;\
             CREATE TABLE trajectory_meta (trajectory_id text, cascade_id text, trajectory_type integer, source integer, PRIMARY KEY (trajectory_id));\
             CREATE TABLE steps (idx integer PRIMARY KEY);\
             CREATE TABLE gen_metadata (idx integer PRIMARY KEY);\
             CREATE TABLE executor_metadata (idx integer PRIMARY KEY);\
             CREATE TABLE parent_references (idx integer PRIMARY KEY);\
             CREATE TABLE trajectory_metadata_blob (id text DEFAULT 'main' PRIMARY KEY, data blob);\
             CREATE TABLE battle_mode_infos (idx integer PRIMARY KEY);\
             INSERT INTO trajectory_meta VALUES ('traj-1', '{conversation}', 4, 17);\
             INSERT INTO trajectory_metadata_blob VALUES ('main', zeroblob(16));\
             {extra_sql}"
        );
        let status = std::process::Command::new("sqlite3")
            .args(["-batch", "-bail"])
            .arg(&db)
            .arg(&sql)
            .status()
            .expect("sqlite3 must be installed for agy settlement tests");
        assert!(status.success(), "sqlite3 fixture setup failed");
    }

    #[test]
    fn agy_init_only_empty_run_settles_with_positive_db_evidence_and_keeps_report() {
        let conv = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
        let init_report = format!(
            "{{\"event\":\"init\",\"conversation_id\":\"{conv}\",\"init\":{{\"cwd\":\"/work/project\",\"tools\":[]}}}}\n"
        );
        let lost = Exit::from_systemd("", "", super::parent::LOST_RESULT);

        // Fresh settlement with positive empty DB evidence accepts and keeps report.
        let f = fixture();
        let mut request = named(&f, "Resident agy, init-only lost.", "init-empty-test", true);
        request.provider = Provider::Agy;
        let first = f.spawn.run(&request).unwrap();
        let home = agy_home_of(&f, "init-empty-test");
        std::fs::write(&first.report, &init_report).unwrap();
        write_agy_conversation_db(&home, conv, "");
        set_unit(&f, "inactive");
        let settled = settle_as(&f, &first, lost.clone()).unwrap();
        assert!(settled.report.is_some());
        let run = &f.spawn.show("init-empty-test").unwrap().runs[0];
        assert_eq!(run.archive_imported, [0]);
        assert!(run.source_locator.is_empty());
        assert_eq!(run.report.len(), 1);
        assert_eq!(run.report_text.as_deref(), Some(init_report.as_str()));
        assert!(!super::super::agy::transcript(&home, conv).unwrap().exists());
        f.spawn.run(&request).unwrap();

        // Retry path for a previously failed lost run: first settlement ran
        // without verifiable DB evidence (or on an older binary), recorded the
        // init report and a failed archive outcome, and blocked the next
        // context; re-settling once the empty DB is verified records
        // archive_imported=0, preserves the report, does not duplicate the
        // spawner message, and unblocks the next context.
        let f = fixture();
        let mut request = named(
            &f,
            "Resident agy, retry init-only.",
            "init-retry-test",
            true,
        );
        request.provider = Provider::Agy;
        let first = f.spawn.run(&request).unwrap();
        let home = agy_home_of(&f, "init-retry-test");
        std::fs::write(&first.report, &init_report).unwrap();
        set_unit(&f, "inactive");
        let first_settle = settle_as(&f, &first, lost.clone()).unwrap();
        assert!(!first_settle.already_ended);
        assert!(!first_settle.already_messaged);
        let run = &f.spawn.show("init-retry-test").unwrap().runs[0];
        assert!(run.archive_imported.is_empty());
        assert_eq!(run.report_text.as_deref(), Some(init_report.as_str()));
        let blocked = f.spawn.run(&request).unwrap_err();
        assert!(
            format!("{blocked:#}").contains("not in the archive yet"),
            "{blocked:#}"
        );

        write_agy_conversation_db(&home, conv, "");
        let retry = settle_as(&f, &first, lost).unwrap();
        assert!(retry.already_ended);
        assert!(retry.already_messaged);
        assert_eq!(retry.message, first_settle.message);
        let run = &f.spawn.show("init-retry-test").unwrap().runs[0];
        assert_eq!(run.archive_imported, [0]);
        assert!(run.source_locator.is_empty());
        assert_eq!(run.report_text.as_deref(), Some(init_report.as_str()));
        f.spawn.run(&request).unwrap();
    }

    #[test]
    fn agy_init_only_refuses_any_missing_real_transcript_or_missing_db_evidence() {
        let conv = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
        let init_report = format!(
            "{{\"event\":\"init\",\"conversation_id\":\"{conv}\",\"init\":{{\"cwd\":\"/work/project\"}}}}\n"
        );
        let lost = Exit::from_systemd("", "", super::parent::LOST_RESULT);

        // 1. DB records a step (missing real transcript).
        let f = fixture();
        let mut request = named(&f, "Resident agy, step in db.", "init-step-test", true);
        request.provider = Provider::Agy;
        let first = f.spawn.run(&request).unwrap();
        let home = agy_home_of(&f, "init-step-test");
        std::fs::write(&first.report, &init_report).unwrap();
        write_agy_conversation_db(&home, conv, "INSERT INTO steps VALUES (0);");
        set_unit(&f, "inactive");
        settle_as(&f, &first, lost.clone()).unwrap();
        let run = &f.spawn.show("init-step-test").unwrap().runs[0];
        assert!(run.archive_imported.is_empty(), "{:?}", run.archive_outcome);
        assert!(f.spawn.run(&request).is_err());

        // 2. DB records gen_metadata even with 0 steps.
        let f = fixture();
        let mut request = named(&f, "Resident agy, gen in db.", "init-gen-test", true);
        request.provider = Provider::Agy;
        let first = f.spawn.run(&request).unwrap();
        let home = agy_home_of(&f, "init-gen-test");
        std::fs::write(&first.report, &init_report).unwrap();
        write_agy_conversation_db(&home, conv, "INSERT INTO gen_metadata VALUES (0);");
        set_unit(&f, "inactive");
        settle_as(&f, &first, lost.clone()).unwrap();
        let run = &f.spawn.show("init-gen-test").unwrap().runs[0];
        assert!(run.archive_imported.is_empty(), "{:?}", run.archive_outcome);
        assert!(f.spawn.run(&request).is_err());

        // 3. Report has a second event (step_update) even when DB is empty.
        let f = fixture();
        let mut request = named(&f, "Resident agy, step event.", "init-extra-test", true);
        request.provider = Provider::Agy;
        let first = f.spawn.run(&request).unwrap();
        let home = agy_home_of(&f, "init-extra-test");
        let two_lines = format!(
            "{init_report}{{\"event\":\"step_update\",\"step_update\":{{\"conversation_id\":\"{conv}\",\"step_index\":0}}}}\n"
        );
        std::fs::write(&first.report, &two_lines).unwrap();
        write_agy_conversation_db(&home, conv, "");
        set_unit(&f, "inactive");
        settle_as(&f, &first, lost.clone()).unwrap();
        let run = &f.spawn.show("init-extra-test").unwrap().runs[0];
        assert!(run.archive_imported.is_empty(), "{:?}", run.archive_outcome);
        assert!(f.spawn.run(&request).is_err());

        // 4. Brain directory has .system_generated artifacts even when DB is empty.
        let f = fixture();
        let mut request = named(&f, "Resident agy, sysgen dir.", "init-sysgen-test", true);
        request.provider = Provider::Agy;
        let first = f.spawn.run(&request).unwrap();
        let home = agy_home_of(&f, "init-sysgen-test");
        std::fs::write(&first.report, &init_report).unwrap();
        write_agy_conversation_db(&home, conv, "");
        std::fs::create_dir_all(
            home.join(".gemini/antigravity-cli/brain")
                .join(conv)
                .join(".system_generated/logs"),
        )
        .unwrap();
        set_unit(&f, "inactive");
        settle_as(&f, &first, lost).unwrap();
        let run = &f.spawn.show("init-sysgen-test").unwrap().runs[0];
        assert!(run.archive_imported.is_empty(), "{:?}", run.archive_outcome);
        assert!(f.spawn.run(&request).is_err());
    }

    /// A writer that takes `whole` writes, then `partial` bytes of the
    /// next, then refuses everything. With `flushes` set, it takes every
    /// write and fails each flush after the first `flushes`.
    struct Breaking {
        bytes: Vec<u8>,
        whole: usize,
        partial: usize,
        flushes: Option<usize>,
    }

    impl std::io::Write for Breaking {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if self.whole > 0 || self.flushes.is_some() {
                self.whole = self.whole.saturating_sub(1);
                self.bytes.extend_from_slice(buf);
                return Ok(buf.len());
            }
            if self.partial > 0 {
                let n = self.partial.min(buf.len());
                self.partial = 0;
                self.bytes.extend_from_slice(&buf[..n]);
                return Ok(n);
            }
            Err(std::io::ErrorKind::BrokenPipe.into())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            match &mut self.flushes {
                Some(0) => Err(std::io::ErrorKind::BrokenPipe.into()),
                Some(left) => {
                    *left -= 1;
                    Ok(())
                }
                None => Ok(()),
            }
        }
    }

    fn feed_into(spawn: &Spawn, name: &str, run: Id, out: &mut dyn std::io::Write) -> FeedEnd {
        spawn
            .feed(
                &FeedRequest {
                    name: name.to_owned(),
                    run,
                    interval: Duration::from_millis(1),
                    rounds: Some(1),
                    claimed: false,
                    provider: Provider::Agy,
                    context_percent: super::super::claude_feed::DEFAULT_CONTEXT_PERCENT,
                },
                out,
            )
            .unwrap()
    }

    #[test]
    fn news_the_feeder_could_not_send_stays_undelivered() {
        let f = fixture();
        let mut request = named(&f, "Fed agy, broken pipe.", "pipe-test", true);
        request.provider = Provider::Agy;
        let launched = f.spawn.run(&request).unwrap();
        let news = ScriptedNews::default();
        *news.reads.lock().unwrap() = vec![vec![item(byte_id(5), "News: a message", true)]];
        let spawn = f.spawn.clone().with_news(Arc::new(news));
        // The prompt goes, the news does not, not a byte of it.
        let mut out = Breaking {
            bytes: Vec::new(),
            whole: 1,
            partial: 0,
            flushes: None,
        };
        assert_eq!(
            feed_into(&spawn, "pipe-test", launched.run, &mut out),
            FeedEnd::AgentGone
        );
        assert_eq!(fed_texts(&out.bytes).len(), 1);
        // So it is still undelivered: fed again, it goes.
        let (_, texts) = feed_once(&spawn, "pipe-test", launched.run, 1);
        assert_eq!(texts.len(), 2, "{texts:?}");
        assert!(texts[1].contains("a message"));

        // A delivery cut inside the event is no event: half a line never
        // reaches the agent as news, so its items stay undelivered, for the
        // hook and for a feeder fed again.
        let news = ScriptedNews::default();
        *news.reads.lock().unwrap() = vec![vec![item(byte_id(6), "News: cut short", true)]];
        let spawn = f.spawn.clone().with_news(Arc::new(news));
        let mut out = Breaking {
            bytes: Vec::new(),
            whole: 1,
            partial: 10,
            flushes: None,
        };
        assert_eq!(
            feed_into(&spawn, "pipe-test", launched.run, &mut out),
            FeedEnd::AgentGone
        );
        let (_, texts) = feed_once(&spawn, "pipe-test", launched.run, 1);
        assert_eq!(texts.len(), 2, "{texts:?}");
        assert!(texts[1].contains("cut short"), "{}", texts[1]);

        // Written whole, with a flush that failed after it: whether it was
        // read is in doubt, so nothing counts as shown. A second showing is
        // cheap, a lost one is not.
        let news = ScriptedNews::default();
        *news.reads.lock().unwrap() = vec![vec![item(byte_id(7), "News: unflushed", true)]];
        let spawn = f.spawn.clone().with_news(Arc::new(news));
        let mut out = Breaking {
            bytes: Vec::new(),
            whole: 0,
            partial: 0,
            flushes: Some(1),
        };
        assert_eq!(
            feed_into(&spawn, "pipe-test", launched.run, &mut out),
            FeedEnd::AgentGone
        );
        let texts = fed_texts(&out.bytes);
        assert_eq!(texts.len(), 2, "{texts:?}");
        assert!(texts[1].contains("unflushed"), "{}", texts[1]);
        let (_, texts) = feed_once(&spawn, "pipe-test", launched.run, 1);
        assert_eq!(texts.len(), 2, "{texts:?}");
        assert!(texts[1].contains("unflushed"), "{}", texts[1]);
    }

    #[test]
    fn claimed_stdin_withdraws_only_on_proven_zero_byte_broken_pipe() {
        use super::super::handoff::{Answer, Handoff, Offer, OfferState, Path as Ingress};
        use std::io::ErrorKind;

        enum Case {
            #[cfg(unix)]
            RealOsEpipe,
            HostedFenceBrokenPipe,
            InterruptedThenZeroByteEpipe,
            PartialThenOsEpipe,
            PartialThenHostedFence,
            InterruptedThenPartialThenEpipe,
            FlushBrokenPipe,
            WriteZeroAtStart,
            WouldBlockAtStart,
            OtherErrorAtStart,
        }

        let cases = [
            #[cfg(unix)]
            ("real-os-epipe", Case::RealOsEpipe, true),
            (
                "hosted-fence-broken-pipe",
                Case::HostedFenceBrokenPipe,
                true,
            ),
            (
                "eintr-then-zero-byte-epipe",
                Case::InterruptedThenZeroByteEpipe,
                true,
            ),
            ("partial-then-os-epipe", Case::PartialThenOsEpipe, false),
            (
                "partial-then-hosted-fence",
                Case::PartialThenHostedFence,
                false,
            ),
            (
                "eintr-then-partial-then-epipe",
                Case::InterruptedThenPartialThenEpipe,
                false,
            ),
            ("flush-broken-pipe", Case::FlushBrokenPipe, false),
            ("write-zero-at-start", Case::WriteZeroAtStart, false),
            ("would-block-at-start", Case::WouldBlockAtStart, false),
            ("other-error-at-start", Case::OtherErrorAtStart, false),
        ];

        struct ScriptedSink {
            prompt_done: bool,
            steps: std::collections::VecDeque<std::io::Result<usize>>,
            flush_err: Option<std::io::Error>,
            bytes: Vec<u8>,
        }

        impl std::io::Write for ScriptedSink {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                if !self.prompt_done {
                    self.bytes.extend_from_slice(buf);
                    return Ok(buf.len());
                }
                match self.steps.pop_front() {
                    Some(Ok(n)) => {
                        let take = n.min(buf.len());
                        self.bytes.extend_from_slice(&buf[..take]);
                        Ok(take)
                    }
                    Some(Err(err)) => Err(err),
                    None => {
                        self.bytes.extend_from_slice(buf);
                        Ok(buf.len())
                    }
                }
            }

            fn flush(&mut self) -> std::io::Result<()> {
                if !self.prompt_done {
                    self.prompt_done = true;
                    return Ok(());
                }
                match self.flush_err.take() {
                    Some(err) => Err(err),
                    None => Ok(()),
                }
            }
        }

        #[cfg(unix)]
        struct RealPipeAfterPrompt {
            prompt_done: bool,
            read_end: Option<std::fs::File>,
            write_end: std::fs::File,
        }

        #[cfg(unix)]
        impl RealPipeAfterPrompt {
            fn new() -> Self {
                use std::os::fd::FromRawFd as _;
                let mut fds = [0i32; 2];
                assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
                let read_end = unsafe { std::fs::File::from_raw_fd(fds[0]) };
                let write_end = unsafe { std::fs::File::from_raw_fd(fds[1]) };
                Self {
                    prompt_done: false,
                    read_end: Some(read_end),
                    write_end,
                }
            }
        }

        #[cfg(unix)]
        impl std::io::Write for RealPipeAfterPrompt {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                if !self.prompt_done {
                    return self.write_end.write(buf);
                }
                self.write_end.write(buf)
            }

            fn flush(&mut self) -> std::io::Result<()> {
                if !self.prompt_done {
                    self.prompt_done = true;
                    // Close the reader after the prompt so the next write hits real OS EPIPE.
                    drop(self.read_end.take());
                }
                self.write_end.flush()
            }
        }

        let os_epipe = || {
            #[cfg(unix)]
            {
                std::io::Error::from_raw_os_error(libc::EPIPE)
            }
            #[cfg(not(unix))]
            {
                std::io::Error::new(ErrorKind::BrokenPipe, "broken pipe")
            }
        };
        let hosted_fence = || std::io::Error::new(ErrorKind::BrokenPipe, "hosted input fenced");

        for (label, case, expect_withdrawn) in cases {
            let f = fixture();
            let name = format!("stdin-closed-{label}");
            let mut request = named(&f, "Fed agy claimed closed stdin.", &name, true);
            request.provider = Provider::Agy;
            let launched = f.spawn.run(&request).unwrap();
            let handoff = Handoff::new(&f.spawn.launch.state_dir, &name);
            let offer = Offer {
                delivery: *ufoid(),
                binding: *ufoid(),
                run: launched.run,
                conversation: format!("c-{label}"),
                from: 0,
                report: format!("News: delivery for {label}"),
                state: OfferState::Prepared,
            };
            assert_eq!(handoff.deliver(offer.clone()).unwrap(), Answer::Pending);
            handoff.stopped(launched.run, true).unwrap();

            let feed_req = FeedRequest {
                name: name.clone(),
                run: launched.run,
                interval: Duration::from_millis(1),
                rounds: Some(2),
                claimed: true,
                provider: Provider::Agy,
                context_percent: super::super::claude_feed::DEFAULT_CONTEXT_PERCENT,
            };

            let end = match case {
                #[cfg(unix)]
                Case::RealOsEpipe => {
                    let mut out = RealPipeAfterPrompt::new();
                    f.spawn.feed(&feed_req, &mut out).unwrap()
                }
                Case::HostedFenceBrokenPipe => {
                    let mut out = ScriptedSink {
                        prompt_done: false,
                        steps: [Err(hosted_fence())].into(),
                        flush_err: None,
                        bytes: Vec::new(),
                    };
                    f.spawn.feed(&feed_req, &mut out).unwrap()
                }
                Case::InterruptedThenZeroByteEpipe => {
                    let mut out = ScriptedSink {
                        prompt_done: false,
                        steps: [
                            Err(std::io::Error::new(ErrorKind::Interrupted, "eintr")),
                            Err(os_epipe()),
                        ]
                        .into(),
                        flush_err: None,
                        bytes: Vec::new(),
                    };
                    f.spawn.feed(&feed_req, &mut out).unwrap()
                }
                Case::PartialThenOsEpipe => {
                    let mut out = ScriptedSink {
                        prompt_done: false,
                        steps: [Ok(1), Err(os_epipe())].into(),
                        flush_err: None,
                        bytes: Vec::new(),
                    };
                    f.spawn.feed(&feed_req, &mut out).unwrap()
                }
                Case::PartialThenHostedFence => {
                    let mut out = ScriptedSink {
                        prompt_done: false,
                        steps: [Ok(1), Err(hosted_fence())].into(),
                        flush_err: None,
                        bytes: Vec::new(),
                    };
                    f.spawn.feed(&feed_req, &mut out).unwrap()
                }
                Case::InterruptedThenPartialThenEpipe => {
                    let mut out = ScriptedSink {
                        prompt_done: false,
                        steps: [
                            Err(std::io::Error::new(ErrorKind::Interrupted, "eintr")),
                            Ok(2),
                            Err(os_epipe()),
                        ]
                        .into(),
                        flush_err: None,
                        bytes: Vec::new(),
                    };
                    f.spawn.feed(&feed_req, &mut out).unwrap()
                }
                Case::FlushBrokenPipe => {
                    let mut out = ScriptedSink {
                        prompt_done: false,
                        steps: std::collections::VecDeque::new(),
                        flush_err: Some(os_epipe()),
                        bytes: Vec::new(),
                    };
                    f.spawn.feed(&feed_req, &mut out).unwrap()
                }
                Case::WriteZeroAtStart => {
                    let mut out = ScriptedSink {
                        prompt_done: false,
                        steps: [Ok(0)].into(),
                        flush_err: None,
                        bytes: Vec::new(),
                    };
                    f.spawn.feed(&feed_req, &mut out).unwrap()
                }
                Case::WouldBlockAtStart => {
                    let mut out = ScriptedSink {
                        prompt_done: false,
                        steps: [Err(std::io::Error::new(ErrorKind::WouldBlock, "eagain"))].into(),
                        flush_err: None,
                        bytes: Vec::new(),
                    };
                    f.spawn.feed(&feed_req, &mut out).unwrap()
                }
                Case::OtherErrorAtStart => {
                    let mut out = ScriptedSink {
                        prompt_done: false,
                        steps: [Err(std::io::Error::new(ErrorKind::Other, "other"))].into(),
                        flush_err: None,
                        bytes: Vec::new(),
                    };
                    f.spawn.feed(&feed_req, &mut out).unwrap()
                }
            };

            assert_eq!(end, FeedEnd::AgentGone, "{label}");
            assert_eq!(handoff.custody().unwrap(), None, "{label}: fenced");
            let state = handoff.offer().unwrap().unwrap().state;
            let verdict = handoff
                .lookup(offer.binding, offer.delivery, true, |_| Ok(String::new()))
                .unwrap();
            if expect_withdrawn {
                assert_eq!(state, OfferState::Withdrawn, "{label}");
                assert_eq!(verdict, Answer::NotSubmitted, "{label}");
                // Successor binding can now deliver immediately without holding.
                let next_run = *ufoid();
                handoff.open(next_run, 0).unwrap();
                let next = Offer {
                    delivery: *ufoid(),
                    binding: *ufoid(),
                    run: next_run,
                    conversation: format!("c-next-{label}"),
                    from: 0,
                    report: "News: successor delivery".into(),
                    state: OfferState::Prepared,
                };
                assert_eq!(handoff.deliver(next).unwrap(), Answer::Pending, "{label}");
            } else {
                assert_eq!(state, OfferState::Handing(Ingress::Stdin), "{label}");
                assert_eq!(verdict, Answer::Held, "{label}");
            }
        }
    }

    #[test]
    fn claimed_claude_stdin_withdraws_only_on_proven_zero_byte_broken_pipe() {
        use super::super::handoff::{Answer, Handoff, Offer, OfferState, Path as Ingress};
        use std::io::ErrorKind;

        struct Sink {
            prompt_done: bool,
            steps: std::collections::VecDeque<std::io::Result<usize>>,
            flush_err: Option<std::io::Error>,
        }
        impl std::io::Write for Sink {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                if !self.prompt_done {
                    return Ok(buf.len());
                }
                match self.steps.pop_front() {
                    Some(Ok(n)) => Ok(n.min(buf.len())),
                    Some(Err(err)) => Err(err),
                    None => Ok(buf.len()),
                }
            }
            fn flush(&mut self) -> std::io::Result<()> {
                if !self.prompt_done {
                    self.prompt_done = true;
                    return Ok(());
                }
                match self.flush_err.take() {
                    Some(err) => Err(err),
                    None => Ok(()),
                }
            }
        }

        let os_epipe = || {
            #[cfg(unix)]
            {
                std::io::Error::from_raw_os_error(libc::EPIPE)
            }
            #[cfg(not(unix))]
            {
                std::io::Error::new(ErrorKind::BrokenPipe, "broken pipe")
            }
        };
        let hosted_fence = || std::io::Error::new(ErrorKind::BrokenPipe, "hosted input fenced");

        let cases: [(&str, bool, Sink, bool); 4] = [
            (
                "idle-os-epipe",
                true,
                Sink {
                    prompt_done: false,
                    steps: [Err(os_epipe())].into(),
                    flush_err: None,
                },
                true,
            ),
            (
                "steer-hosted-fence",
                false,
                Sink {
                    prompt_done: false,
                    steps: [Err(hosted_fence())].into(),
                    flush_err: None,
                },
                true,
            ),
            (
                "steer-partial-epipe",
                false,
                Sink {
                    prompt_done: false,
                    steps: [Ok(3), Err(os_epipe())].into(),
                    flush_err: None,
                },
                false,
            ),
            (
                "idle-flush-epipe",
                true,
                Sink {
                    prompt_done: false,
                    steps: std::collections::VecDeque::new(),
                    flush_err: Some(os_epipe()),
                },
                false,
            ),
        ];

        for (label, idle_report, mut sink, expect_withdrawn) in cases {
            let f = fixture();
            let name = format!("claude-stdin-{label}");
            let mut request = named(&f, "Fed claude claimed closed stdin.", &name, true);
            request.provider = Provider::Claude;
            let launched = f.spawn.run(&request).unwrap();
            let session = claude_session_for(launched.run);
            let mut report_lines = format!(
                "{}\n",
                serde_json::json!({"type": "system", "subtype": "init", "session_id": session})
            );
            if idle_report {
                report_lines.push_str(&format!(
                    "{}\n",
                    serde_json::json!({"type": "result", "subtype": "success", "is_error": false, "session_id": session})
                ));
            }
            std::fs::write(&launched.report, report_lines).unwrap();

            let handoff = Handoff::new(&f.spawn.launch.state_dir, &name);
            let offer = Offer {
                delivery: *ufoid(),
                binding: *ufoid(),
                run: launched.run,
                conversation: session,
                from: 0,
                report: format!("News: claude {label}"),
                state: OfferState::Prepared,
            };
            assert_eq!(handoff.deliver(offer.clone()).unwrap(), Answer::Pending);

            let feed_req = FeedRequest {
                name: name.clone(),
                run: launched.run,
                interval: Duration::from_millis(1),
                rounds: Some(2),
                claimed: true,
                provider: Provider::Claude,
                context_percent: super::super::claude_feed::DEFAULT_CONTEXT_PERCENT,
            };
            let end = f.spawn.feed(&feed_req, &mut sink).unwrap();
            assert_eq!(end, FeedEnd::AgentGone, "{label}");
            assert_eq!(handoff.custody().unwrap(), None, "{label}: fenced");
            let state = handoff.offer().unwrap().unwrap().state;
            let verdict = handoff
                .lookup(offer.binding, offer.delivery, true, |_| Ok(String::new()))
                .unwrap();
            if expect_withdrawn {
                assert_eq!(state, OfferState::Withdrawn, "{label}");
                assert_eq!(verdict, Answer::NotSubmitted, "{label}");
            } else {
                assert_eq!(state, OfferState::Handing(Ingress::Stdin), "{label}");
                assert_eq!(verdict, Answer::Held, "{label}");
            }
        }
    }

    #[test]
    fn a_line_written_after_the_launch_is_news_at_the_first_read() {
        let f = fixture();
        let mut request = named(&f, "Fed agy, timed.", "timed-test", true);
        request.provider = Provider::Agy;
        let launched = f.spawn.run(&request).unwrap();
        let now = crate::clock::now().unwrap();
        let timed = |id: u8, text: &str, at: Epoch| NewsItem {
            id: byte_id(id),
            text: text.to_owned(),
            unread_message: false,
            at: Some(at),
        };
        let news = ScriptedNews::default();
        *news.reads.lock().unwrap() = vec![vec![
            timed(
                7,
                "News: yesterday's line",
                now - hifitime::Duration::from_seconds(86_400.0),
            ),
            timed(
                8,
                "News: a line since the launch",
                now + hifitime::Duration::from_seconds(1.0),
            ),
            item(byte_id(9), "News: a goal, no time", false),
        ]];
        let spawn = f.spawn.clone().with_news(Arc::new(news));
        let (_, texts) = feed_once(&spawn, "timed-test", launched.run, 1);
        assert_eq!(texts.len(), 2, "{texts:?}");
        assert!(texts[1].contains("a line since the launch"), "{}", texts[1]);
        assert!(!texts[1].contains("yesterday") && !texts[1].contains("a goal"));
    }

    #[test]
    fn the_feeder_finds_its_run_once_the_launch_has_published_it() {
        let f = fixture();
        let mut request = named(&f, "Fed agy, early.", "early-test", true);
        request.provider = Provider::Agy;
        let launched = f.spawn.run(&request).unwrap();
        // A run the feeder is started for before its record is published.
        let (fragment, run) = super::super::run_fragment(&RunFacts {
            spawn: launched.spawn,
            started_at: crate::clock::point_now().unwrap(),
            persona: launched.persona,
            spawner: launched.persona,
            unit: launched.unit.clone(),
            workdir: "/tmp".to_owned(),
            effort: "high".to_owned(),
            prompt: "p".to_owned(),
            wake: None,
            provider: "agy".to_owned(),
            provider_reason: "test".to_owned(),
            account: None,
            model: None,
            model_unset: None,
            untinted: None,
            resumes: None,
            cover: None,
            resident: true,
            previous_context: None,
        });
        let home = agy_home_of(&f, "early-test");
        let transcript = agy_transcript(
            &home,
            "c-past",
            &[agy_line(0, 0), agy_line(1, 450_000), agy_line(2, SUMMARY)],
            "",
        );
        // This context's conversation, changed after the run started. Written
        // within a millisecond of the start, its own mtime would not say so:
        // the file system stamps from a coarser clock than the one the start
        // was read from, and on sky it read 1.4 ms before a start taken ahead
        // of the write. So the change is dated a second later.
        std::fs::File::options()
            .write(true)
            .open(&transcript)
            .unwrap()
            .set_modified(std::time::SystemTime::now() + Duration::from_secs(1))
            .unwrap();
        // The record lands while the feeder already runs.
        let publisher = f.spawn.clone();
        let landing = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            publisher.publish(fragment).unwrap();
        });
        let mut out = Vec::new();
        let end = f
            .spawn
            .clone()
            .with_news(Arc::new(ScriptedNews::default()))
            .feed(
                &FeedRequest {
                    name: "early-test".to_owned(),
                    run,
                    interval: Duration::from_millis(20),
                    rounds: Some(500),
                    claimed: false,
                    provider: Provider::Agy,
                    context_percent: super::super::claude_feed::DEFAULT_CONTEXT_PERCENT,
                },
                &mut out,
            )
            .unwrap();
        landing.join().unwrap();
        let texts = fed_texts(&out);
        assert_eq!(end, FeedEnd::ContextOver, "{texts:?}");
    }

    /// The unit script itself, run: an agent that answers its first input
    /// and exits, fed by a feeder that never writes again. The script ends
    /// with the agent, so the unit ends and settlement can run.
    #[test]
    fn a_fed_unit_ends_when_its_agent_does_however_quiet_the_news() {
        use std::os::unix::fs::PermissionsExt as _;
        let f = fixture();
        let bin = f.directory.path().join("bin");
        let agent = bin.join("quick-agy");
        // As the real agy 1.5.17: a prompt on the command line beside
        // stream-json input is refused with exit 2.
        std::fs::write(
            &agent,
            "#!/bin/bash\nprev=; fed=; p=\nfor a in \"$@\"; do\n  [ \"$prev\" = --input-format ] && [ \"$a\" = stream-json ] && fed=1\n  [ \"$a\" = -p ] && p=1\n  prev=$a\ndone\nif [ -n \"$fed\" ] && [ -n \"$p\" ]; then\n  echo '--input-format stream-json reads prompts from stdin, so a prompt given on the command line would be ignored' >&2\n  exit 2\nfi\nread -r first\necho '{\"conversation_id\":\"c-e2e\",\"status\":\"SUCCESS\",\"response\":\"answered\",\"usage\":{}}'\n",
        )
        .unwrap();
        let feeder = bin.join("quiet-zooid");
        std::fs::write(
            &feeder,
            "#!/bin/bash\n[ \"$1\" = feed ] || exit 9\necho '{\"event\":\"user\",\"message\":{\"content\":\"the prompt\"}}'\nexec sleep 30\n",
        )
        .unwrap();
        for path in [&agent, &feeder] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let spawn = f.relaunch(|launch| {
            launch.agy = agent.clone();
            launch.spawn = feeder.display().to_string();
        });
        let mut request = named(&f, "Fed agy, quick.", "quick-test", true);
        request.provider = Provider::Agy;
        let launched = spawn.run(&request).unwrap();
        let script = f.launcher.started.lock().unwrap()[0].script.clone();
        let mut child = std::process::Command::new("/bin/bash")
            .arg(&script)
            .current_dir(f.directory.path().join("lane"))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if std::time::Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("the unit script outlived its agent by 10 s");
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        assert!(status.success(), "{status}");
        let report = std::fs::read_to_string(&launched.report).unwrap();
        assert!(report.contains("answered"), "{report}");
    }

    /// The claude session a launch chose for its run, read from the unit
    /// script's `--session-id` (shell words are quoted only when they need it).
    fn claude_session_in_script(f: &Fixture, launched: &Launched) -> Option<String> {
        let script = std::fs::read_to_string(f.spawn.launch.file(&launched.name, "sh")).unwrap();
        let mut words = script.split_whitespace();
        words.find(|word| *word == "--session-id")?;
        words.next().map(|word| word.trim_matches('\'').to_owned())
    }

    /// A claude transcript of one user line and one reply in `session`.
    fn claude_transcript(f: &Fixture, session: &str, reply: &str) {
        let project = f.directory.path().join("claude-projects/-lane");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(
            project.join(format!("{session}.jsonl")),
            format!(
                "{}\n{}\n",
                format_args!(
                    r#"{{"type":"user","sessionId":"{session}","uuid":"u1","parentUuid":null,"timestamp":"2026-11-26T00:00:00.000Z","message":{{"role":"user","content":"x"}}}}"#
                ),
                format_args!(
                    r#"{{"type":"assistant","sessionId":"{session}","uuid":"a1","parentUuid":"u1","timestamp":"2026-11-26T00:00:01.000Z","message":{{"role":"assistant","model":"claude-opus-5-5","content":[{{"type":"text","text":"{reply}"}}],"usage":{{"input_tokens":2}}}}}}"#
                ),
            ),
        )
        .unwrap();
    }

    /// A claude run killed before its result wrote no session id anywhere
    /// but its transcript. Spawn chose the session at launch, so the turns
    /// it lived are archived, and the gate to the next context opens only on
    /// what was imported; a killed run with no transcript under a chosen
    /// session is affirmatively empty.
    #[test]
    fn a_claude_run_killed_before_its_result_archives_the_turns_it_wrote() {
        let f = fixture();
        let launched = f.spawn.run(&f.request("Claude killed mid-life.")).unwrap();
        let session =
            claude_session_in_script(&f, &launched).expect("the launch names claude's session");
        let run = &f.spawn.show(&launched.name).unwrap().runs[0];
        assert_eq!(run.source_locator, [format!("session/{session}")]);
        claude_transcript(&f, &session, "a turn before the kill");
        set_unit(&f, "inactive");
        let _ = settle_as(&f, &launched, killed());
        let run = &f.spawn.show(&launched.name).unwrap().runs[0];
        assert!(
            run.archive_imported.first().is_some_and(|bytes| *bytes > 0),
            "{:?} {:?}",
            run.archive_imported,
            run.archive_outcome
        );
        let thread = archive_thread(&f, &format!("session/{session}"));
        assert!(thread.contains("a turn before the kill"), "{thread}");

        // Killed before claude wrote anything: nothing to wait for.
        let empty = f.spawn.run(&f.request("Claude killed at once.")).unwrap();
        let session = claude_session_in_script(&f, &empty).unwrap();
        set_unit(&f, "inactive");
        let _ = settle_as(&f, &empty, killed());
        let run = &f.spawn.show(&empty.name).unwrap().runs[0];
        assert_eq!(run.archive_imported, [0], "{:?}", run.archive_outcome);
        assert!(
            run.archive_outcome
                .iter()
                .any(|outcome| outcome.contains(&session)),
            "{:?}",
            run.archive_outcome
        );
    }

    /// The report of a fed Claude start (session 18cb98ae, 12 Dec 2026),
    /// which died before its first turn: the two SessionStart hook
    /// events, as its stream-json stdout held them.
    fn hook_only_report(session: &str) -> String {
        format!(
            "{}\n{}\n",
            format_args!(
                r#"{{"type":"system","subtype":"hook_started","hook_id":"h1","hook_name":"SessionStart:startup","hook_event":"SessionStart","uuid":"e1","session_id":"{session}","written_at":"2026-12-12T13:42:10Z"}}"#
            ),
            format_args!(
                r#"{{"type":"system","subtype":"hook_response","hook_id":"h1","hook_name":"SessionStart:startup","hook_event":"SessionStart","output":"","stdout":"","stderr":"","exit_code":0,"outcome":"success","uuid":"e2","session_id":"{session}","written_at":"2026-12-12T13:42:21Z"}}"#
            ),
        )
    }

    /// A fed Claude start (session 18cb98ae, 12 Dec 2026) died before
    /// its first turn: its report held only hook events, and claude wrote no
    /// transcript. System events are no reply, so the context is
    /// affirmatively empty and the next one may start, instead of waiting
    /// for a transcript that never existed.
    #[test]
    fn a_claude_report_of_only_hook_events_is_no_reply_and_an_empty_context() {
        let f = fixture();
        let launched = f.spawn.run(&f.request("Claude, hooks only.")).unwrap();
        let session = claude_session_in_script(&f, &launched).unwrap();
        std::fs::write(&launched.report, hook_only_report(&session)).unwrap();
        let _ = f.settle(&launched.name, &launched);
        let run = f.spawn.show(&launched.name).unwrap().runs[0].clone();
        assert_eq!(run.report_text, None);
        assert_eq!(run.archive_imported, [0], "{:?}", run.archive_outcome);
        assert!(run.settle_failure.is_empty(), "{:?}", run.settle_failure);
        let person = f.persona(&launched.name).unwrap().person;
        assert_eq!(f.spawn.previous_context_archived(person).unwrap(), Ok(()));
    }

    /// 18cb98ae itself was settled before that: its hook lines are stored as
    /// its report. Settling it again judges the stored text the same way,
    /// so the run is recorded empty and the next context may start.
    #[test]
    fn a_stored_claude_report_of_only_hook_events_is_empty_when_settled_again() {
        let f = fixture();
        let launched = f.spawn.run(&f.request("Claude, hooks stored.")).unwrap();
        let session = claude_session_in_script(&f, &launched).unwrap();
        // The end an earlier settlement recorded, with the hook lines as the
        // run's report.
        let (fragment, _) = super::super::settlement_fragment(
            launched.run,
            crate::clock::point_now().unwrap(),
            &Exit::from_systemd("exited", "0", "success"),
            Some(&hook_only_report(&session)),
            None,
            &super::super::Reported::default(),
        );
        f.spawn.publish(fragment).unwrap();
        let _ = f.settle(&launched.name, &launched);
        let run = f.spawn.show(&launched.name).unwrap().runs[0].clone();
        assert!(run.report_text.is_some());
        assert_eq!(run.archive_imported, [0], "{:?}", run.archive_outcome);
        assert!(run.settle_failure.is_empty(), "{:?}", run.settle_failure);
        let person = f.persona(&launched.name).unwrap().person;
        assert_eq!(f.spawn.previous_context_archived(person).unwrap(), Ok(()));
    }

    /// A run that recorded no session (one launched before spawn chose
    /// claude's) may still have lived turns: no search of claude's
    /// projects says otherwise, so it is not recorded as empty.
    #[test]
    fn a_claude_run_without_a_session_is_not_recorded_as_empty() {
        let f = fixture();
        let launched = f.spawn.run(&f.request("Claude, no session.")).unwrap();
        let mut view = f.spawn.show(&launched.name).unwrap().runs[0].clone();
        view.source_locator.clear();
        assert!(matches!(
            f.spawn
                .run_transcript(&launched.name, "claude", &view, Some(&[])),
            Located::Refused(_)
        ));
    }

    /// A reply proves a context was not empty, whatever a search for its
    /// transcript finds now: with claude's projects missing, or read and
    /// holding no project, settlement records no zero archive and says so
    /// as a failure, so a resident's next context waits instead of opening.
    #[test]
    fn a_claude_reply_whose_transcript_is_missing_is_not_archived_as_empty() {
        let f = fixture();
        for (brief, tree) in [
            ("Claude replied, no projects.", false),
            ("Claude replied, empty projects.", true),
        ] {
            if tree {
                std::fs::create_dir_all(f.directory.path().join("claude-projects/-lane")).unwrap();
            }
            let launched = f.spawn.run(&f.request(brief)).unwrap();
            let session = claude_session_in_script(&f, &launched).unwrap();
            std::fs::write(
                &launched.report,
                format!(
                    r#"{{"type":"result","subtype":"success","is_error":false,"result":"the reply\n","session_id":"{session}"}}"#
                ),
            )
            .unwrap();
            let _ = f.settle(&launched.name, &launched);
            let run = f.spawn.show(&launched.name).unwrap().runs[0].clone();
            assert_eq!(run.report_text.as_deref(), Some("the reply\n"));
            assert!(
                run.archive_imported.is_empty(),
                "{brief}: {:?} {:?}",
                run.archive_imported,
                run.archive_outcome
            );
            assert!(
                run.settle_failure
                    .iter()
                    .any(|failure| failure.contains(&session) && failure.contains("missing")),
                "{brief}: {:?}",
                run.settle_failure
            );
            let told = f.told(&launched.name);
            assert!(!told.contains("was archived ("), "{told}");
            assert!(told.contains("missing"), "{told}");
        }
    }

    /// Bytes an earlier settlement bound are a conversation that was there:
    /// a replay that no longer finds the transcript refuses, and never adds
    /// a zero beside the import it recorded.
    #[test]
    fn a_replay_never_records_a_bound_transcript_as_empty() {
        let f = fixture();
        let launched = f.spawn.run(&f.request("Claude, bound then gone.")).unwrap();
        let session = claude_session_in_script(&f, &launched).unwrap();
        // No reply: only the bound end says the context was not empty.
        std::fs::write(&launched.report, "").unwrap();
        claude_transcript(&f, &session, "a turn that was bound");
        f.settle(&launched.name, &launched).unwrap();
        let run = f.spawn.show(&launched.name).unwrap().runs[0].clone();
        assert!(run.report.is_empty());
        let imported = run.archive_imported.clone();
        assert!(
            imported.first().is_some_and(|bytes| *bytes > 0),
            "{:?}",
            run.archive_outcome
        );
        std::fs::remove_file(
            f.directory
                .path()
                .join(format!("claude-projects/-lane/{session}.jsonl")),
        )
        .unwrap();
        let _ = f.settle(&launched.name, &launched);
        let run = f.spawn.show(&launched.name).unwrap().runs[0].clone();
        assert_eq!(run.archive_imported, imported, "{:?}", run.archive_outcome);
        assert!(
            run.settle_failure
                .iter()
                .any(|failure| failure.contains("missing")),
            "{:?}",
            run.settle_failure
        );
    }

    /// A name is one zooid on both paths: a brief named automatically
    /// refuses a name another brief was given, rather than becoming a
    /// second zooid on it.
    #[test]
    fn an_automatic_name_another_brief_was_given_refuses() {
        let f = fixture();
        let brief = "Named automatically, the later brief.";
        let (_, spawn, handle) = super::super::spawn_core(brief).unwrap();
        let spawner = Relations::with_storage(f.storage.clone())
            .person_state("agent-cc")
            .unwrap()
            .unwrap()
            .person;
        let automatic = f.spawn.naming(spawn, handle, spawner, None).unwrap().name;
        let given = f
            .spawn
            .run(&named(&f, "Given the name first.", &automatic, false))
            .unwrap();
        // It has ended and settled: only the name stands in the way.
        set_unit(&f, "inactive");
        f.settle(&automatic, &given).unwrap();
        assert!(!f.persona(&automatic).unwrap().retired);
        let error = f.spawn.run(&f.request(brief)).unwrap_err();
        assert!(
            format!("{error:#}").contains("already the name of zooid"),
            "{error:#}"
        );
        assert_eq!(f.launcher.started.lock().unwrap().len(), 1);
    }

    /// A wake far larger than one user event of agy (26 Nov 2026: one cut at
    /// 191,985 bytes): lines of every length, one longer than a whole part,
    /// and characters of several bytes where a cut could fall inside one.
    fn large_wake_renderer() -> (StubRenderer, String) {
        let mut fixed = String::from("\n");
        for line in 0..4_000 {
            fixed.push_str(&format!("{line:05} memory é{}\n", "ü".repeat(line % 97)));
        }
        fixed.push_str(&"long-line-ö".repeat(5_000));
        fixed.push('\n');
        fixed.push_str("WAKE-END-MARKER\n");
        (
            StubRenderer {
                fixed: fixed.clone(),
                ..Default::default()
            },
            fixed,
        )
    }

    /// A fed resident's first input is small (who it is, the brief, how to
    /// read the wake), and the same whole wake is in files beside it, in
    /// parts one file read each takes whole, joined byte for byte.
    #[test]
    fn a_fed_residents_wake_is_read_from_parts_and_its_first_input_is_small() {
        let brief = "Live as agy, reading the wake from parts.";
        let (renderer, fixed) = large_wake_renderer();
        let wake = format!("STUB-WAKE about {brief}{fixed}");
        assert!(wake.len() > 400_000, "{}", wake.len());
        let f = fixture_full(
            FakeLauncher::default(),
            renderer,
            "export TRIBLESPACE_PEERS=none\n",
        );
        let mut request = named(&f, brief, "parts-test", true);
        request.provider = Provider::Agy;
        let launched = f.spawn.run(&request).unwrap();
        let first = std::fs::read_to_string(launched.report.with_extension("prompt")).unwrap();
        assert!(first.len() <= 128_000, "{}", first.len());
        assert!(!first.contains("WAKE-END-MARKER") && !first.contains("00042 memory"));
        assert!(
            first.contains("You are parts-test") && first.contains(brief),
            "{first}"
        );
        let dir = f.directory.path().join("state").join("parts-test.wake");
        let mut parts: Vec<PathBuf> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        parts.sort();
        assert!(parts.len() > 10, "{parts:?}");
        let mut joined = String::new();
        for (index, part) in parts.iter().enumerate() {
            let text = std::fs::read_to_string(part).unwrap();
            assert!(text.len() <= 40_000, "{} {}", part.display(), text.len());
            assert!(text.lines().count() <= 700, "{}", part.display());
            // Every part is named in the first input, in order.
            assert!(
                first.contains(&part.display().to_string()),
                "{}",
                part.display()
            );
            if index > 0 {
                let before = parts[index - 1].display().to_string();
                assert!(first.find(&before) < first.find(&part.display().to_string()));
            }
            joined.push_str(&text);
        }
        assert_eq!(joined, wake);
        // The last part is named as the last.
        let last = parts.last().unwrap().file_name().unwrap().to_str().unwrap();
        assert!(first.contains(&format!("{last} is the last")), "{first}");
        // The run records the exact first input it was given.
        let run = &f.spawn.show("parts-test").unwrap().runs[0];
        assert_eq!(run.prompt, [super::super::text_handle(&first)]);
        // And the wake its parts hold, beside it.
        assert_eq!(run.wake, [super::super::text_handle(&wake)]);
        assert!(render_show(&f.spawn.show("parts-test").unwrap(), false)
            .contains("wake read by tools: blake3:"));
        // The feeder's first event is that small input.
        let (_, texts) = feed_once(&f.spawn, "parts-test", launched.run, 1);
        assert_eq!(texts[0], first);
    }

    /// A first input that would not fit one event is refused before
    /// anything starts, never cut.
    #[test]
    fn a_fed_resident_whose_first_input_is_over_one_event_is_not_started() {
        let f = fixture();
        let brief = format!("Live as agy. {}", "x".repeat(130_000));
        let mut request = named(&f, &brief, "huge-test", true);
        request.provider = Provider::Agy;
        let error = f.spawn.run(&request).unwrap_err();
        assert!(
            format!("{error:#}").contains("nothing was started"),
            "{error:#}"
        );
        assert!(f.launcher.started.lock().unwrap().is_empty());
    }

    /// A batch of news larger than one event is spread over the feeder's
    /// reads, the waiting count said in words; one item larger than an
    /// event is cut, and the cut is said.
    #[test]
    fn a_news_batch_stays_under_one_event_and_says_what_waits() {
        let f = fixture();
        let mut request = named(&f, "Fed agy, much news.", "batch-test", true);
        request.provider = Provider::Agy;
        let launched = f.spawn.run(&request).unwrap();
        let items = vec![
            item(
                byte_id(31),
                &format!("News: one {}", "a".repeat(60_000)),
                true,
            ),
            item(
                byte_id(32),
                &format!("News: two {}", "b".repeat(60_000)),
                true,
            ),
            item(
                byte_id(33),
                &format!("News: three {}", "c".repeat(60_000)),
                true,
            ),
            item(
                byte_id(34),
                &format!("News: huge {}", "d".repeat(200_000)),
                true,
            ),
        ];
        let news = ScriptedNews::default();
        *news.reads.lock().unwrap() = vec![items];
        let spawn = f.spawn.clone().with_news(Arc::new(news));
        let (_, texts) = feed_once(&spawn, "batch-test", launched.run, 4);
        assert_eq!(
            texts.len(),
            4,
            "{:?}",
            texts.iter().map(String::len).collect::<Vec<_>>()
        );
        for text in &texts {
            assert!(text.len() <= 128_000, "{}", text.len());
        }
        assert!(texts[1].contains("News: one") && texts[1].contains("News: two"));
        assert!(
            texts[1].contains("2 more"),
            "{}",
            &texts[1][texts[1].len() - 300..]
        );
        assert!(texts[2].contains("News: three") && texts[2].contains("1 more"));
        assert!(texts[3].contains("News: huge") && texts[3].contains("cut"));
        assert!(!texts[3].contains("more item"));
        // Messages wait as unread messages: the waiting line says that, and
        // promises nothing about anything else.
        assert!(
            !texts[1].contains("they come in the next news turn"),
            "{}",
            texts[1]
        );
        assert!(
            texts[1].contains("unread"),
            "{}",
            &texts[1][texts[1].len() - 400..]
        );
        // A cut message points at where its whole text is.
        assert!(
            texts[3].contains("message_list"),
            "{}",
            &texts[3][texts[3].len() - 400..]
        );
    }

    /// What waits behind a full event is read again at the next poll, not
    /// kept: an observation that is not a message (a goal's status) and is
    /// replaced before then is never shown, and the event does not promise
    /// it. A cut observation does not point at `message_list`, which does
    /// not hold it.
    #[test]
    fn news_that_is_not_a_message_is_current_state_and_waits_unpromised() {
        let f = fixture();
        let mut request = named(&f, "Fed agy, goals.", "state-test", true);
        request.provider = Provider::Agy;
        let launched = f.spawn.run(&request).unwrap();
        let later = crate::clock::now().unwrap() + hifitime::Duration::from_seconds(3600.0);
        let observed = |id: u8, text: String| NewsItem {
            id: byte_id(id),
            text,
            unread_message: false,
            at: Some(later),
        };
        let news = ScriptedNews::default();
        *news.reads.lock().unwrap() = vec![
            vec![
                item(
                    byte_id(41),
                    &format!("News: message {}", "m".repeat(100_000)),
                    true,
                ),
                observed(42, format!("News: goal doing {}", "g".repeat(30_000))),
            ],
            // The message was delivered; the goal's status moved on.
            vec![observed(
                43,
                format!("News: goal done {}", "h".repeat(200_000)),
            )],
        ];
        let spawn = f.spawn.clone().with_news(Arc::new(news));
        let (_, texts) = feed_once(&spawn, "state-test", launched.run, 3);
        assert_eq!(
            texts.len(),
            3,
            "{:?}",
            texts.iter().map(String::len).collect::<Vec<_>>()
        );
        assert!(texts[1].contains("News: message") && !texts[1].contains("goal doing"));
        assert!(!texts.iter().any(|text| text.contains("News: goal doing")));
        let tail = &texts[1][texts[1].len() - 600..];
        assert!(!tail.contains("they come in the next news turn"), "{tail}");
        assert!(tail.contains("replaced"), "{tail}");
        assert!(texts[2].contains("News: goal done") && texts[2].contains("cut"));
        let tail = &texts[2][texts[2].len() - 600..];
        assert!(!tail.contains("whole text is in `message_list`"), "{tail}");
        assert!(tail.contains("`message_list` does not hold it"), "{tail}");
        assert!(tail.contains("orient_poll"), "{tail}");
    }

    /// A planner record whose tool calls are `calls`, agy's shape.
    fn agy_call(step: u64, occupancy: u64, calls: &[(&str, &str)]) -> String {
        let tools: Vec<_> = calls
            .iter()
            .map(|(name, path)| serde_json::json!({ "name": name, "args": { "Path": path } }))
            .collect();
        serde_json::json!({
            "step_index": step, "source": "MODEL", "type": "PLANNER_RESPONSE",
            "status": "DONE", "input_tokens": 1000, "cache_read_tokens": occupancy - 1000,
            "output_tokens": 10, "tool_calls": tools,
        })
        .to_string()
    }

    /// Reading the wake's parts in one step grows the context by the wake,
    /// once: that step is not the margin the rest of the context keeps.
    #[test]
    fn reading_the_wake_parts_at_once_does_not_end_the_life() {
        let f = fixture();
        let mut request = named(&f, "Fed agy, reading.", "reading-test", true);
        request.provider = Provider::Agy;
        let launched = f.spawn.run(&request).unwrap();
        let dir = f.directory.path().join("state").join("reading-test.wake");
        let paths: Vec<String> = (1..=20)
            .map(|part| {
                dir.join(format!("part-{part:02}-of-20.md"))
                    .display()
                    .to_string()
            })
            .collect();
        let reads: Vec<(&str, &str)> = paths.iter().map(|p| ("read_file", p.as_str())).collect();
        let home = agy_home_of(&f, "reading-test");
        agy_transcript(
            &home,
            "c-wake",
            &[
                agy_line(0, 0),
                agy_call(1, 20_000, &reads),
                agy_call(2, 320_000, &[]),
                agy_call(3, 330_000, &[]),
            ],
            "",
        );
        let (end, _) = feed_once(&f.spawn, "reading-test", launched.run, 1);
        assert_eq!(end, FeedEnd::Rounds);
    }

    /// An agy zooid whose first input exceeds one event is refused before
    /// launching anything. Every agy zooid is fed, so a NUL byte, which no
    /// `--print` argument could carry, travels in its JSON event.
    #[test]
    fn an_agy_zooid_over_one_event_is_not_started_and_a_nul_is_fed() {
        let f = fixture();
        let mut huge = f.request(&format!("Agy task. {}", "x".repeat(130_000)));
        huge.provider = Provider::Agy;
        let error = f.spawn.run(&huge).unwrap_err();
        assert!(
            format!("{error:#}").contains("nothing was started"),
            "{error:#}"
        );
        assert!(f.launcher.started.lock().unwrap().is_empty());

        let mut with_nul = f.request("Agy task with \0 NUL.");
        with_nul.provider = Provider::Agy;
        f.spawn.run(&with_nul).unwrap();
        assert_eq!(f.launcher.started.lock().unwrap().len(), 1);
    }

    // ---- A named zooid's brief changes as a step in its lineage
    // (`zooid brief`); a hash-named zooid's brief is what it is.

    fn rebrief(f: &Fixture, name: &str, brief: &str) -> Result<super::super::Briefing> {
        f.spawn.rebrief(&super::super::BriefRequest {
            name: name.to_owned(),
            brief: brief.to_owned(),
            reason: Some("a slimmer brief".to_owned()),
            persona: "agent-cc".to_owned(),
        })
    }

    #[test]
    fn a_named_zooids_next_context_starts_from_its_new_brief() {
        let f = fixture();
        let first = resident_context(&f, "rebrief-test", &[50_000, 400_000, SUMMARY], clean());
        let old = "Resident rebrief-test going on.";
        let new = "Resident rebrief-test, slimmer: read less first.";
        let briefing = rebrief(&f, "rebrief-test", new).unwrap();
        assert!(!briefing.already);
        assert!(briefing.follows.is_empty());
        assert_eq!(briefing.brief, super::super::text_handle(new));
        // Its first brief stays its identity and stays readable.
        let view = f.spawn.show("rebrief-test").unwrap();
        assert_eq!(view.id, first.spawn);
        assert_eq!(view.brief, super::super::text_handle(old));
        assert_eq!(view.brief_text.as_deref(), Some(old));
        assert!(view.briefed.changed());
        assert_eq!(view.briefed.current_text.as_deref(), Some(new));
        assert_eq!(view.briefed.current_from, briefing.revision);
        let shown = render_show(&view, false);
        assert!(shown.contains("brief now: blake3:"), "{shown}");
        assert!(shown.contains("why: a slimmer brief"), "{shown}");
        assert!(render_show(&view, true).contains(new));
        assert!(render_list(&[view]).contains("Resident rebrief-test, slimmer"));
        // The same brief again writes nothing.
        let again = rebrief(&f, "rebrief-test", new).unwrap();
        assert!(again.already);
        assert_eq!(again.revision, briefing.revision);
        // A hand launch with its first brief refuses: a run starts from its
        // brief now.
        set_unit(&f, "inactive");
        let started = f.launcher.started.lock().unwrap().len();
        let mut stale = named(&f, old, "rebrief-test", true);
        stale.provider = Provider::Agy;
        let error = f.spawn.run(&stale).unwrap_err();
        assert!(format!("{error:#}").contains("brief is now"), "{error:#}");
        assert_eq!(f.launcher.started.lock().unwrap().len(), started);
        // Its next context, started by itself, is the same zooid with the
        // new brief as its first input.
        let NextContext::Started(second) = next(&f, "rebrief-test", first.run).unwrap() else {
            panic!("no next context started");
        };
        assert_eq!(second.spawn, first.spawn);
        assert_eq!(second.brief, super::super::text_handle(new));
        let prompt =
            std::fs::read_to_string(f.spawn.launch.file("rebrief-test", "prompt")).unwrap();
        assert!(prompt.contains(new), "{prompt}");
        assert!(!prompt.contains(old), "{prompt}");
        // Each run keeps the brief it started from.
        let view = f.spawn.show("rebrief-test").unwrap();
        let [one, two] = view.runs.as_slice() else {
            panic!("{} runs", view.runs.len());
        };
        assert_eq!(one.brief, [super::super::text_handle(old)]);
        assert_eq!(two.brief, [super::super::text_handle(new)]);
        assert_eq!(two.previous_context, [first.run]);
        // No second zooid was minted for the new brief.
        let spawns = f.spawn.list().unwrap();
        assert_eq!(spawns.len(), 1, "{spawns:?}");
    }

    #[test]
    fn a_hand_launch_with_the_new_brief_and_the_name_runs_the_same_zooid() {
        let f = fixture();
        let launched = f
            .spawn
            .run(&named(&f, "Named task.", "hand-test", false))
            .unwrap();
        set_unit(&f, "inactive");
        f.settle("hand-test", &launched).unwrap();
        rebrief(&f, "hand-test", "Named task, revised.").unwrap();
        let again = f
            .spawn
            .run(&named(&f, "Named task, revised.", "hand-test", false))
            .unwrap();
        assert_eq!(again.spawn, launched.spawn);
        assert_eq!(again.name, "hand-test");
        // A brief that is neither its brief now nor its first still refuses,
        // and says how to record it.
        set_unit(&f, "inactive");
        f.settle("hand-test", &again).unwrap();
        let error = f
            .spawn
            .run(&named(&f, "Named task, other.", "hand-test", false))
            .unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains("already the name of zooid"), "{error}");
        assert!(
            error.contains("zooid brief hand-test --brief FILE"),
            "{error}"
        );
    }

    /// Every new zooid is named by its first brief's hash, and takes a brief
    /// revision like any other: the name was where its first brief led and
    /// claims nothing about its brief now (decided 20 Nov: a zooid is its current
    /// state and its lineage, not its initial setup).
    #[test]
    fn a_zooid_named_by_its_brief_takes_a_revision_and_stays_itself() {
        let f = fixture();
        let launched = f.spawn.run(&f.request("Hashed task.")).unwrap();
        let hashed = super::super::name_for(super::super::text_handle("Hashed task."));
        assert!(launched.name.ends_with(&hashed), "{}", launched.name);
        set_unit(&f, "inactive");
        f.settle(&launched.name, &launched).unwrap();
        let briefing = rebrief(&f, &launched.name, "Hashed task, changed.").unwrap();
        assert!(!briefing.already);
        let view = f.spawn.show(&launched.name).unwrap();
        assert_eq!(view.id, launched.spawn, "the same zooid");
        assert_eq!(view.name, launched.name, "its name stays");
        assert_eq!(view.brief, super::super::text_handle("Hashed task."));
        assert_eq!(
            view.briefed.current_text.as_deref(),
            Some("Hashed task, changed.")
        );
        // Its next run by name starts from the brief now, as the same zooid;
        // its first brief no longer starts it.
        let started = f.launcher.started.lock().unwrap().len();
        let error = f
            .spawn
            .run(&f.request_named("Hashed task.", &launched.name))
            .unwrap_err();
        assert!(format!("{error:#}").contains("brief is now"), "{error:#}");
        assert_eq!(f.launcher.started.lock().unwrap().len(), started);
        let again = f
            .spawn
            .run(&f.request_named("Hashed task, changed.", &launched.name))
            .unwrap();
        assert_eq!(again.spawn, launched.spawn);
        assert_eq!(again.name, launched.name);
        assert_eq!(
            again.brief,
            super::super::text_handle("Hashed task, changed.")
        );
        assert_eq!(f.spawn.list().unwrap().len(), 1, "no second zooid");
    }

    #[test]
    fn concurrent_briefs_both_stand_and_the_latest_is_current() {
        use super::super::rebrief::{brief_fragment, BriefFacts};
        let f = fixture();
        let launched = f
            .spawn
            .run(&named(&f, "Race task.", "race-brief", false))
            .unwrap();
        set_unit(&f, "inactive");
        f.settle("race-brief", &launched).unwrap();
        let earlier = crate::clock::point_now().unwrap();
        std::thread::sleep(Duration::from_millis(5));
        let later = crate::clock::point_now().unwrap();
        // Two writers, each seeing no revision, record two briefs.
        let record = |brief: &str, at| {
            let (fragment, id, _) = brief_fragment(&BriefFacts {
                zooid: launched.spawn,
                brief: brief.to_owned(),
                follows: Vec::new(),
                author: None,
                recorded_at: Some(at),
                reason: None,
            })
            .unwrap();
            f.spawn.publish(fragment).unwrap();
            id
        };
        // Recorded latest wins, whichever arrived first.
        let late = record("Race task, late.", later);
        let _early = record("Race task, early.", earlier);
        let view = f.spawn.show("race-brief").unwrap();
        assert_eq!(view.briefed.heads.len(), 2);
        assert_eq!(view.briefed.current_from, Some(late));
        assert_eq!(
            view.briefed.current_text.as_deref(),
            Some("Race task, late.")
        );
        assert!(render_show(&view, false).contains("2 brief revisions stand"));
        // On equal times, the larger brief hash.
        std::thread::sleep(Duration::from_millis(5));
        let tie = crate::clock::point_now().unwrap();
        let a = record("Race tie A.", tie);
        let b = record("Race tie B.", tie);
        let view = f.spawn.show("race-brief").unwrap();
        let (ha, hb) = (
            super::super::text_handle("Race tie A."),
            super::super::text_handle("Race tie B."),
        );
        let (larger, larger_id) = if ha.raw > hb.raw { (ha, a) } else { (hb, b) };
        assert_eq!(view.briefed.heads.len(), 4);
        assert_eq!(view.briefed.current, larger);
        assert_eq!(view.briefed.current_from, Some(larger_id));
        // A launch reads that one; the next revision follows all four heads.
        let ran = f
            .spawn
            .run(&named(
                &f,
                view.briefed.current_text.as_deref().unwrap(),
                "race-brief",
                false,
            ))
            .unwrap();
        assert_eq!(ran.spawn, launched.spawn);
        set_unit(&f, "inactive");
        f.settle("race-brief", &ran).unwrap();
        let joined = rebrief(&f, "race-brief", "Race task, joined.").unwrap();
        assert_eq!(joined.follows.len(), 4);
        let view = f.spawn.show("race-brief").unwrap();
        assert_eq!(view.briefed.heads.len(), 1);
        assert_eq!(view.briefed.followed, 4);
        assert_eq!(
            view.briefed.current_text.as_deref(),
            Some("Race task, joined.")
        );
    }

    #[test]
    fn hosted_mcp_emits_per_run_bridge_and_refuses_invalid_config_without_fallback() {
        let f = fixture();
        let bridge = f.directory.path().join("bin").join("erlkonig-bridge");
        std::fs::write(&bridge, "#!/bin/sh\nexit 0\n").unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&bridge).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&bridge, perms).unwrap();
        }
        let cred_dir = f.directory.path().join("hosted-mcp");
        let url = "http://127.0.0.1:41234/".to_owned();

        // Invalid hosted MCP (non-loopback URL or non-executable bridge) fails closed
        // before commit and NEVER falls back to standalone `faculties mcp`.
        let bad_url = f.relaunch(|launch| {
            launch.hosted_mcp = Some(HostedMcp {
                program: bridge.clone(),
                url: "http://10.0.0.1:41234/".to_owned(),
                credential_dir: cred_dir.clone(),
                extra_servers: Vec::new(),
            });
        });
        assert!(bad_url.run(&f.request("Bad URL.")).is_err());
        assert!(f.launcher.started.lock().unwrap().is_empty());

        let bad_bin = f.relaunch(|launch| {
            launch.hosted_mcp = Some(HostedMcp {
                program: f.directory.path().join("no-such-erlkonig"),
                url: url.clone(),
                credential_dir: cred_dir.clone(),
                extra_servers: Vec::new(),
            });
        });
        assert!(bad_bin.run(&f.request("Bad bridge.")).is_err());
        assert!(f.launcher.started.lock().unwrap().is_empty());

        // Valid HostedMcp emits exact per-run credential path and zero standalone faculties mcp.
        let hosted = f.relaunch(|launch| {
            launch.faculties = PathBuf::from("/nonexistent/must-not-fallback");
            launch.hosted_mcp = Some(HostedMcp {
                program: bridge.clone(),
                url: url.clone(),
                credential_dir: cred_dir.clone(),
                extra_servers: Vec::new(),
            });
        });
        let launched = hosted.run(&f.request("Hosted MCP task.")).unwrap();
        let script = f.script(0);
        let unit = &f.launcher.started.lock().unwrap()[0];
        let expected_cred =
            cred_dir.join(format!("{}-{:x}.mcp-token", launched.name, launched.run));
        let expected_line = format!(
            "if [ \"${{1:-}}\" = mcp ]; then exec {} mcp-stdio --credential {} --url {} 2>> {}; fi\n",
            bridge.display(),
            expected_cred.display(),
            url,
            unit.log.display(),
        );
        assert!(
            script.contains(&expected_line),
            "missing hosted mcp line:\n{script}"
        );
        assert!(
            !script.contains("faculties mcp"),
            "must not fall back to standalone faculties mcp:\n{script}"
        );
        assert!(
            !script.contains("--data-dir"),
            "hosted bridge must never pass --data-dir:\n{script}"
        );
    }

    #[test]
    fn hosted_mcp_multi_workspace_servers_emit_case_dispatch_and_configs() {
        let f = fixture();
        let bridge = f.directory.path().join("bin").join("erlkonig-bridge");
        std::fs::write(&bridge, "#!/bin/sh\nexit 0\n").unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&bridge).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&bridge, perms).unwrap();
        }
        let cred_dir = f.directory.path().join("hosted-mcp");
        let url = "http://127.0.0.1:41234/".to_owned();

        for bad in [
            vec!["".to_owned()],
            vec!["faculties".to_owned()],
            vec!["FACULTIES".to_owned()],
            vec!["work/management".to_owned()],
            vec!["-work".to_owned()],
            vec!["work space".to_owned()],
            vec!["work".to_owned(), "Work".to_owned()],
        ] {
            let hosted = f.relaunch(|launch| {
                launch.hosted_mcp = Some(HostedMcp {
                    program: bridge.clone(),
                    url: url.clone(),
                    credential_dir: cred_dir.clone(),
                    extra_servers: bad.clone(),
                });
            });
            assert!(
                hosted.run(&f.request("Bad extra server.")).is_err(),
                "expected invalid extra_servers {bad:?} to fail closed"
            );
        }
        assert!(f.launcher.started.lock().unwrap().is_empty());

        let hosted = f.relaunch(|launch| {
            launch.faculties = PathBuf::from("/nonexistent/must-not-fallback");
            launch.hosted_mcp = Some(HostedMcp {
                program: bridge.clone(),
                url: url.clone(),
                credential_dir: cred_dir.clone(),
                extra_servers: vec!["work".to_owned(), "work-management".to_owned()],
            });
        });
        let launched = hosted.run(&f.request("Multi-workspace task.")).unwrap();
        let script = f.script(0);
        let unit = &f.launcher.started.lock().unwrap()[0];
        let primary_cred = cred_dir.join(format!("{}-{:x}.mcp-token", launched.name, launched.run));
        let work_cred = cred_dir.join(format!(
            "{}-{:x}-work.mcp-token",
            launched.name, launched.run
        ));
        let mgmt_cred = cred_dir.join(format!(
            "{}-{:x}-work-management.mcp-token",
            launched.name, launched.run
        ));
        assert!(script.contains("case \"${2:-}\" in\n"), "{script}");
        assert!(
            script.contains(&format!(
                "\"\") exec {} mcp-stdio --credential {} --url {} 2>> {} ;;",
                bridge.display(),
                primary_cred.display(),
                url,
                unit.log.display()
            )),
            "{script}"
        );
        assert!(
            script.contains(&format!(
                "work) exec {} mcp-stdio --credential {} --url {} 2>> {} ;;",
                bridge.display(),
                work_cred.display(),
                url,
                unit.log.display()
            )),
            "{script}"
        );
        assert!(
            script.contains(&format!(
                "work-management) exec {} mcp-stdio --credential {} --url {} 2>> {} ;;",
                bridge.display(),
                mgmt_cred.display(),
                url,
                unit.log.display()
            )),
            "{script}"
        );
        assert!(script.contains("exit 2 ;;"), "{script}");

        let mcp_json_path = unit
            .script
            .parent()
            .unwrap()
            .join(format!("{}.mcp.json", launched.name));
        let mcp_json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&mcp_json_path).unwrap()).unwrap();
        assert_eq!(
            mcp_json["mcpServers"]["faculties"]["args"],
            serde_json::json!([unit.script.display().to_string(), "mcp"])
        );
        assert_eq!(
            mcp_json["mcpServers"]["work"]["args"],
            serde_json::json!([unit.script.display().to_string(), "mcp", "work"])
        );
        assert_eq!(
            mcp_json["mcpServers"]["work-management"]["args"],
            serde_json::json!([unit.script.display().to_string(), "mcp", "work-management"])
        );

        let codex = codex_mcp_config_with_servers(&unit.script, &["work", "work-management"]);
        assert!(codex.contains("[mcp_servers.faculties]"), "{codex}");
        assert!(codex.contains("[mcp_servers.work]"), "{codex}");
        assert!(codex.contains("[mcp_servers.work-management]"), "{codex}");
        assert!(
            codex.contains(&format!(
                "args = [\"{}\", \"mcp\", \"work\"]",
                unit.script.display()
            )),
            "{codex}"
        );

        let agy: serde_json::Value = serde_json::from_str(
            &crate::spawn::agy::mcp_config_with_servers(&unit.script, &["work"]),
        )
        .unwrap();
        assert_eq!(
            agy["mcpServers"]["work"]["args"],
            serde_json::json!([unit.script.display().to_string(), "mcp", "work"])
        );

        let vibe = vibe_config_with_servers(&unit.script, "m", "high", &["work"]);
        assert_eq!(vibe.matches("[[mcp_servers]]").count(), 2, "{vibe}");
        assert!(vibe.contains("name = \"work\""), "{vibe}");
    }

    #[test]
    fn realise_falls_back_to_active_declaration_author_when_previous_spawner_retired() {
        let f = fixture();
        let old_id = add_person(&f, "old-spawner");
        let new_id = add_person(&f, "new-custodian");

        let spawned = f
            .spawn
            .spawn(&super::super::SpawnRequest {
                name: None,
                brief: Some("Daily relay check.".to_owned()),
                place: super::super::PlaceWish::Here,
                spawner: "old-spawner".to_owned(),
                occurrence: None,
                declare: super::super::DeclareWish::default(),
            })
            .unwrap();

        let super::super::Realised::Started(first) = f
            .spawn
            .realise(&super::super::RealiseRequest {
                name: spawned.name.clone(),
                workdir: Some(f.directory.path().to_path_buf()),
                effort: None,
                provider: None,
                cover: CoverWish::default(),
                resident: false,
                spawner: None,
                declaration: Some(spawned.declaring.declaration),
                first_only: true,
                occurrence: None,
                workdir_root: None,
            })
            .unwrap()
        else {
            panic!("first realise should start");
        };
        assert_eq!(
            f.spawn.show(&spawned.name).unwrap().runs[0].spawner,
            [old_id]
        );

        // Settle the first run cleanly, then retire its original spawner.
        set_unit(&f, "inactive");
        f.spawn
            .settle(&SettleRequest {
                name: spawned.name.clone(),
                run: first.run,
                exit: Exit::from_systemd("exited", "0", "success"),
                report: None,
                usage: None,
            })
            .unwrap();
        Relations::with_storage(f.storage.clone())
            .retire("old-spawner")
            .unwrap();

        // Without an active redeclaration, realising still refuses the retired spawner.
        let err = f
            .spawn
            .realise(&super::super::RealiseRequest {
                name: spawned.name.clone(),
                workdir: Some(f.directory.path().to_path_buf()),
                effort: None,
                provider: None,
                cover: CoverWish::default(),
                resident: false,
                spawner: None,
                declaration: Some(spawned.declaring.declaration),
                first_only: false,
                occurrence: None,
                workdir_root: None,
            })
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("spawner old-spawner is retired"),
            "{err:#}"
        );

        // Once an active custodian re-declares the zooid, realise falls back to them.
        let taken_over = f
            .spawn
            .spawn(&super::super::SpawnRequest {
                name: Some(spawned.name.clone()),
                brief: None,
                place: super::super::PlaceWish::Here,
                spawner: "new-custodian".to_owned(),
                occurrence: None,
                declare: super::super::DeclareWish {
                    reason: Some("Take over schedule after retirement.".to_owned()),
                    ..Default::default()
                },
            })
            .unwrap();
        let super::super::Realised::Started(_second) = f
            .spawn
            .realise(&super::super::RealiseRequest {
                name: spawned.name.clone(),
                workdir: Some(f.directory.path().to_path_buf()),
                effort: None,
                provider: None,
                cover: CoverWish::default(),
                resident: false,
                spawner: None,
                declaration: Some(taken_over.declaring.declaration),
                first_only: false,
                occurrence: None,
                workdir_root: None,
            })
            .unwrap()
        else {
            panic!("realise after active takeover should start");
        };
        let view = f.spawn.show(&spawned.name).unwrap();
        assert_eq!(view.runs.len(), 2);
        assert_eq!(view.runs[1].spawner, [new_id]);
    }
}
