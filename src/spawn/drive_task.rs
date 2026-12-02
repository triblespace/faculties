//! `zooid drive-task`: the local executor that launches one zooid into
//! Drive's living loop, `drive run --mind mini` or `--mind nemotron`, as the
//! binding's `mind` says ([`Mind`]).
//!
//! A local run's unit script exports the run's pinned collection routes and
//! then execs the host's executor template. This turns that run into exactly
//! one `drive run` command line and execs it: each pinned
//! `TRIBLESPACE_COLLECTION_*` route becomes an explicit `--native-collection
//! ROLE=DESCRIPTOR`, the archive route is also the `--native-archive`, the
//! zooid's name is its `--native-persona`, where its archived history ends
//! is its `--native-resume`, and its brief file (`{brief}`, without the
//! wake: Drive reads its own) and sender (`{spawner}`) are `--brief-file`
//! and `--brief-from`. Everything the run does not decide (tenant, home,
//! model, window, wake allowance, telemetry, provider) comes from one binding
//! file the host provisions. An omitted wake allowance leaves Drive's default
//! in effect. The binding may also show a Mini mind images (`mini-vision`,
//! Drive's `--mini-vision`) and serve her an organ senses push into (`organ`,
//! Drive's `--organ-key`, `--organ-peer` and `--organ-port`); omitted, Drive
//! runs without either. A Mini binding may also name a shared Mini host
//! (`mini-host`, Drive's `--mini-host`): the absolute path of the Unix socket
//! of a model already loaded on this host. The zooid keeps its own `drive run`,
//! its shell, tools and archive, and only its inference goes to that host.
//! Omitted, Drive loads the model itself. A named host is passed on as named:
//! if Drive cannot connect, Drive refuses, and this adapter neither retries
//! without it nor opens a model. Nothing is truncated or falls back to a
//! hosted model. Every pinned faculties route is passed on;
//! a route variable that names no faculties collection, a malformed or
//! repeated route, or a missing archive route refuses before Drive starts,
//! naming the routes. Which roles Drive accepts is Drive's own table.
//! A playground backend-arg may name `{tenant}`, the binding's tenant, and
//! `{cgroup}`, the delegated cgroup of the zooid's own unit, which this
//! prepares for the shell sandbox before Drive starts ([`delegated_cgroup`]).
//!
//! How the zooid ends: `drive run` with a native mind is a living loop with
//! no turn budget or deadline. It ends when it is interrupted (SIGINT),
//! after its ordinary teardown (the open response closed, the archive
//! epoch published, the session ended, the piles closed), or when its mind
//! fails. Spawn starts a local unit with `KillSignal=SIGINT` and
//! `KillMode=mixed`, so stopping the unit, or its optional runtime limit,
//! is that interrupt; settlement reads an exit 0 after it as a normal end.
//! Drive writes no closing message: the zooid's words are in the archive.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, ensure, Context, Result};
use serde::Deserialize;
use triblespace::prelude::Id;

/// The role whose route is also Drive's `--native-archive`, the collection
/// Drive writes the zooid's own history to.
pub const ARCHIVE_ROLE: &str = "archive";

/// Everything a host provisions for its local zooids. Only `mind`,
/// `memory-chars`, `mini-vision`, `mini-host` and `organ` may be omitted.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct Binding {
    /// Which of Drive's minds the zooid lives in. Omitted, Mini, as every
    /// binding before Nemotron was.
    #[serde(default)]
    pub mind: Mind,
    /// The `drive` executable: built with the `mini-native` feature for
    /// Mini, `nemotron-native` for Nemotron.
    pub drive: PathBuf,
    pub tenant: String,
    /// The durable home pile: the zooid's Memory, Archive and cognition, and
    /// the wake Drive reads. For Nemotron it is the run's own pile, the
    /// same file `PILE` names, and `home-key` the run's own key, the same
    /// file `TRIBLESPACE_KEY` names: the zooid's wake is read from, and its
    /// memories and history are signed into, the pile hosted zooids share.
    pub home: PathBuf,
    pub home_key: PathBuf,
    pub model: PathBuf,
    pub model_root: String,
    pub model_collection: String,
    pub context_window: u64,
    /// Override Drive's recalled-memory character allowance independently of
    /// the full context window. Zero selects no recalled memories.
    pub memory_chars: Option<usize>,
    /// Drive's `--mini-vision`: the Mini mind is shown the images in tool
    /// results and senses. Omitted or false: she is told what she was not
    /// shown, as without it.
    #[serde(default)]
    pub mini_vision: bool,
    /// Drive's `--mini-host`: the absolute path of the Unix socket of a
    /// shared Mini host on this machine, which the zooid's inference attaches
    /// to. Mini only. Omitted: Drive loads the model itself, standalone.
    pub mini_host: Option<PathBuf>,
    /// Drive's organ: the endpoint senses push media into. Omitted: no organ.
    pub organ: Option<Organ>,
    /// The largest brief file passed on; a larger one refuses.
    pub max_brief_bytes: u64,
    pub telemetry: Telemetry,
    pub provider: DriveProvider,
}

/// `"mini"`, or `{"nemotron": {"resident-bytes": N, "chunk-bytes": N}}`:
/// Drive's `--mind`. Mini is Drive's Mini assembly, whose wake Drive tints
/// from the cue Spawn computed (`--about`) and, on a next life,
/// the writer whose work its wake prefers (`--author`). Nemotron also
/// takes its logical admission budgets explicitly and requires a cue.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub enum Mind {
    #[default]
    Mini,
    Nemotron(NemotronAdmission),
}

/// Drive's `--resident-bytes` and `--chunk-bytes`: the logical budgets of
/// weights, KV and expert cache, and of one call's transient work. They
/// reserve no device memory.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct NemotronAdmission {
    pub resident_bytes: u64,
    pub chunk_bytes: u64,
}

/// `"off"`, or `{"pile": PATH}`: Drive's `--no-telemetry` or
/// `--telemetry-pile`.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub enum Telemetry {
    Off,
    Pile(PathBuf),
}

/// `{"playground": {...}}` or `{"mcp": {...}}`.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub enum DriveProvider {
    Playground(Playground),
    Mcp(Mcp),
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct Playground {
    pub path: PathBuf,
    pub backend: String,
    /// Required, possibly empty: each becomes one `--backend-arg`.
    pub backend_args: Vec<String>,
}

/// `{"key": PATH, "peers": [ID...], "port": N}`: Drive's `--organ-key`, one
/// `--organ-peer` per peer and `--organ-port`. The binding names the key
/// file; its bytes are never read here.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct Organ {
    pub key: PathBuf,
    /// Required, possibly empty: the endpoint ids allowed to push. Empty is
    /// Drive's own meaning, every peer that can reach the organ.
    pub peers: Vec<String>,
    /// A fixed UDP port; omitted lets iroh choose.
    pub port: Option<u16>,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct Mcp {
    pub url: String,
    pub token_file: PathBuf,
}

impl Binding {
    /// Read and check a binding file.
    pub fn read(path: &Path) -> Result<Self> {
        let bytes = std::fs::read(path)
            .with_context(|| format!("read the Drive binding {}", path.display()))?;
        Self::parse(&bytes, path)
    }

    /// Parse and check binding bytes already read from `path`. The adapter
    /// hashes the same bytes it parses, so the digest it logs names the
    /// configuration it executes even if the file changes afterwards.
    pub fn parse(bytes: &[u8], path: &Path) -> Result<Self> {
        let binding: Self = serde_json::from_slice(bytes)
            .with_context(|| format!("the Drive binding {} is not valid", path.display()))?;
        binding.check()?;
        Ok(binding)
    }

    fn check(&self) -> Result<()> {
        let paths = [
            ("drive", &self.drive),
            ("home", &self.home),
            ("home-key", &self.home_key),
            ("model", &self.model),
        ];
        for (key, path) in paths {
            ensure!(!path.as_os_str().is_empty(), "binding key {key} is empty");
        }
        for (key, text) in [
            ("tenant", &self.tenant),
            ("model-root", &self.model_root),
            ("model-collection", &self.model_collection),
        ] {
            ensure!(!text.is_empty(), "binding key {key} is empty");
        }
        for (key, value) in [
            ("context-window", self.context_window),
            ("max-brief-bytes", self.max_brief_bytes),
        ] {
            ensure!(value > 0, "binding key {key} must be positive");
        }
        if let Mind::Nemotron(admission) = &self.mind {
            ensure!(
                !self.mini_vision && self.organ.is_none() && self.mini_host.is_none(),
                "mini-vision, mini-host and organ require a Mini binding"
            );
            for (key, value) in [
                ("resident-bytes", admission.resident_bytes),
                ("chunk-bytes", admission.chunk_bytes),
            ] {
                ensure!(
                    value > 0,
                    "binding key mind.nemotron.{key} must be positive"
                );
            }
        }
        if let Some(host) = &self.mini_host {
            ensure!(
                !host.as_os_str().is_empty(),
                "binding key mini-host is empty"
            );
            ensure!(
                host.is_absolute(),
                "binding key mini-host must be an absolute socket path, not {}",
                host.display()
            );
        }
        if let Some(organ) = &self.organ {
            ensure!(
                !organ.key.as_os_str().is_empty(),
                "binding organ key must not be empty"
            );
            ensure!(
                organ.peers.iter().all(|peer| !peer.is_empty()),
                "binding organ peers must not hold an empty peer"
            );
        }
        if let Telemetry::Pile(pile) = &self.telemetry {
            ensure!(
                !pile.as_os_str().is_empty(),
                "binding telemetry pile must not be empty"
            );
        }
        match &self.provider {
            DriveProvider::Playground(playground) => {
                ensure!(
                    !playground.path.as_os_str().is_empty() && !playground.backend.is_empty(),
                    "binding playground path and backend must not be empty"
                );
                ensure!(
                    playground.backend_args.iter().all(|arg| !arg.is_empty()),
                    "binding playground backend-args must not hold an empty argument"
                );
            }
            DriveProvider::Mcp(mcp) => ensure!(
                !mcp.url.is_empty() && !mcp.token_file.as_os_str().is_empty(),
                "binding mcp url and token-file must not be empty"
            ),
        }
        Ok(())
    }
}

/// What one run supplies: spawn's placeholders, the run's pinned routes and
/// the pile and key the run is recorded in.
#[derive(Clone, Debug)]
pub struct RunInputs<'a> {
    /// `{brief}`: the brief file, Drive's `--brief-file`, passed untouched.
    pub brief: &'a Path,
    /// `{spawner}`: who sent the brief, Drive's `--brief-from`.
    pub spawner: &'a str,
    /// `{name}`: the zooid's persona.
    pub name: &'a str,
    /// `TRIBLESPACE_COLLECTION_*` variable and value, as the unit exported.
    pub routes: &'a [(String, String)],
    /// The run's pile and signing key: Drive's native faculties owner.
    pub pile: &'a Path,
    pub key: &'a Path,
    /// `{resume}`: the archived node the zooid's history ends at, Drive's
    /// `--native-resume`; `None` for a zooid with no history, which Drive
    /// starts fresh.
    pub resume: Option<Id>,
    /// The wake cue spawn computed for this life and tinted its own wake
    /// with, checked against the brief file ([`cue`]): Nemotron's
    /// `--about`, on a fresh start and a resume alike. Mini also uses it
    /// when supplied, while older direct bindings may omit it.
    pub cue: Option<&'a str>,
    /// The writer whose work a next life's wake prefers
    /// ([`AUTHOR_ENV`]): Drive's `--author`, for the whole life.
    pub author: Option<Id>,
    /// The journal budget the run's cover recorded ([`MEMORY_CHARS_ENV`]):
    /// `--memory-chars`, before the binding's default.
    pub memory_chars: Option<usize>,
}

/// Spawn's wake cue for a local launch, bound to its brief file: a JSON
/// `[brief path, text handle, cue, scope]`.
pub const TOPIC_ENV: &str = "SPAWN_BRIEF_TOPIC";
/// The writer whose work a next life's wake prefers, 32 hex digits; set by
/// spawn only for a next life.
pub const AUTHOR_ENV: &str = "SPAWN_PREFERRED_AUTHOR";
/// The journal budget the run's cover recorded; set by spawn only when the
/// launch sized its cover.
pub const MEMORY_CHARS_ENV: &str = "SPAWN_MEMORY_CHARS";

/// The cue [`TOPIC_ENV`] carries, once it is shown to be for this brief:
/// the path it names is the brief file, and its handle is that of the
/// file's text. Spawn writes the brief file and this variable for the same
/// launch, so a mismatch is a stale or foreign cue and refuses.
pub fn cue(topic: &str, brief: &Path, text: &[u8]) -> Result<String> {
    let (path, handle, cue, _scope): (PathBuf, String, String, serde_json::Value) =
        serde_json::from_str(topic).with_context(|| {
            format!(
                "refusing to start Drive: {TOPIC_ENV} is not spawn's [brief, handle, cue, scope]"
            )
        })?;
    ensure!(
        path == brief,
        "refusing to start Drive: {TOPIC_ENV} is the cue of the brief {}, not of {}",
        path.display(),
        brief.display()
    );
    let text = std::str::from_utf8(text).map_err(|_| {
        anyhow!(
            "refusing to start Drive: the brief {} is not UTF-8",
            brief.display()
        )
    })?;
    let found = super::handle_text(super::text_handle(text));
    ensure!(
        handle == found,
        "refusing to start Drive: {TOPIC_ENV} is the cue of the text {handle}, and the brief {} \
         holds {found}",
        brief.display()
    );
    Ok(cue)
}

/// [`AUTHOR_ENV`] as spawn wrote it, if set: a full 32-hex id.
pub fn parse_author(word: Option<&str>) -> Result<Option<Id>> {
    let Some(word) = word else {
        return Ok(None);
    };
    ensure!(
        word.len() == 32 && word.bytes().all(|b| b.is_ascii_hexdigit()),
        "{AUTHOR_ENV} takes the 32-hex writer id spawn exports; got {word:?}"
    );
    Id::from_hex(word)
        .map(Some)
        .ok_or_else(|| anyhow!("{AUTHOR_ENV} {word} is not an id"))
}

/// [`MEMORY_CHARS_ENV`] as spawn wrote it, if set.
pub fn parse_memory_chars(word: Option<&str>) -> Result<Option<usize>> {
    word.map(|word| {
        word.parse()
            .with_context(|| format!("{MEMORY_CHARS_ENV} takes a character count; got {word:?}"))
    })
    .transpose()
}

/// `{resume}` as spawn substituted it: 32 hex digits, or empty for a zooid
/// with no archived history. Anything else refuses.
pub fn parse_resume(word: &str) -> Result<Option<Id>> {
    if word.is_empty() {
        return Ok(None);
    }
    ensure!(
        word.len() == 32 && word.bytes().all(|b| b.is_ascii_hexdigit()),
        "--resume takes the 32-hex archived node spawn found, or nothing; got {word:?}"
    );
    Id::from_hex(word)
        .map(Some)
        .ok_or_else(|| anyhow!("--resume {word} is not an id"))
}

/// One `drive run` invocation.
#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    pub program: PathBuf,
    /// Everything after the program, starting with `run`.
    pub args: Vec<OsString>,
}

/// The pinned routes as `role -> descriptor`, every one of them passed on.
/// Which roles Drive accepts is Drive's own table, and Drive refuses an
/// unknown role itself, naming it; a second copy of that table here would go
/// stale whenever Drive's faculties pin moves. A route whose variable names
/// no faculties collection, a repeated variable, an empty or malformed
/// descriptor, or a missing archive route refuses here, naming every
/// offending route at once.
pub fn route_roles(routes: &[(String, String)]) -> Result<BTreeMap<&'static str, String>> {
    let known: Vec<(String, &'static str)> = crate::collection_names::table()
        .into_iter()
        .map(|(scope, name)| (crate::collection_names::override_env_name(scope), name))
        .collect();
    let mut roles = BTreeMap::new();
    let mut unknown = Vec::new();
    let mut malformed = Vec::new();
    for (variable, value) in routes {
        let Some((_, role)) = known.iter().find(|(known, _)| known == variable) else {
            unknown.push(variable.clone());
            continue;
        };
        if !is_descriptor(value) {
            malformed.push(variable.clone());
            continue;
        }
        ensure!(
            roles.insert(*role, value.clone()).is_none(),
            "route {variable} is given twice"
        );
    }
    let mut problems = Vec::new();
    if !unknown.is_empty() {
        problems.push(format!(
            "routes that name no faculties collection: {}",
            unknown.join(", ")
        ));
    }
    if !malformed.is_empty() {
        problems.push(format!(
            "routes whose value is not blake3: and 64 hex digits: {}",
            malformed.join(", ")
        ));
    }
    if !problems.is_empty() {
        bail!(
            "refusing to start Drive, nothing was dropped: {}",
            problems.join("; ")
        );
    }
    ensure!(
        roles.contains_key(ARCHIVE_ROLE),
        "refusing to start Drive: the run pins no {} route, which is Drive's --native-archive",
        crate::collection_names::override_env_name(
            crate::collection_names::table()
                .into_iter()
                .find(|(_, name)| *name == ARCHIVE_ROLE)
                .map(|(scope, _)| scope)
                .expect("archive is a faculties collection")
        )
    );
    Ok(roles)
}

fn is_descriptor(value: &str) -> bool {
    value
        .strip_prefix("blake3:")
        .is_some_and(|hex| hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// `{tenant}` in a playground backend-arg: the binding's tenant, the
/// provisioned sandbox principal Drive's `--tenant` names.
pub const TENANT_PLACEHOLDER: &str = "{tenant}";
/// `{cgroup}` in a playground backend-arg: the delegated cgroup this unit
/// owns, found by [`delegated_cgroup`].
pub const CGROUP_PLACEHOLDER: &str = "{cgroup}";

/// Whether the binding's provider asks for the delegated cgroup.
pub fn wants_cgroup(binding: &Binding) -> bool {
    match &binding.provider {
        DriveProvider::Playground(playground) => playground
            .backend_args
            .iter()
            .any(|arg| arg.contains(CGROUP_PLACEHOLDER)),
        DriveProvider::Mcp(_) => false,
    }
}

/// The delegated cgroup for a local zooid's shell sandbox, prepared from
/// inside the unit. Spawn starts a local unit with `Delegate=cpu memory
/// pids` and `DelegateSubgroup=supervisor`, so this process lives in
/// `<unit>/supervisor` (`own` is `/proc/self/cgroup`) and the unit's cgroup
/// is the parent. The parent must hold no process, and cpu, memory and pids
/// are enabled for its children, which playground requires before it makes
/// its own groups there. `root` is the cgroup-v2 mount, `/sys/fs/cgroup`.
/// Anything else refuses, naming what it found.
pub fn delegated_cgroup(own: &str, root: &Path) -> Result<PathBuf> {
    let found = own
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .ok_or_else(|| anyhow!("refusing to start Drive: no cgroup-v2 line in {own:?}"))?;
    let parent = found
        .strip_suffix("/supervisor")
        .filter(|parent| parent.starts_with('/') && parent.len() > 1)
        .ok_or_else(|| {
            anyhow!(
                "refusing to start Drive: {{cgroup}} needs a delegated unit, and this process is \
                 in {found:?}, not a unit's supervisor subgroup"
            )
        })?;
    let parent = root.join(parent.trim_start_matches('/'));
    let procs = std::fs::read_to_string(parent.join("cgroup.procs"))
        .with_context(|| format!("read {}/cgroup.procs", parent.display()))?;
    ensure!(
        procs.trim().is_empty(),
        "refusing to start Drive: the delegated cgroup {} holds processes ({}), so it cannot \
         enable controllers for its children",
        parent.display(),
        procs.split_whitespace().collect::<Vec<_>>().join(" ")
    );
    let control = parent.join("cgroup.subtree_control");
    std::fs::write(&control, "+cpu +memory +pids\n").with_context(|| {
        format!(
            "refusing to start Drive: could not enable cpu, memory and pids in {}",
            control.display()
        )
    })?;
    let enabled =
        std::fs::read_to_string(&control).with_context(|| format!("read {}", control.display()))?;
    // The kernel reads back `cpu memory pids`; a plain file (the tests'
    // fake mount) echoes what was written.
    for controller in ["cpu", "memory", "pids"] {
        ensure!(
            enabled
                .split_whitespace()
                .any(|word| word.trim_start_matches('+') == controller),
            "refusing to start Drive: {} enables {:?} after the write, without {controller}",
            control.display(),
            enabled.trim()
        );
    }
    Ok(parent)
}

/// One backend-arg with `{tenant}` and `{cgroup}` substituted. A tenant
/// substituted must be one playground can provision.
fn substitute(arg: &str, tenant: &str, cgroup: Option<&Path>) -> Result<String> {
    if arg.contains(TENANT_PLACEHOLDER) {
        ensure!(
            !tenant.is_empty()
                && tenant.len() <= 64
                && tenant
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
            "refusing to start Drive: the tenant {tenant:?} is not a sandbox tenant \
             (1..64 ASCII letters, digits, '-' or '_')"
        );
    }
    let arg = arg.replace(TENANT_PLACEHOLDER, tenant);
    if !arg.contains(CGROUP_PLACEHOLDER) {
        return Ok(arg);
    }
    let cgroup = cgroup
        .ok_or_else(|| anyhow!("refusing to start Drive: {arg:?} needs the delegated cgroup"))?;
    let cgroup = cgroup
        .to_str()
        .ok_or_else(|| anyhow!("the delegated cgroup {} is not UTF-8", cgroup.display()))?;
    Ok(arg.replace(CGROUP_PLACEHOLDER, cgroup))
}

/// The `drive run` command line for one run, or why there is none.
/// `brief_len` is the brief file's size; a brief larger than the binding's
/// bound refuses rather than being cut. `cgroup` is the delegated cgroup a
/// `{cgroup}` backend-arg names, when one does.
pub fn plan(
    binding: &Binding,
    run: &RunInputs<'_>,
    brief_len: u64,
    cgroup: Option<&Path>,
) -> Result<Plan> {
    ensure!(
        brief_len <= binding.max_brief_bytes,
        "refusing to start Drive: the brief is {brief_len} bytes and max-brief-bytes is {}; \
         nothing is truncated",
        binding.max_brief_bytes
    );
    ensure!(brief_len > 0, "refusing to start Drive: the brief is empty");
    ensure!(!run.name.is_empty(), "the zooid name is empty");
    ensure!(!run.spawner.is_empty(), "the spawner is empty");
    let roles = route_roles(run.routes)?;

    let mind = match binding.mind {
        Mind::Mini => "mini",
        Mind::Nemotron(_) => "nemotron",
    };
    let mut args: Vec<OsString> = vec!["run".into(), "--mind".into(), mind.into()];
    let mut flag = |name: &str, value: OsString| {
        args.push(OsString::from(name));
        args.push(value);
    };
    flag("--native-persona", run.name.into());
    flag("--native-faculties-pile", run.pile.into());
    flag("--native-faculties-key", run.key.into());
    for (role, descriptor) in &roles {
        flag("--native-collection", format!("{role}={descriptor}").into());
    }
    flag("--native-archive", roles[ARCHIVE_ROLE].clone().into());
    if let Some(node) = run.resume {
        flag("--native-resume", format!("{node:x}").into());
    }
    if let Some(cue) = run.cue.filter(|cue| !cue.trim().is_empty()) {
        args.push(format!("--about={cue}").into());
    }
    if let Some(author) = run.author {
        args.push(format!("--author={author:x}").into());
    }
    match binding.mind {
        // Mini retains the provisioned home. Drive shows the brief only
        // on a fresh context.
        Mind::Mini => {
            args.extend([
                "--brief-file".into(),
                run.brief.into(),
                "--brief-from".into(),
                run.spawner.into(),
                "--home".into(),
                binding.home.clone().into(),
                "--home-key".into(),
                binding.home_key.clone().into(),
            ]);
        }
        // Nemotron's selection inputs hold for the whole life, so a resume
        // gets them too; only a fresh start is given the brief, which a
        // resume replays from its own history. Each is one argv word, so a
        // cue that begins with a dash is still the cue. Its home is the
        // run's own pile and key ([`exec`] checks they are the same files),
        // the one path Drive also gives Orient.
        Mind::Nemotron(_) => {
            if run.resume.is_none() {
                args.extend([
                    "--brief-file".into(),
                    run.brief.into(),
                    "--brief-from".into(),
                    run.spawner.into(),
                ]);
            }
            args.extend([
                "--home".into(),
                run.pile.into(),
                "--home-key".into(),
                run.key.into(),
            ]);
        }
    }
    let mut flag = |name: &str, value: OsString| {
        args.push(OsString::from(name));
        args.push(value);
    };
    flag("--tenant", binding.tenant.clone().into());
    flag("--model", binding.model.clone().into());
    flag("--model-root", binding.model_root.clone().into());
    flag(
        "--model-collection",
        binding.model_collection.clone().into(),
    );
    if let Mind::Nemotron(admission) = binding.mind {
        flag(
            "--resident-bytes",
            admission.resident_bytes.to_string().into(),
        );
        flag("--chunk-bytes", admission.chunk_bytes.to_string().into());
    }
    flag(
        "--context-window",
        binding.context_window.to_string().into(),
    );
    // The budget the run's cover recorded, then the host's default.
    if let Some(chars) = run.memory_chars.or(binding.memory_chars) {
        flag("--memory-chars", chars.to_string().into());
    }
    if binding.mini_vision {
        args.push("--mini-vision".into());
    }
    if let Some(host) = &binding.mini_host {
        args.extend(["--mini-host".into(), host.clone().into()]);
    }
    if let Some(organ) = &binding.organ {
        args.extend(["--organ-key".into(), organ.key.clone().into()]);
        for peer in &organ.peers {
            args.extend(["--organ-peer".into(), peer.into()]);
        }
        if let Some(port) = organ.port {
            args.extend(["--organ-port".into(), port.to_string().into()]);
        }
    }
    match &binding.telemetry {
        Telemetry::Off => args.push("--no-telemetry".into()),
        Telemetry::Pile(pile) => args.extend(["--telemetry-pile".into(), pile.clone().into()]),
    }
    match &binding.provider {
        DriveProvider::Playground(playground) => {
            args.extend([
                "--playground".into(),
                playground.path.clone().into(),
                "--backend".into(),
                playground.backend.clone().into(),
            ]);
            for arg in &playground.backend_args {
                let arg = substitute(arg, &binding.tenant, cgroup)?;
                args.extend(["--backend-arg".into(), arg.into()]);
            }
        }
        DriveProvider::Mcp(mcp) => args.extend([
            "--mcp-url".into(),
            mcp.url.clone().into(),
            "--mcp-token-file".into(),
            mcp.token_file.clone().into(),
        ]),
    }
    Ok(Plan {
        program: binding.drive.clone(),
        args,
    })
}

/// The run's routes from this process's environment: every
/// `TRIBLESPACE_COLLECTION_*` variable, sorted. A non-UTF-8 one refuses.
pub fn routes_from_env() -> Result<Vec<(String, String)>> {
    let prefix = crate::collection_names::COLLECTION_OVERRIDE_PREFIX;
    let mut routes = Vec::new();
    for (name, value) in std::env::vars_os() {
        let Some(name) = name.to_str().map(str::to_owned) else {
            continue;
        };
        if !name.starts_with(prefix) {
            continue;
        }
        let value = value
            .into_string()
            .map_err(|_| anyhow!("route {name} is not UTF-8"))?;
        routes.push((name, value));
    }
    routes.sort();
    Ok(routes)
}

/// Whether two paths name one file once every symlink is resolved, as the
/// custody path compares piles. A path that does not resolve refuses.
fn same_file(what: &str, binding: &Path, run: &Path, variable: &str) -> Result<()> {
    let resolve = |path: &Path| {
        std::fs::canonicalize(path)
            .with_context(|| format!("refusing to start Drive: resolve {what} {}", path.display()))
    };
    let (bound, ran) = (resolve(binding)?, resolve(run)?);
    ensure!(
        bound == ran,
        "refusing to start Drive: the binding's {what} {} is {}, and the run's {variable} {} is \
         {}; a Nemotron zooid's home is the run's own {what}",
        binding.display(),
        bound.display(),
        run.display(),
        ran.display()
    );
    Ok(())
}

/// Plan the run from the binding file, the placeholders and the
/// environment, say on stderr what Drive is given, and exec Drive. Returns
/// only on a refusal or a failed exec. Stdin passes through; Drive never
/// reads it, and Drive inherits this process's whole environment, the run's
/// `TRIBLESPACE_KEY` and routes among it, for the Orient it runs. `topic` is
/// [`TOPIC_ENV`]: a Nemotron life needs it, checked against the brief, for
/// its cue. Mini accepts the same checked cue when Spawn supplies it.
pub fn exec(
    binding: &Path,
    run: &RunInputs<'_>,
    topic: Option<&str>,
    preflight: bool,
) -> Result<std::convert::Infallible> {
    use std::os::unix::process::CommandExt as _;
    let bytes = std::fs::read(binding)
        .with_context(|| format!("read the Drive binding {}", binding.display()))?;
    let parsed = Binding::parse(&bytes, binding)?;
    let brief = std::fs::metadata(run.brief)
        .with_context(|| format!("the brief {}", run.brief.display()))?;
    ensure!(
        brief.is_file(),
        "the brief {} is not a regular file",
        run.brief.display()
    );
    let cue = match parsed.mind {
        Mind::Mini => topic
            .map(|topic| {
                let text = std::fs::read(run.brief)
                    .with_context(|| format!("read the brief {}", run.brief.display()))?;
                cue(topic, run.brief, &text)
            })
            .transpose()?,
        Mind::Nemotron(_) => {
            same_file("pile", &parsed.home, run.pile, "PILE")?;
            same_file("key", &parsed.home_key, run.key, "TRIBLESPACE_KEY")?;
            let topic = topic.ok_or_else(|| {
                anyhow!(
                    "refusing to start Drive: a Nemotron life's wake is tinted by the cue spawn \
                     computed, and {TOPIC_ENV} is not set"
                )
            })?;
            let text = std::fs::read(run.brief)
                .with_context(|| format!("read the brief {}", run.brief.display()))?;
            Some(cue(topic, run.brief, &text)?)
        }
    };
    let run = &RunInputs {
        cue: cue.as_deref(),
        ..run.clone()
    };
    let cgroup = if preflight {
        // Drive preflight parses the provider flags and never starts the
        // provider. Leave its dormant placeholder without touching cgroups.
        Some(PathBuf::from(CGROUP_PLACEHOLDER))
    } else if wants_cgroup(&parsed) {
        let own = std::fs::read_to_string("/proc/self/cgroup").context("read /proc/self/cgroup")?;
        Some(delegated_cgroup(&own, Path::new("/sys/fs/cgroup"))?)
    } else {
        None
    };
    let mut plan = plan(&parsed, run, brief.len(), cgroup.as_deref())?;
    if preflight {
        plan.args.push("--preflight".into());
    }
    eprintln!(
        "zooid drive-task: binding {} blake3:{}; brief {} bytes from {}; {}{}",
        binding.display(),
        blake3::hash(&bytes).to_hex(),
        brief.len(),
        run.spawner,
        match run.resume {
            Some(node) => format!("resuming at {node:x}"),
            None => "fresh".to_owned(),
        },
        match (parsed.mind, run.author) {
            (Mind::Nemotron(_), Some(author)) => format!("; a next life of {author:x}'s"),
            _ => String::new(),
        }
    );
    eprintln!(
        "zooid drive-task: exec {} {}",
        plan.program.display(),
        plan.args
            .iter()
            .map(|arg| super::shell_word(&arg.to_string_lossy()))
            .collect::<Vec<_>>()
            .join(" ")
    );
    let error = std::process::Command::new(&plan.program)
        .args(&plan.args)
        .exec();
    Err(error).with_context(|| format!("exec {}", plan.program.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DESCRIPTOR: &str =
        "blake3:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn binding() -> Binding {
        serde_json::from_str(FAKE_BINDING).unwrap()
    }

    /// The fake example under `acceptance/` has this shape.
    const FAKE_BINDING: &str = r#"{
        "drive": "/fake/bin/drive",
        "tenant": "fake-tenant",
        "home": "/fake/drive home/session.pile",
        "home-key": "/fake/drive home/session.key",
        "model": "/fake/models/model.pile",
        "model-root": "FAKEROOT",
        "model-collection": "blake3:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        "context-window": 4096,
        "max-brief-bytes": 500,
        "telemetry": "off",
        "provider": {"playground": {"path": "/fake/playground", "backend": "fake-backend",
                     "backend-args": ["--one", "two words"]}}
    }"#;

    fn routes(roles: &[&str]) -> Vec<(String, String)> {
        roles
            .iter()
            .map(|role| {
                let scope = crate::collection_names::table()
                    .into_iter()
                    .find(|(_, name)| name == role)
                    .unwrap()
                    .0;
                (
                    crate::collection_names::override_env_name(scope),
                    DESCRIPTOR.to_owned(),
                )
            })
            .collect()
    }

    fn run<'a>(routes: &'a [(String, String)]) -> RunInputs<'a> {
        RunInputs {
            brief: Path::new("/state dir/z.brief"),
            spawner: "tutor",
            name: "zooid-name",
            routes,
            pile: Path::new("/piles/colony pile.pile"),
            key: Path::new("/piles/colony.key"),
            resume: None,
            cue: None,
            author: None,
            memory_chars: None,
        }
    }

    fn strings(plan: &Plan) -> Vec<String> {
        plan.args
            .iter()
            .map(|arg| arg.to_str().unwrap().to_owned())
            .collect()
    }

    #[test]
    fn the_parsed_binding_is_the_hashed_bytes_not_a_second_read() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("binding.json");
        let original = FAKE_BINDING.as_bytes().to_vec();
        std::fs::write(&path, &original).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        // The file changes after the adapter captured and hashed it.
        std::fs::write(&path, FAKE_BINDING.replace("fake-tenant", "another tenant")).unwrap();
        let parsed = Binding::parse(&bytes, &path).unwrap();
        assert_eq!(parsed.tenant, binding().tenant);
        assert_eq!(bytes, original);
    }

    #[test]
    fn the_whole_argv_from_routes_and_a_binding() {
        let pinned = routes(&["archive", "compass", "message", "memory-journal"]);
        let plan = plan(&binding(), &run(&pinned), 500, None).unwrap();
        assert_eq!(plan.program, PathBuf::from("/fake/bin/drive"));
        let collection = |role: &str| format!("{role}={DESCRIPTOR}");
        let expected: Vec<String> = [
            "run",
            "--mind",
            "mini",
            "--native-persona",
            "zooid-name",
            "--native-faculties-pile",
            "/piles/colony pile.pile",
            "--native-faculties-key",
            "/piles/colony.key",
            "--native-collection",
            &collection("archive"),
            "--native-collection",
            &collection("compass"),
            "--native-collection",
            &collection("memory-journal"),
            "--native-collection",
            &collection("message"),
            "--native-archive",
            DESCRIPTOR,
            "--brief-file",
            "/state dir/z.brief",
            "--brief-from",
            "tutor",
            "--home",
            "/fake/drive home/session.pile",
            "--home-key",
            "/fake/drive home/session.key",
            "--tenant",
            "fake-tenant",
            "--model",
            "/fake/models/model.pile",
            "--model-root",
            "FAKEROOT",
            "--model-collection",
            "blake3:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "--context-window",
            "4096",
            "--no-telemetry",
            "--playground",
            "/fake/playground",
            "--backend",
            "fake-backend",
            "--backend-arg",
            "--one",
            "--backend-arg",
            "two words",
        ]
        .iter()
        .map(|word| word.to_string())
        .collect();
        assert_eq!(strings(&plan), expected);
        // A living loop: none of a finite task's flags.
        for task in [
            "--turns",
            "--deadline-ms",
            "--prompt-file",
            "--message-file",
        ] {
            assert!(!expected.iter().any(|arg| arg == task), "{task}");
        }
    }

    #[test]
    fn vision_and_an_organ_are_drives_own_flags_and_omitted_add_nothing() {
        let pinned = routes(&["archive"]);
        let plain = strings(&plan(&binding(), &run(&pinned), 500, None).unwrap());
        for flag in [
            "--mini-vision",
            "--organ-key",
            "--organ-peer",
            "--organ-port",
        ] {
            assert!(!plain.iter().any(|arg| arg == flag), "{flag}: {plain:?}");
        }

        let mut json: serde_json::Value = serde_json::from_str(FAKE_BINDING).unwrap();
        json["mini-vision"] = true.into();
        json["organ"] = serde_json::json!({
            "key": "/fake/organ dir/organ.key",
            "peers": ["peer-one", "peer-two"],
            "port": 41_000
        });
        let seen: Binding = serde_json::from_value(json.clone()).unwrap();
        seen.check().unwrap();
        let args = strings(&plan(&seen, &run(&pinned), 500, None).unwrap());
        let tail: Vec<&str> = args
            .iter()
            .skip_while(|arg| *arg != "--mini-vision")
            .take_while(|arg| *arg != "--no-telemetry")
            .map(String::as_str)
            .collect();
        assert_eq!(
            tail,
            [
                "--mini-vision",
                "--organ-key",
                "/fake/organ dir/organ.key",
                "--organ-peer",
                "peer-one",
                "--organ-peer",
                "peer-two",
                "--organ-port",
                "41000",
            ]
        );
        // The prefix before them is exactly the plain argv's.
        let at = args.iter().position(|arg| arg == "--mini-vision").unwrap();
        assert_eq!(args[..at], plain[..at]);
        assert_eq!(args[at + tail.len()..], plain[at..]);

        // An open organ (no peers) on an iroh-chosen port, and vision false.
        json["mini-vision"] = false.into();
        json["organ"] = serde_json::json!({"key": "/k", "peers": []});
        let open: Binding = serde_json::from_value(json.clone()).unwrap();
        open.check().unwrap();
        let args = strings(&plan(&open, &run(&pinned), 500, None).unwrap());
        assert!(!args.iter().any(|arg| arg == "--mini-vision"));
        assert!(!args
            .iter()
            .any(|arg| arg == "--organ-peer" || arg == "--organ-port"));
        let at = args.iter().position(|arg| arg == "--organ-key").unwrap();
        assert_eq!(args[at + 1], "/k");

        // peers is required, the key must name a file, and nothing else is accepted.
        json["organ"] = serde_json::json!({"key": "/k"});
        assert!(serde_json::from_value::<Binding>(json.clone()).is_err());
        json["organ"] = serde_json::json!({"key": "/k", "peers": [], "secret": "x"});
        assert!(serde_json::from_value::<Binding>(json.clone()).is_err());
        json["organ"] = serde_json::json!({"key": "", "peers": []});
        let empty: Binding = serde_json::from_value(json.clone()).unwrap();
        assert!(empty.check().is_err());
        json["organ"] = serde_json::json!({"key": "/k", "peers": [""]});
        let blank: Binding = serde_json::from_value(json).unwrap();
        assert!(blank.check().is_err());
    }

    #[test]
    fn a_shared_mini_host_is_drives_mini_host_and_omitted_adds_nothing() {
        let pinned = routes(&["archive"]);
        let plain = strings(&plan(&binding(), &run(&pinned), 500, None).unwrap());
        assert!(!plain.iter().any(|arg| arg == "--mini-host"), "{plain:?}");

        let mut json: serde_json::Value = serde_json::from_str(FAKE_BINDING).unwrap();
        json["mini-host"] = "/run/user/1000/mini host/mini.sock".into();
        let shared =
            Binding::parse(json.to_string().as_bytes(), Path::new("/fake binding.json")).unwrap();
        let args = strings(&plan(&shared, &run(&pinned), 500, None).unwrap());
        let at = args.iter().position(|arg| arg == "--mini-host").unwrap();
        assert_eq!(args[at + 1], "/run/user/1000/mini host/mini.sock");
        assert_eq!(args.iter().filter(|arg| *arg == "--mini-host").count(), 1);
        // Everything else is the standalone plan's, in order.
        let mut without = args.clone();
        without.drain(at..at + 2);
        assert_eq!(without, plain);

        // Beside vision and an organ: after --mini-vision, before the organ.
        json["mini-vision"] = true.into();
        json["organ"] = serde_json::json!({"key": "/k", "peers": []});
        let all =
            Binding::parse(json.to_string().as_bytes(), Path::new("/fake binding.json")).unwrap();
        let args = strings(&plan(&all, &run(&pinned), 500, None).unwrap());
        let at = args.iter().position(|arg| arg == "--mini-vision").unwrap();
        assert_eq!(
            args[at..at + 5],
            [
                "--mini-vision",
                "--mini-host",
                "/run/user/1000/mini host/mini.sock",
                "--organ-key",
                "/k"
            ]
        );
    }

    #[test]
    fn a_mini_host_that_is_relative_empty_or_on_nemotron_refuses() {
        let parse = |json: &serde_json::Value| {
            Binding::parse(json.to_string().as_bytes(), Path::new("/fake binding.json"))
        };
        let mut json: serde_json::Value = serde_json::from_str(FAKE_BINDING).unwrap();
        for (path, why) in [
            ("", "binding key mini-host is empty"),
            ("mini.sock", "must be an absolute socket path"),
            ("./run/mini.sock", "must be an absolute socket path"),
        ] {
            json["mini-host"] = path.into();
            let error = format!("{:#}", parse(&json).unwrap_err());
            assert!(error.contains(why), "{path:?}: {error}");
        }

        json["mini-host"] = "/run/user/1000/mini.sock".into();
        json["mind"] = serde_json::json!({"nemotron": {
            "resident-bytes": 1, "chunk-bytes": 1}});
        let error = format!("{:#}", parse(&json).unwrap_err());
        assert!(error.contains("require a Mini binding"), "{error}");
    }

    #[test]
    fn a_found_continuation_is_drives_native_resume_and_none_adds_nothing() {
        let pinned = routes(&["archive", "compass"]);
        let fresh = strings(&plan(&binding(), &run(&pinned), 500, None).unwrap());
        assert!(
            !fresh.iter().any(|arg| arg == "--native-resume"),
            "{fresh:?}"
        );

        let node = Id::from_hex("0123456789abcdef0123456789abcdef").unwrap();
        let mut resumed = run(&pinned);
        resumed.resume = Some(node);
        let args = strings(&plan(&binding(), &resumed, 500, None).unwrap());
        let at = args
            .iter()
            .position(|arg| arg == "--native-resume")
            .unwrap();
        assert_eq!(args[at + 1], "0123456789abcdef0123456789abcdef");
        assert_eq!(
            args.iter().filter(|arg| *arg == "--native-resume").count(),
            1
        );
        // Everything else is the fresh plan's, in order.
        let mut without = args.clone();
        without.drain(at..at + 2);
        assert_eq!(without, fresh);

        assert_eq!(parse_resume("").unwrap(), None);
        assert_eq!(
            parse_resume("0123456789abcdef0123456789abcdef").unwrap(),
            Some(node)
        );
        for bad in [
            "0123",
            "zz23456789abcdef0123456789abcdef",
            " 0123456789abcdef0123456789abcdef",
        ] {
            assert!(parse_resume(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn telemetry_to_a_pile_and_an_mcp_provider() {
        let mut binding = binding();
        binding.telemetry = Telemetry::Pile("/t p.pile".into());
        binding.provider = DriveProvider::Mcp(Mcp {
            url: "http://fake.invalid/mcp".into(),
            token_file: "/fake token".into(),
        });
        let pinned = routes(&["archive"]);
        let args = strings(&plan(&binding, &run(&pinned), 1, None).unwrap());
        let tail = &args[args.len() - 6..];
        assert_eq!(
            tail,
            [
                "--telemetry-pile",
                "/t p.pile",
                "--mcp-url",
                "http://fake.invalid/mcp",
                "--mcp-token-file",
                "/fake token"
            ]
        );
    }

    #[test]
    fn every_pinned_faculties_route_is_passed_on() {
        // Drive, not this adapter, decides which roles it accepts; a Drive
        // pinned to an older faculties refuses the newer ones itself.
        let pinned = routes(&["archive", "compass", "spawn", "alarm"]);
        let args = strings(&plan(&binding(), &run(&pinned), 1, None).unwrap());
        for role in ["archive", "compass", "spawn", "alarm"] {
            let collection = format!("{role}={DESCRIPTOR}");
            assert!(args.contains(&collection), "{role}: {args:?}");
        }
    }

    #[test]
    fn an_unknown_route_variable_refuses() {
        let mut pinned = routes(&["archive"]);
        pinned.push((
            "TRIBLESPACE_COLLECTION_NOT_A_FACULTY".to_owned(),
            DESCRIPTOR.to_owned(),
        ));
        let error = plan(&binding(), &run(&pinned), 1, None)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("TRIBLESPACE_COLLECTION_NOT_A_FACULTY"),
            "{error}"
        );
    }

    #[test]
    fn a_missing_archive_route_refuses() {
        let pinned = routes(&["compass"]);
        let error = plan(&binding(), &run(&pinned), 1, None)
            .unwrap_err()
            .to_string();
        assert!(error.contains("TRIBLESPACE_COLLECTION_ARCHIVE"), "{error}");
        assert!(error.contains("--native-archive"), "{error}");
    }

    #[test]
    fn a_malformed_or_repeated_route_refuses() {
        let mut pinned = routes(&["archive", "compass"]);
        pinned[1].1 = "blake3:12".to_owned();
        assert!(plan(&binding(), &run(&pinned), 1, None).is_err());
        let mut twice = routes(&["archive", "compass"]);
        twice.push(twice[1].clone());
        let error = plan(&binding(), &run(&twice), 1, None)
            .unwrap_err()
            .to_string();
        assert!(error.contains("given twice"), "{error}");
    }

    #[test]
    fn a_brief_over_the_bound_or_empty_refuses_and_one_at_it_passes() {
        let pinned = routes(&["archive"]);
        assert!(plan(&binding(), &run(&pinned), 500, None).is_ok());
        let error = plan(&binding(), &run(&pinned), 501, None)
            .unwrap_err()
            .to_string();
        assert!(error.contains("nothing is truncated"), "{error}");
        assert!(plan(&binding(), &run(&pinned), 0, None).is_err());
    }

    #[test]
    fn every_binding_key_is_required_and_no_other_is_accepted() {
        let full: serde_json::Value = serde_json::from_str(FAKE_BINDING).unwrap();
        for key in full.as_object().unwrap().keys() {
            let mut partial = full.clone();
            partial.as_object_mut().unwrap().remove(key);
            assert!(
                serde_json::from_value::<Binding>(partial).is_err(),
                "a binding without {key} was accepted"
            );
        }
        let mut extra = full.clone();
        extra
            .as_object_mut()
            .unwrap()
            .insert("turns".to_owned(), 5.into());
        assert!(serde_json::from_value::<Binding>(extra).is_err());
        let mut no_args = full.clone();
        no_args["provider"]["playground"]
            .as_object_mut()
            .unwrap()
            .remove("backend-args");
        assert!(serde_json::from_value::<Binding>(no_args).is_err());
        let mut zero = full;
        zero["max-brief-bytes"] = 0.into();
        let zero: Binding = serde_json::from_value(zero).unwrap();
        assert!(zero.check().is_err());
    }

    fn playground(binding: &mut Binding, args: &[&str]) {
        let DriveProvider::Playground(playground) = &mut binding.provider else {
            unreachable!()
        };
        playground.backend_args = args.iter().map(|arg| arg.to_string()).collect();
    }

    #[test]
    fn tenant_and_cgroup_placeholders_are_substituted_in_backend_args() {
        let mut binding = binding();
        binding.tenant = "zooid-a".to_owned();
        playground(
            &mut binding,
            &[
                "--bubblewrap-tenant",
                "{tenant}",
                "--bubblewrap-cgroup-parent={cgroup}",
                "{name}",
            ],
        );
        assert!(wants_cgroup(&binding));
        let pinned = routes(&["archive"]);
        let cgroup = Path::new("/sys/fs/cgroup/user.slice/z.service");
        let args = strings(&plan(&binding, &run(&pinned), 1, Some(cgroup)).unwrap());
        let backend: Vec<&str> = args
            .windows(2)
            .filter(|pair| pair[0] == "--backend-arg")
            .map(|pair| pair[1].as_str())
            .collect();
        // No other placeholder: `{name}` passes as written.
        assert_eq!(
            backend,
            [
                "--bubblewrap-tenant",
                "zooid-a",
                "--bubblewrap-cgroup-parent=/sys/fs/cgroup/user.slice/z.service",
                "{name}"
            ]
        );
        // Without the cgroup a {cgroup} arg refuses; without one, nothing is asked.
        assert!(plan(&binding, &run(&pinned), 1, None).is_err());
        assert!(!wants_cgroup(&self::binding()));
        // A tenant playground could not provision refuses where it is named.
        binding.tenant = "two words".to_owned();
        let error = plan(&binding, &run(&pinned), 1, Some(cgroup))
            .unwrap_err()
            .to_string();
        assert!(error.contains("not a sandbox tenant"), "{error}");
        playground(&mut binding, &["--plain"]);
        assert!(plan(&binding, &run(&pinned), 1, None).is_ok());
    }

    /// A fake cgroup mount: the unit's cgroup with its two control files.
    fn cgroup_root(procs: &str) -> (tempfile::TempDir, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let unit = root.path().join("user.slice/z.service");
        std::fs::create_dir_all(unit.join("supervisor")).unwrap();
        std::fs::write(unit.join("cgroup.procs"), procs).unwrap();
        std::fs::write(unit.join("cgroup.subtree_control"), "").unwrap();
        (root, unit)
    }

    #[test]
    fn the_delegated_cgroup_is_the_supervisors_parent_with_controllers_enabled() {
        let (root, unit) = cgroup_root("");
        let own = "0::/user.slice/z.service/supervisor\n";
        assert_eq!(delegated_cgroup(own, root.path()).unwrap(), unit);
        assert_eq!(
            std::fs::read_to_string(unit.join("cgroup.subtree_control")).unwrap(),
            "+cpu +memory +pids\n"
        );
    }

    #[test]
    fn the_delegated_cgroup_refuses_outside_a_supervisor_subgroup_or_with_processes() {
        let (root, unit) = cgroup_root("");
        for own in [
            "0::/user.slice/z.service\n",
            "0::/supervisor\n",
            "1:name=x:/a\n",
        ] {
            let error = delegated_cgroup(own, root.path()).unwrap_err().to_string();
            assert!(
                error.contains("refusing to start Drive"),
                "{own:?}: {error}"
            );
        }
        assert_eq!(
            std::fs::read_to_string(unit.join("cgroup.subtree_control")).unwrap(),
            ""
        );
        let (root, unit) = cgroup_root("4242\n");
        let error = delegated_cgroup("0::/user.slice/z.service/supervisor", root.path())
            .unwrap_err()
            .to_string();
        assert!(error.contains("holds processes (4242)"), "{error}");
        assert_eq!(
            std::fs::read_to_string(unit.join("cgroup.subtree_control")).unwrap(),
            ""
        );
        // A failed write refuses: here the control file is a directory.
        let (root, unit) = cgroup_root("");
        std::fs::remove_file(unit.join("cgroup.subtree_control")).unwrap();
        std::fs::create_dir(unit.join("cgroup.subtree_control")).unwrap();
        let error = delegated_cgroup("0::/user.slice/z.service/supervisor", root.path())
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("could not enable cpu, memory and pids"),
            "{error}"
        );
    }

    #[test]
    fn a_missing_binding_file_refuses() {
        let error = Binding::read(Path::new("/nonexistent/fake binding.json"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("read the Drive binding"), "{error}");
    }
}
