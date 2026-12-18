//! Explicit Spawn CLI: brief from a file or stdin, ambient spawner, waiting.
use std::io::Read as _;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{anyhow, bail, ensure, Context, Result};
use clap::{CommandFactory, Parser, Subcommand};
use triblespace::prelude::Id;

use super::operations::{
    describe_end, render_list, render_show, render_show_runs, shown_runs, INPUT_CLOSED_GRACE,
};
use super::{
    inbox_failure, AgentEnd, AgentWatch, BriefRequest, CoverWish, DeclareWish, DespawnRequest,
    Exit, FeedEnd, FeedRequest, GoalRequest, InboxHook, InboxRequest, LaunchConfig, Launched,
    NextContext, PlaceWish, Provider, RealiseRequest, Realised, SettleRequest, Spawn, SpawnRequest,
    Spawned,
};

#[derive(Parser)]
#[command(
    version = crate::GIT_VERSION,
    name = "zooid",
    about = "Start a task zooid from a brief, in its own systemd user unit"
)]
pub(crate) struct Cli {
    #[command(flatten)]
    workspace: crate::cli_workspace::WorkspaceArgs,
    /// Path to the pile file.
    #[arg(long, env = "PILE")]
    pile: PathBuf,
    /// Existing durable signing-key file. Ordinary operations never create it.
    #[arg(long, env = "TRIBLESPACE_KEY")]
    key: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Spawn a zooid: declare its brief and where it lives. Starts nothing.
    ///
    /// Spawning is declaring (JP, 30 Nov: "spawn doesn't start a local
    /// process it just needs to be a zooid declaration that the substrate
    /// schedules somewhere"). The declaration (place, and the model it binds
    /// when it binds one) follows every one standing for the zooid; when the
    /// one standing already says the same, nothing is written. A running
    /// context is left alone. --here, the default, is this host's own key:
    /// the same placement as --host with that key. NO CONTEXT STARTS from a
    /// spawn, here included: a host that reads declarations starts one for a
    /// zooid placed on it with `zooid realise`, which can also be run by hand
    /// (no such host runs yet). Moving a zooid is spawning it again with
    /// another place; `zooid despawn` puts it at rest.
    ///
    /// --provider, --effort and --relative-workdir go on the declaration, so a host
    /// that never saw a run of the zooid starts it as asked, in its own
    /// layout. --slot submits one due turn (an occurrence) under the
    /// declaration that stands after the spawn: a timer that owns a standing
    /// zooid's turns calls `zooid spawn ... --slot SLOT` each time, the same
    /// slot submitting nothing twice, and the next context started for the
    /// zooid realises the newest one.
    ///
    /// A new zooid is named by its brief's hash as two proquints, so an
    /// identical brief is the same zooid. --name addresses someone already
    /// here, never someone new: a zooid that exists, which keeps its brief
    /// now without --brief and records a different brief as a step in its
    /// lineage first, as `zooid brief` does; or an active persona of that
    /// label (a window) that is not a zooid yet, which becomes one under its
    /// own name with --brief.
    #[command(group(clap::ArgGroup::new("where").args(["here", "host", "any_host"])))]
    Spawn {
        /// The brief: a file, or `-` for stdin. It is the prompt, verbatim.
        /// Needed unless --name names an existing zooid.
        #[arg(long, value_name = "PATH")]
        brief: Option<String>,
        /// Someone already here, by name: a zooid, or an active persona of
        /// that label becoming one. Any other name is refused: a new zooid's
        /// name comes from its brief.
        #[arg(long, value_name = "NAME")]
        name: Option<String>,
        /// Live on this host: this store's signing key. The default.
        #[arg(long)]
        here: bool,
        /// Live on the host with this node key (64 hex digits).
        #[arg(long, value_name = "KEY")]
        host: Option<String>,
        /// Live on whichever host takes it up.
        #[arg(long)]
        any_host: bool,
        /// Bind this model (hex id): the immutable entity a native runtime
        /// names it by in the archive, for these exact weights, configuration
        /// and tokenizer. Without it the node chooses.
        #[arg(long, value_name = "ID")]
        model_spec: Option<String>,
        /// A model label to show. It binds nothing.
        #[arg(long, value_name = "TEXT")]
        model_label: Option<String>,
        /// Why, in words: recorded on the declaration, and on a brief
        /// revision it records.
        #[arg(long, value_name = "TEXT")]
        why: Option<String>,
        /// The spawning persona: records the declaration. Defaults to
        /// $PERSONA.
        #[arg(long, value_name = "PERSONA")]
        spawner: Option<String>,
        /// The provider its contexts ask for, on the declaration (claude,
        /// codex, mistral, agy, auto or local): the host that realises it
        /// supplies the login. Without it the host chooses (the latest run's,
        /// else claude).
        #[arg(long)]
        provider: Option<String>,
        /// Return after one turn and keep the declaration available for its next slot.
        #[arg(long)]
        scheduled: bool,
        /// The effort its contexts ask for, on the declaration.
        #[arg(long)]
        effort: Option<String>,
        /// A portable working directory, on the declaration: a relative path
        /// each host that realises it resolves under its own workdir root
        /// ($ZOOID_WORKDIR_ROOT, else $HOME).
        #[arg(long, value_name = "RELATIVE")]
        relative_workdir: Option<String>,
        /// The cover's wished share of the worker's context window, in
        /// percent, on the declaration (e.g. 75). A realising host uses it
        /// when `realise` names no cover of its own.
        #[arg(long, value_name = "PERCENT")]
        cover: Option<f64>,
        /// The worker model's context window in tokens, on the declaration,
        /// before any other source. Only used with --cover.
        #[arg(long, value_name = "TOKENS", requires = "cover")]
        window: Option<u64>,
        /// Submit one due turn under the declaration standing after this
        /// spawn: an occurrence for this slot (e.g.
        /// nightly-care/wiki/2026-12-02). The same slot again writes nothing
        /// and exits 0; the next slot is a new occurrence. The next context a
        /// host starts for the zooid realises it; while one runs it stays
        /// pending, and a later slot supersedes it.
        #[arg(long, value_name = "SLOT")]
        slot: Option<String>,
        /// With --slot: an absolute directory on this host for that
        /// occurrence's context only. Allowed only while the zooid is placed
        /// here.
        #[arg(long, value_name = "DIR", requires = "slot")]
        slot_workdir: Option<PathBuf>,
    },
    /// Start one context for a zooid whose declaration places it on this
    /// host, the way `zooid spawn` used to start one, and print its name.
    ///
    /// The entry point a host that reads declarations calls for a zooid
    /// placed on it; run it by hand while none runs. The context starts from
    /// the zooid's brief now, in its own systemd user unit, and the run
    /// records the declaration it realises. It starts nothing, and exits 3,
    /// when the zooid is not placed on this host (another host, any host,
    /// several declarations standing, or none), is at rest, binds a model a
    /// provider harness cannot run, or already runs here. Each flag left out
    /// takes the zooid's latest run's value, then high, claude and the plain
    /// cover; a zooid that never ran needs --workdir.
    Realise {
        name: String,
        /// Directory the context begins in, on this host.
        #[arg(long, value_name = "DIR")]
        workdir: Option<PathBuf>,
        /// Claude effort: low, medium, high, xhigh or max.
        #[arg(long)]
        effort: Option<String>,
        /// Who is messaged when the context ends. Default: the latest run's
        /// spawner, else the declaration's author.
        #[arg(long, value_name = "PERSONA")]
        spawner: Option<String>,
        /// The agent: claude, codex, mistral (opt-in; bills money, capped by
        /// SPAWN_MISTRAL_MAX_PRICE), agy (opt-in; the Antigravity CLI on this
        /// host's Google login, its own HOME per zooid, no compaction),
        /// auto (most quota headroom across claude, codex, agy; never mistral) or local
        /// (this host's SPAWN_LOCAL_EXECUTOR argv template, with {prompt}, {message},
        /// {name}, {effort}, {script}, {runtime}, {brief}, {spawner} and {resume} (where its archived history ends)
        /// replaced; refused without it, never a hosted
        /// fallback; SPAWN_LOCAL_MAX_RUNTIME, in seconds, optionally bounds the unit). A local
        /// zooid ends with an optional closing message, not a report.
        #[arg(long)]
        provider: Option<String>,
        /// The cover's wished share of the worker's context window, in
        /// percent, for memories, beliefs and goals together (e.g. 20). Best
        /// effort: goals render whole, so the cover may come out
        /// larger; the sizing is printed and recorded. Without it the cover
        /// is the latest run's, else 240,000 journal characters, and up to
        /// 40,000 of Knowledge readings beside them.
        #[arg(long, value_name = "PERCENT")]
        cover: Option<f64>,
        /// The worker model's context window in tokens, before any other
        /// source (the provider's configuration, a window an earlier run
        /// recorded). Only used with --cover.
        #[arg(long, value_name = "TOKENS", requires = "cover")]
        window: Option<u64>,
        /// Kept for older callers: it tags the run as it always did. No
        /// lifecycle decision depends on it.
        #[arg(long)]
        resident: bool,
        /// Realise this occurrence (hex id): a due turn its schedule
        /// submitted. Nothing starts once a run names it, when a later one
        /// superseded it, or when its declaration no longer stands.
        /// Without it, the zooid's one pending occurrence, if any, is the one
        /// realised.
        #[arg(long, value_name = "ID")]
        occurrence: Option<String>,
        /// Where a declaration's relative working directory is resolved on
        /// this host. Default: $ZOOID_WORKDIR_ROOT, else $HOME.
        #[arg(long, value_name = "DIR")]
        workdir_root: Option<PathBuf>,
    },
    /// Spawn a zooid for a goal: the brief is rendered from the goal's
    /// title, its parent chain and its latest notes, plus the zooid's
    /// authority to note, move and check off the goal itself. Starts nothing.
    ///
    /// Like `zooid spawn`, it declares the zooid and where it lives, and a
    /// host it is placed on starts it with `zooid realise`. The zooid records
    /// the goal revision, the spawner notes the declaration on the goal, and
    /// each realisation notes its run there. Nothing moves the goal when the
    /// zooid ends.
    #[command(group(clap::ArgGroup::new("where").args(["here", "host", "any_host"])))]
    Goal {
        /// The goal id, or a unique prefix of it.
        goal: String,
        /// Your own instructions, appended to the rendered brief: a file, or
        /// `-` for stdin.
        #[arg(long, value_name = "PATH")]
        extra: Option<String>,
        /// Live on this host: this store's signing key. The default.
        #[arg(long)]
        here: bool,
        /// Live on the host with this node key (64 hex digits).
        #[arg(long, value_name = "KEY")]
        host: Option<String>,
        /// Live on whichever host takes it up.
        #[arg(long)]
        any_host: bool,
        /// Bind this model (hex id). Without it the node chooses.
        #[arg(long, value_name = "ID")]
        model_spec: Option<String>,
        /// A model label to show. It binds nothing.
        #[arg(long, value_name = "TEXT")]
        model_label: Option<String>,
        /// Why, in words, recorded on the declaration.
        #[arg(long, value_name = "TEXT")]
        why: Option<String>,
        /// The spawning persona: records the declaration and the goal note.
        /// Defaults to $PERSONA.
        #[arg(long, value_name = "PERSONA")]
        spawner: Option<String>,
    },
    /// Give an existing zooid another brief, as a step in its lineage,
    /// without starting it.
    ///
    /// Its first brief stays its identity and stays readable; this records a
    /// brief revision following every one standing here, with who recorded
    /// it, when and why. Its next run, by `zooid spawn --name NAME` or by
    /// `zooid next-context`, starts from it; a run already going keeps the
    /// brief it started with. Starts, stops and asks nothing: the way to
    /// change a resting zooid's brief, or to correct one before a host takes
    /// it up. `zooid spawn --name NAME --brief FILE` records the same
    /// revision and then spawns. A zooid named by its first brief's hash
    /// takes another brief like any other: the name claims nothing about its
    /// brief now.
    /// When revisions recorded concurrently both stand, the one recorded
    /// latest is the brief now, and on equal times the larger brief hash.
    /// Recording the brief it already has writes nothing.
    Brief {
        name: String,
        /// The new brief: a file, or `-` for stdin. It is the prompt, verbatim.
        #[arg(long)]
        brief: String,
        /// Why, in words.
        #[arg(long, value_name = "TEXT")]
        why: Option<String>,
        /// The persona recording it. Defaults to $PERSONA.
        #[arg(long, value_name = "PERSONA")]
        persona: Option<String>,
    },
    /// Put a zooid at rest: its own goodbye when it feels its purpose is
    /// fulfilled, its spawner's for it, or anyone else's.
    ///
    /// It records a declaration at rest following every one standing. Said
    /// by the zooid itself or a spawner of one of its runs, it is a despawn,
    /// with the report when one is given; a report is never required: `zooid
    /// despawn` alone is complete. Said by anyone else it is a plain rest,
    /// with --why and no report. The context under way ends at its turn's
    /// end (a fed resident's input closes), and no next context starts.
    /// `zooid spawn` places it again.
    Despawn {
        /// The zooid. Defaults to $PERSONA: the zooid itself.
        name: Option<String>,
        /// An optional report: text, or @PATH, or @- for stdin. The zooid's
        /// or its spawner's only.
        #[arg(long, value_name = "TEXT|@PATH")]
        report: Option<String>,
        /// Why, in words.
        #[arg(long, value_name = "TEXT")]
        why: Option<String>,
        /// Who says it. Defaults to $PERSONA.
        #[arg(long, value_name = "PERSONA")]
        persona: Option<String>,
    },
    /// Every zooid, one line each.
    List,
    /// Live state of the colony: each active parent persona's doing goals,
    /// running zooids, open ask-jp goals, and when it was last seen. Pass
    /// `--all` to include finished runs with unread reports, ended-run tallies,
    /// ended helper-spawner zooids, and finished unparented runs. Read from
    /// existing records; a persona with no current evidence is `unknown`, never idle.
    Colony {
        /// Also show this persona (label, alias or id), beside every spawner
        /// and every resident zooid (affinity zooid, not retired, not a
        /// spawned run's own persona).
        #[arg(long = "persona", value_name = "PERSONA")]
        personas: Vec<String>,
        /// Include finished runs with unread reports, ended-run tallies, ended
        /// helper-spawner zooids, and finished unparented runs.
        #[arg(long)]
        all: bool,
    },
    /// One zooid, where it declares that it lives, its latest runs with the
    /// newest report, how many older runs there are, and what the removed
    /// host queue recorded about it.
    Show {
        name: String,
        /// Print the brief too.
        #[arg(long)]
        brief: bool,
        /// Print every run, each with its report.
        #[arg(long, conflicts_with = "run")]
        all: bool,
        /// Print exactly this run (its full id), with its report.
        #[arg(long, value_name = "RUN")]
        run: Option<String>,
    },
    /// Block until the latest run's unit has ended, then print how it ended
    /// and its report. Run it as a background task in the spawning window.
    Wait {
        name: String,
        /// Seconds between unit-state checks.
        #[arg(long, default_value_t = 30)]
        poll: u64,
    },
    /// A fed resident's input, run by its unit script into the agent's
    /// stdin: the prompt as the first stream-json user event, then the
    /// persona's news between turns, until the context is past its limit
    /// (then the input closes) or the agent is gone. An unread message comes
    /// at least once (a failed flush, or a hook showing the same item at the
    /// same moment, can show it twice); other news is Orient's state as each
    /// read finds it, so one replaced before it is shown comes as its
    /// replacement. It acknowledges nothing and writes no Orient receipt.
    Feed {
        name: String,
        /// The run being fed (hex id), as `zooid spawn` wrote it into the script.
        #[arg(long, value_name = "ID")]
        run: String,
        /// Seconds between reads of the news.
        #[arg(long, default_value_t = 15)]
        interval: u64,
        /// The agent's process id (the unit script's `$$`). Given, a feeder
        /// that closed the agent's input at the context limit waits for it
        /// to exit, and has its unit stopped if it does not
        /// ([`INPUT_CLOSED_GRACE`]).
        #[arg(long, value_name = "PID")]
        agent: Option<u32>,
        /// The node delivers this zooid's news: read none, hold the run's
        /// custody of the offer sidecar. Codex may also steer an active turn.
        #[arg(long)]
        claimed: bool,
        /// The agent fed: `agy`, `claude` (stream-json), or `codex`
        /// (app-server JSON-RPC, requires --claimed).
        #[arg(long, default_value = "agy")]
        provider: String,
        /// End after a turn past this share of the window, or compaction.
        /// Defaults to 90 for Claude, 85 for Codex.
        #[arg(long)]
        context_percent: Option<u8>,
    },
    /// The unit's stop-post step: record the end, message the spawner as the
    /// zooid, then retire the persona. Safe to run again after a failure: an
    /// end or message already recorded is not repeated. The flags take
    /// systemd's EXIT_CODE, EXIT_STATUS and SERVICE_RESULT.
    Settle {
        name: String,
        /// The run being settled (hex id), as `zooid spawn` wrote it into the script.
        #[arg(long, value_name = "ID")]
        run: String,
        /// `exited`, `killed` or `dumped` (systemd's EXIT_CODE).
        #[arg(long, default_value = "")]
        code: String,
        /// Exit number or signal name (systemd's EXIT_STATUS).
        #[arg(long, default_value = "")]
        status: String,
        /// systemd's SERVICE_RESULT, e.g. `success` or `oom-kill`.
        #[arg(long, default_value = "")]
        result: String,
        /// The run's report file: a hosted run's final reply, or a local
        /// run's optional closing message. Missing or empty records none.
        #[arg(long, value_name = "PATH")]
        report: Option<PathBuf>,
        /// vibe's export.json, for a mistral run: its usage and cost are
        /// recorded with the end.
        #[arg(long, value_name = "PATH")]
        usage: Option<PathBuf>,
    },
    /// The waiter a resident's settlement starts when its context ended cleanly
    /// at its recorded context limit, run by the ended unit's own script as
    /// `next`: once that unit is gone, start the zooid's next context on this
    /// host directly, as its launch started the ended one, with the stored brief,
    /// provider, effort, working directory and spawner, unless the zooid was
    /// told to rest, a newer context already started, or its contexts keep ending
    /// within minutes. Whatever stops it is messaged to the spawner.
    NextContext {
        name: String,
        /// The ended context (hex run id), as its launch wrote it into the script.
        #[arg(long, value_name = "ID")]
        after: String,
        /// Seconds to wait for the ended context's unit to be gone.
        #[arg(long, default_value_t = super::operations::NEXT_CONTEXT_WAIT.as_secs())]
        wait: u64,
    },
    /// A local executor that launches one zooid into Drive's living loop,
    /// named in SPAWN_LOCAL_EXECUTOR as
    /// `zooid drive-task --binding FILE --brief {brief} --spawner {spawner}
    /// --name {name} --resume={resume}`. It turns the run's pinned
    /// TRIBLESPACE_COLLECTION_* routes into Drive's --native-collection
    /// arguments, takes everything else from the binding file, and execs
    /// `drive run` with the binding's mind, Mini or Nemotron. Both take
    /// Spawn's wake cue, preferred author and recorded journal allowance.
    /// A Nemotron binding requires the run's PILE and TRIBLESPACE_KEY.
    /// Mini also accepts mini-vision, organ and mini-host in its binding:
    /// mini-host, an absolute Unix socket path, is Drive's --mini-host, a
    /// shared Mini host the zooid's inference attaches to; omitted, Drive
    /// loads the model itself. The adapter opens no pile and no model.
    /// A route variable naming no
    /// faculties collection, a malformed or repeated route, a missing archive
    /// route, a missing or extra binding key, or an empty brief or one over
    /// the bound refuses before Drive starts. A role Drive does not accept is
    /// refused by Drive itself, naming it. The zooid runs until it is
    /// interrupted: spawn stops a local unit with SIGINT, Drive's teardown.
    DriveTask {
        /// Forward Drive's CPU admission check through this same binding.
        #[arg(long)]
        preflight: bool,
        /// The host's binding file (JSON): drive, tenant, home, model,
        /// window, telemetry and provider. Optional memory-chars overrides
        /// Drive's recalled-memory character allowance.
        #[arg(long, value_name = "PATH")]
        binding: PathBuf,
        /// The run's brief file, from {brief}: her first input on a fresh
        /// start and the wake's tint, passed to Drive untouched.
        #[arg(long, value_name = "PATH")]
        brief: PathBuf,
        /// Who sent the brief, from {spawner}: Drive's --brief-from.
        #[arg(long)]
        spawner: String,
        /// The zooid's name, Drive's native persona.
        #[arg(long)]
        name: String,
        /// The archived node the zooid's history ends at, from {resume}
        /// (`--resume={resume}`): Drive's --native-resume. Empty starts the
        /// zooid fresh. Omitted, no history is continued either.
        #[arg(long, value_name = "NODE", allow_hyphen_values = false)]
        resume: Option<String>,
    },
    /// A claude zooid's inbox hook, run by its unit script as `inbox stop` or
    /// `inbox post`: reads the hook's JSON on stdin and prints the answer.
    /// Stop blocks the end once while messages are unread; post shows new
    /// unread messages at most once a minute. Neither acknowledges anything.
    Inbox {
        name: String,
        /// The run whose hook this is (hex id), as `zooid spawn` wrote it into
        /// the script. Post's throttle and shown set are per run.
        #[arg(long, value_name = "ID")]
        run: String,
        /// `stop` or `post`.
        #[arg(long)]
        hook: String,
    },
}

/// Point stdout at `/dev/null`: the fed agent's input is this process's
/// stdout, and it ends only once nothing holds it.
fn close_stdout() -> Result<()> {
    use std::os::fd::AsRawFd as _;
    // What is buffered goes out first; a gone reader is no reason to stay.
    let _ = std::io::Write::flush(&mut std::io::stdout());
    let null = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/null")
        .context("open /dev/null")?;
    // SAFETY: both descriptors are open; dup2 replaces descriptor 1 atomically.
    if unsafe { libc::dup2(null.as_raw_fd(), 1) } < 0 {
        return Err(std::io::Error::last_os_error()).context("close the agent's input");
    }
    Ok(())
}

/// Answer an inbox hook. Whatever fails, it exits 0 with the answer the
/// hook needs: a stop that cannot read the inbox blocks once and says why,
/// a post logs the failure to stderr (the run's log) and prints nothing.
fn run_inbox(
    workspace: &crate::cli_workspace::WorkspaceArgs,
    pile: PathBuf,
    key: Option<PathBuf>,
    name: String,
    run: String,
    hook: String,
) -> Result<()> {
    if let Some((agy, from)) = super::agy::AgyHook::parse(&hook) {
        return run_agy_hook(workspace, pile, key, name, run, agy, from);
    }
    let hook = InboxHook::parse(&hook)?;
    let mut input = String::new();
    let stop_hook_active = match std::io::stdin().read_to_string(&mut input) {
        Ok(_) => match serde_json::from_str::<serde_json::Value>(&input) {
            Ok(value) => value["stop_hook_active"].as_bool().unwrap_or(false),
            Err(error) => {
                // Whether this stop follows our own block is unknown, so it
                // is never blocked on: a block here could repeat until the
                // agent's own cap.
                eprintln!("zooid inbox: the hook input is not JSON ({error}); allowing");
                return Ok(());
            }
        },
        Err(error) => {
            eprintln!("zooid inbox: reading the hook input failed ({error}); allowing");
            return Ok(());
        }
    };
    let answer = (|| -> Result<_> {
        let run = Id::from_hex(run.trim()).ok_or_else(|| anyhow!("invalid run id {run}"))?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .context("the clock is before 1970")?
            .as_secs();
        let request = InboxRequest {
            name,
            run,
            hook,
            stop_hook_active,
            now,
        };
        if hook == InboxHook::Stop && stop_hook_active {
            return Ok(super::InboxAnswer::default());
        }
        let storage = workspace.storage(pile, key)?;
        storage.scope_to_exit(|storage| {
            Ok(Spawn::new(storage.clone(), LaunchConfig::from_home_env()?).inbox(&request))
        })
    })()
    .unwrap_or_else(|error| inbox_failure(hook, &error));
    if let Some(warning) = &answer.warning {
        eprintln!("{warning}");
    }
    if let Some(output) = &answer.output {
        println!("{output}");
    }
    Ok(())
}

/// One of an agy zooid's hooks: whether its context is over, from its
/// transcript from byte `from` on (the context's own part), and its inbox
/// through the same answers a claude zooid's hooks give. Input that cannot be
/// read allows everything and says why in the log: a hook that refused on its
/// own failure would stop a healthy zooid.
fn run_agy_hook(
    workspace: &crate::cli_workspace::WorkspaceArgs,
    pile: PathBuf,
    key: Option<PathBuf>,
    name: String,
    run: String,
    hook: super::agy::AgyHook,
    from: u64,
) -> Result<()> {
    use super::agy::AgyHook;
    let mut text = String::new();
    if let Err(error) = std::io::stdin().read_to_string(&mut text) {
        eprintln!("zooid inbox: reading the agy hook input failed ({error}); allowing");
        return Ok(());
    }
    let input = match super::agy::hook_input(&text) {
        Ok(input) => input,
        Err(error) => {
            eprintln!("zooid inbox: the agy hook input is not JSON ({error}); allowing");
            return Ok(());
        }
    };
    let config = LaunchConfig::from_home_env()?;
    // A run in the node's custody takes its news from the offer sidecar
    // only ([`super::handoff`]); every other run keeps the inbox below.
    let handoff = super::handoff::Handoff::new(&config.state_dir, &name);
    let own_run = Id::from_hex(run.trim());
    if hook == AgyHook::Idle {
        match own_run {
            Some(own) => {
                if let Err(error) = handoff.stopped(own, input.fully_idle) {
                    eprintln!("zooid inbox: stamping the end of agy's loop failed: {error:#}");
                }
            }
            None => eprintln!("zooid inbox: invalid run id {run}; nothing stamped"),
        }
        return Ok(());
    }
    let fill = match super::agy::read_context_fill(
        &config.agy_home(&name),
        input.conversation.as_deref(),
        from,
    ) {
        Ok(fill) => fill,
        Err(error) => {
            eprintln!(
                "zooid inbox: the transcript was not read, so this call is not refused: {error:#}"
            );
            None
        }
    };
    if let (AgyHook::Invocation, Some(own)) = (hook, own_run) {
        let custody = handoff.custody();
        if !matches!(&custody, Ok(live) if *live != Some(own)) {
            // In custody, or custody unknown: never the old inbox, which
            // would show what the node delivers. Unknown injects nothing.
            if let Err(error) = &custody {
                eprintln!("zooid inbox: the offer sidecar cannot be read, so nothing is injected: {error:#}");
            }
            let inject = || match &custody {
                Ok(_) => handoff.injection(own).unwrap_or_else(|error| {
                    eprintln!("zooid inbox: handing off the offer failed: {error:#}");
                    None
                }),
                Err(_) => None,
            };
            if let Some(output) = super::agy::hook_answer(hook, fill.as_ref(), inject) {
                println!("{output}");
            }
            return Ok(());
        }
    }
    let inbox = || {
        let inbox_hook = match hook {
            AgyHook::Stop if input.continuation_active => return None,
            AgyHook::Stop => InboxHook::Stop,
            _ => InboxHook::Post,
        };
        let answer = (|| -> Result<_> {
            let run = Id::from_hex(run.trim()).ok_or_else(|| anyhow!("invalid run id {run}"))?;
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .context("the clock is before 1970")?
                .as_secs();
            let request = InboxRequest {
                name: name.clone(),
                run,
                hook: inbox_hook,
                stop_hook_active: false,
                now,
            };
            let storage = workspace.storage(pile.clone(), key.clone())?;
            storage.scope_to_exit(|storage| {
                Ok(Spawn::new(storage.clone(), config.clone()).inbox(&request))
            })
        })()
        .unwrap_or_else(|error| inbox_failure(inbox_hook, &error));
        if let Some(warning) = &answer.warning {
            eprintln!("{warning}");
        }
        answer.output
    };
    if let Some(output) = super::agy::hook_answer(hook, fill.as_ref(), inbox) {
        println!("{output}");
    }
    Ok(())
}

const DELIVERY_ADAPTER_USAGE: &str = "zooid delivery-adapter deliver|lookup --data-dir DIR \
     (the node's call: JSON on stdin, its answer on stdout), or \
     zooid delivery-adapter open|close --data-dir DIR --run ID [--from BYTE] (custody, for scratch)";

/// `zooid delivery-adapter`: the trusted adapter a node delivery profile
/// runs ([`super::handoff`]). Parsed apart from the rest of `zooid`, before
/// any pile is named: it opens none, reading only the profile's private
/// recipient file, the zooid's offer sidecar and its agy transcripts.
fn run_delivery_adapter(arguments: &[std::ffi::OsString]) -> Result<()> {
    use super::handoff::{answer, Call, Handoff, Recipient};
    let mut words = arguments.iter().map(|word| {
        word.to_str()
            .ok_or_else(|| anyhow!("{DELIVERY_ADAPTER_USAGE}"))
    });
    let action = words
        .next()
        .ok_or_else(|| anyhow!("{DELIVERY_ADAPTER_USAGE}"))??;
    let (mut data_dir, mut run, mut from) = (None, None, None);
    while let Some(key) = words.next() {
        let value = words
            .next()
            .ok_or_else(|| anyhow!("{DELIVERY_ADAPTER_USAGE}"))??;
        match key? {
            "--data-dir" if data_dir.is_none() => data_dir = Some(PathBuf::from(value)),
            "--run" if run.is_none() => {
                run = Some(Id::from_hex(value).ok_or_else(|| anyhow!("invalid run id {value}"))?)
            }
            "--from" if from.is_none() => from = Some(value.parse::<u64>()?),
            _ => bail!("{DELIVERY_ADAPTER_USAGE}"),
        }
    }
    let data_dir = data_dir.ok_or_else(|| anyhow!("{DELIVERY_ADAPTER_USAGE}"))?;
    let recipient = Recipient::load(&data_dir)?;
    let call = match action {
        "deliver" => Call::Deliver,
        "lookup" => Call::Lookup,
        "open" | "close" => {
            let run = run.ok_or_else(|| anyhow!("{DELIVERY_ADAPTER_USAGE}"))?;
            let handoff = Handoff::new(&recipient.state_dir, &recipient.zooid);
            return match action {
                "open" => handoff.open(run, from.unwrap_or(0)),
                _ => handoff.close(run),
            };
        }
        _ => bail!("{DELIVERY_ADAPTER_USAGE}"),
    };
    if run.is_some() || from.is_some() {
        bail!("{DELIVERY_ADAPTER_USAGE}");
    }
    let mut request = Vec::new();
    std::io::stdin()
        .read_to_end(&mut request)
        .context("read the node's request")?;
    let answer = answer(&recipient, call, &request)?;
    println!("{answer}");
    Ok(())
}

fn spawner_or_persona(spawner: Option<String>) -> Result<String> {
    spawner
        .or_else(|| std::env::var("PERSONA").ok())
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| anyhow!("pass --spawner or set PERSONA"))
}

/// The place a spawn's flags name: here unless --host or --any-host.
fn place_wish(host: Option<&str>, any_host: bool) -> Result<PlaceWish> {
    match (host, any_host) {
        (None, false) => Ok(PlaceWish::Here),
        (host, any_host) => PlaceWish::one_of(false, host, any_host, false),
    }
}

fn model_spec_id(text: Option<String>) -> Result<Option<Id>> {
    text.map(|text| {
        Id::from_hex(text.trim()).ok_or_else(|| anyhow!("invalid model specification id {text}"))
    })
    .transpose()
}

fn print_spawned(spawned: &Spawned) -> Result<()> {
    crate::cli::with_output("zooid", |out| {
        out.line(&spawned.name)?;
        if let Some(briefing) = &spawned.briefing {
            out.note(briefing.line(&spawned.name))?;
        }
        out.note(spawned.declaring.line(&spawned.name))?;
        if let Some(submitted) = &spawned.submitted {
            out.note(submitted.line(&spawned.name))?;
        }
        if let Some(note) = spawned.goal_note {
            out.note(format!("noted on its goal: {note:x}"))?;
        }
        for warning in &spawned.warnings {
            out.note(format!("warning: {warning}"))?;
        }
        out.note(format!(
            "nothing started: a host it is placed on starts it (`zooid realise {}`)",
            spawned.name
        ))
    })
}

fn print_launched(launched: &Launched) -> Result<()> {
    crate::cli::with_output("zooid", |out| {
        out.line(&launched.name)?;
        out.note(format!(
            "started {} (run {:x}, {} prompt chars, {}: {}); report -> {}, log -> {}; \
             `zooid wait {}` blocks until it ends",
            launched.unit,
            launched.run,
            launched.prompt_chars,
            launched.provider.name(),
            launched.provider_reason,
            launched.report.display(),
            launched.log.display(),
            launched.name
        ))?;
        match (&launched.model, &launched.model_unset) {
            (Some(model), _) => out.note(format!("model: {model}"))?,
            (None, Some(why)) => out.note(format!("model: none named; {why}"))?,
            (None, None) => {}
        }
        if let Some(why) = &launched.unprefixed {
            out.note(why)?;
        }
        if let Some(occurrence) = launched.occurrence {
            out.note(format!("realises occurrence {occurrence:x}"))?;
        }
        if let Some(note) = launched.goal_note {
            out.note(format!("noted the launch on the goal: {note:x}"))?;
        }
        if let Some(why) = &launched.lexical_fallback {
            out.note(format!(
                "semantic tint unavailable (used the lexical cue): {why}"
            ))?;
        }
        if let Some(cover) = &launched.cover {
            out.note(format!("cover sizing: {}", cover.summary))?;
        }
        if let Some(declaring) = &launched.declaring {
            out.note(declaring.line(&launched.name))?;
        }
        for warning in &launched.warnings {
            out.note(format!("warning: {warning}"))?;
        }
        Ok(())
    })
}

fn read_brief(source: &str) -> Result<String> {
    let mut bytes = Vec::new();
    if source == "-" {
        std::io::stdin()
            .read_to_end(&mut bytes)
            .context("read the brief from stdin")?;
    } else {
        bytes = std::fs::read(source).with_context(|| format!("read the brief {source}"))?;
    }
    String::from_utf8(bytes).map_err(|_| anyhow!("the brief is not UTF-8"))
}

pub fn run() -> Result<()> {
    run_from(std::env::args_os())
}

pub fn run_from<I, T>(args: I) -> Result<()>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString>,
{
    let arguments: Vec<std::ffi::OsString> = args.into_iter().map(Into::into).collect();
    if arguments
        .get(1)
        .is_some_and(|word| word == "delivery-adapter")
    {
        return run_delivery_adapter(&arguments[2..]);
    }
    let cli = Cli::parse_from(arguments);
    let Some(command) = cli.command else {
        Cli::command().print_help()?;
        println!();
        return Ok(());
    };
    if let Command::DriveTask {
        preflight,
        binding,
        brief,
        spawner,
        name,
        resume,
    } = &command
    {
        // The run's pile and key are Drive's native faculties owner; no
        // store is opened here.
        let key = cli
            .key
            .as_deref()
            .ok_or_else(|| anyhow!("drive-task needs the run's TRIBLESPACE_KEY"))?;
        let routes = super::drive_task::routes_from_env()?;
        let resume = super::drive_task::parse_resume(resume.as_deref().unwrap_or(""))?;
        let env = |name: &str| -> Result<Option<String>> {
            match std::env::var(name) {
                Ok(value) => Ok(Some(value)),
                Err(std::env::VarError::NotPresent) => Ok(None),
                Err(std::env::VarError::NotUnicode(_)) => bail!("{name} is not UTF-8"),
            }
        };
        let topic = env(super::drive_task::TOPIC_ENV)?;
        let author =
            super::drive_task::parse_author(env(super::drive_task::AUTHOR_ENV)?.as_deref())?;
        let memory_chars = super::drive_task::parse_memory_chars(
            env(super::drive_task::MEMORY_CHARS_ENV)?.as_deref(),
        )?;
        let never = super::drive_task::exec(
            binding,
            &super::drive_task::RunInputs {
                brief,
                spawner,
                name,
                routes: &routes,
                pile: &cli.pile,
                key,
                resume,
                cue: None,
                author,
                memory_chars,
            },
            topic.as_deref(),
            *preflight,
        )?;
        match never {}
    }
    if let Command::Inbox { name, run, hook } = command {
        return run_inbox(&cli.workspace, cli.pile, cli.key, name, run, hook);
    }
    let storage = cli.workspace.storage(cli.pile, cli.key)?;
    if let Command::Feed {
        name,
        run,
        interval,
        agent,
        claimed,
        provider,
        context_percent,
    } = &command
    {
        let provider = Provider::parse(provider)?;
        ensure!(
            matches!(provider, Provider::Agy | Provider::Claude | Provider::Codex),
            "zooid feed feeds agy, claude or codex, not {}",
            provider.name()
        );
        ensure!(
            provider != Provider::Codex || *claimed,
            "Codex app-server needs --claimed"
        );
        let context_percent = context_percent.unwrap_or(if provider == Provider::Codex {
            super::codex_feed::DEFAULT_CONTEXT_PERCENT
        } else {
            super::claude_feed::DEFAULT_CONTEXT_PERCENT
        });
        ensure!(
            (1..=100).contains(&context_percent),
            "--context-percent {context_percent} is not from 1 to 100"
        );
        // Like a wait it lasts a context: every read opens the pile afresh.
        let run = Id::from_hex(run.trim()).ok_or_else(|| anyhow!("invalid run id {run}"))?;
        let spawn = Spawn::new(storage, LaunchConfig::from_home_env()?);
        let end = spawn.feed(
            &FeedRequest {
                name: name.clone(),
                run,
                interval: Duration::from_secs((*interval).max(1)),
                rounds: None,
                claimed: *claimed,
                provider,
                context_percent,
            },
            &mut std::io::stdout().lock(),
        )?;
        eprintln!("zooid feed {name}: ended ({end:?})");
        if let (FeedEnd::ContextOver | FeedEnd::TurnFailed, Some(agent)) = (end, *agent) {
            // The agent sees its input end only once nothing holds the pipe:
            // this process stays to watch it, so its stdout goes elsewhere.
            close_stdout()?;
            let grace = INPUT_CLOSED_GRACE;
            match spawn.outlive_input(&AgentWatch {
                name: name.clone(),
                run,
                agent,
                grace,
                poll: Duration::from_secs(1),
            })? {
                AgentEnd::Exited => {}
                AgentEnd::Stopped => eprintln!(
                    "zooid feed {name}: its agent (pid {agent}) was still there {} seconds after \
                     its input closed; recorded that on run {run:x} and asked for its unit to stop",
                    grace.as_secs()
                ),
            }
        }
        return Ok(());
    }
    if let Command::Wait { name, poll } = &command {
        // Each check opens the pile afresh, so a wait that lasts hours keeps
        // no store open and reads the settlement another process wrote.
        let spawn = Spawn::new(storage, LaunchConfig::from_home_env()?);
        let view = spawn.wait(name, Duration::from_secs((*poll).max(1)))?;
        let run = view.runs.last().expect("wait found a run");
        let mut text = format!("{} ended: {}\n", view.name, describe_end(run));
        text.push_str(&render_show(&view, false));
        return crate::cli::with_output("zooid", |out| out.text(text));
    }
    storage.scope_to_exit(|storage| {
        let spawn = Spawn::new(storage.clone(), LaunchConfig::from_home_env()?);
        match command {
            Command::Spawn {
                brief,
                name,
                here: _,
                host,
                any_host,
                model_spec,
                model_label,
                why,
                spawner,
                provider,
                effort,
                relative_workdir,
                scheduled,
                cover,
                window,
                slot,
                slot_workdir,
            } => {
                let occurrence = slot.map(|slot| super::OccurrenceWish {
                    slot,
                    workdir: slot_workdir,
                    reason: why.clone(),
                });
                let spawned = spawn.spawn(&SpawnRequest {
                    brief: brief.as_deref().map(read_brief).transpose()?,
                    name,
                    place: place_wish(host.as_deref(), any_host)?,
                    declare: DeclareWish {
                        model_spec: model_spec_id(model_spec)?,
                        model_label,
                        reason: why,
                        launch: super::LaunchWish {
                            addressed_only: false,
                            scheduled,
                            provider: provider.as_deref().map(Provider::parse).transpose()?,
                            effort,
                            relative_workdir,
                        },
                        cover: CoverWish {
                            percent: cover,
                            window,
                        },
                    },
                    spawner: spawner_or_persona(spawner)?,
                    occurrence,
                })?;
                print_spawned(&spawned)
            }
            Command::Realise {
                name,
                workdir,
                effort,
                spawner,
                provider,
                cover,
                window,
                resident,
                occurrence,
                workdir_root,
            } => {
                let occurrence = occurrence
                    .map(|text| {
                        Id::from_hex(text.trim())
                            .ok_or_else(|| anyhow!("invalid occurrence id {text}"))
                    })
                    .transpose()?;
                match spawn.realise(&RealiseRequest {
                    name: name.clone(),
                    workdir,
                    effort,
                    provider: provider.as_deref().map(Provider::parse).transpose()?,
                    cover: CoverWish {
                        percent: cover,
                        window,
                    },
                    resident,
                    spawner,
                    declaration: None,
                    first_only: false,
                    occurrence,
                    workdir_root,
                })? {
                    Realised::Started(launched) => print_launched(&launched),
                    Realised::Refused(refusal) => {
                        crate::cli::with_output("zooid", |out| out.note(refusal.line(&name)))?;
                        std::process::exit(3);
                    }
                }
            }
            Command::Goal {
                goal,
                extra,
                here: _,
                host,
                any_host,
                model_spec,
                model_label,
                why,
                spawner,
            } => {
                let spawned = spawn.goal(&GoalRequest {
                    goal,
                    extra: extra.as_deref().map(read_brief).transpose()?,
                    place: place_wish(host.as_deref(), any_host)?,
                    declare: DeclareWish {
                        model_spec: model_spec_id(model_spec)?,
                        model_label,
                        reason: why,
                        launch: Default::default(),
                        cover: CoverWish::default(),
                    },
                    spawner: spawner_or_persona(spawner)?,
                })?;
                print_spawned(&spawned)
            }
            Command::Colony { personas, all } => {
                let view = spawn.colony(&super::ColonyOptions { personas })?;
                crate::cli::with_output("zooid", |out| {
                    out.text(super::render_colony_with(&view, all))
                })
            }
            Command::Brief {
                name,
                brief,
                why,
                persona,
            } => {
                let persona = persona
                    .or_else(|| std::env::var("PERSONA").ok())
                    .filter(|value| !value.trim().is_empty())
                    .ok_or_else(|| anyhow!("pass --persona or set PERSONA"))?;
                let briefing = spawn.rebrief(&BriefRequest {
                    name: name.clone(),
                    brief: read_brief(&brief)?,
                    reason: why,
                    persona,
                })?;
                crate::cli::with_output("zooid", |out| out.line(briefing.line(&name)))
            }
            Command::Despawn {
                name,
                report,
                why,
                persona,
            } => {
                let ambient = || {
                    std::env::var("PERSONA")
                        .ok()
                        .filter(|value| !value.trim().is_empty())
                };
                let persona = persona
                    .or_else(ambient)
                    .ok_or_else(|| anyhow!("pass --persona or set PERSONA"))?;
                let name = name
                    .or_else(ambient)
                    .ok_or_else(|| anyhow!("name the zooid or set PERSONA"))?;
                let report = report
                    .map(|raw| crate::text_arg(&raw, "the report"))
                    .transpose()?;
                let despawning = spawn.despawn(&DespawnRequest {
                    name: name.clone(),
                    persona,
                    report,
                    reason: why,
                })?;
                crate::cli::with_output("zooid", |out| out.line(despawning.line(&name)))
            }
            Command::List => {
                let spawns = spawn.list_read()?;
                crate::cli::with_output("zooid", |out| {
                    for note in &spawns.notes {
                        out.note(note.clone())?;
                    }
                    out.text(render_list(&spawns))
                })
            }
            Command::Show {
                name,
                brief,
                all,
                run,
            } => {
                let shown = shown_runs(all, run.as_deref())?;
                let view = spawn.show_read(&name)?;
                let text = render_show_runs(&view, brief, shown)?;
                crate::cli::with_output("zooid", |out| {
                    for note in &view.notes {
                        out.note(note.clone())?;
                    }
                    out.text(text)
                })
            }
            Command::NextContext { name, after, wait } => {
                let after =
                    Id::from_hex(after.trim()).ok_or_else(|| anyhow!("invalid run id {after}"))?;
                let line = match spawn.next_context(
                    &name,
                    after,
                    Duration::from_secs(wait),
                    Duration::from_secs(5),
                )? {
                    NextContext::Started(launched) => format!(
                        "{name}'s next context started after run {after:x}: run {:x}",
                        launched.run
                    ),
                    NextContext::AlreadyStarted(run) => format!(
                        "{name}'s context after run {after:x} had already started: run {run:x}"
                    ),
                };
                crate::cli::with_output("zooid", |out| out.line(line))
            }
            Command::Wait { .. }
            | Command::Feed { .. }
            | Command::Inbox { .. }
            | Command::DriveTask { .. } => {
                unreachable!("handled above")
            }
            Command::Settle {
                name,
                run,
                code,
                status,
                result,
                report,
                usage,
            } => {
                let run =
                    Id::from_hex(run.trim()).ok_or_else(|| anyhow!("invalid run id {run}"))?;
                let exit = Exit::from_systemd(&code, &status, &result);
                let settled = spawn.settle(&SettleRequest {
                    name: name.clone(),
                    run,
                    exit: exit.clone(),
                    report,
                    usage,
                })?;
                crate::cli::with_output("zooid", |out| {
                    out.line(format!(
                        "settled {name} run {:x}: {}{}, report {}{}",
                        settled.run,
                        exit.describe(),
                        if settled.already_ended {
                            " (end already recorded)"
                        } else {
                            ""
                        },
                        settled
                            .report
                            .map(super::handle_text)
                            .unwrap_or_else(|| "none".to_owned()),
                        if settled.already_messaged {
                            ", spawner already messaged"
                        } else {
                            ""
                        }
                    ))
                })
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_definition_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn spawn_takes_at_most_one_place_and_no_rest() {
        let parses = |arguments: &[&str]| {
            Cli::try_parse_from(["zooid", "--pile", "p", "spawn"].iter().chain(arguments)).is_ok()
        };
        for good in [
            &[][..],
            &["--brief", "b.md"],
            &["--name", "a-name"],
            &["--name", "a-name", "--here"],
            &["--name", "a-name", "--any-host", "--why", "moving"],
            &[
                "--name",
                "a-name",
                "--host",
                "00",
                "--model-spec",
                "ab",
                "--model-label",
                "m",
            ],
            // Launch facts on the declaration, and one due turn.
            &[
                "--name",
                "a-name",
                "--provider",
                "agy",
                "--effort",
                "medium",
                "--relative-workdir",
                "scratch/a",
                "--slot",
                "a/2026-12-02",
                "--slot-workdir",
                "/night",
            ],
        ] {
            assert!(parses(good), "{good:?}");
        }
        for bad in [
            &["--here", "--any-host"][..],
            &["--host", "00", "--any-host"],
            &["--here", "--host", "00"],
            &["--rest"],
            &["--brief", "b.md", "--workdir", "."],
            &["--name", "a-name", "--slot-workdir", "/night"],
            &["--name", "a-name", "--workdir", "."],
        ] {
            assert!(!parses(bad), "{bad:?}");
        }
    }

    #[test]
    fn declare_is_no_longer_a_command() {
        assert!(
            Cli::try_parse_from(["zooid", "--pile", "p", "declare", "a-name", "--here"]).is_err()
        );
    }

    #[test]
    fn colony_accepts_optional_all_flag() {
        let default_cli = Cli::try_parse_from(["zooid", "--pile", "p", "colony"]).unwrap();
        assert!(matches!(
            default_cli.command,
            Some(Command::Colony { ref personas, all: false }) if personas.is_empty()
        ));
        let all_cli =
            Cli::try_parse_from(["zooid", "--pile", "p", "colony", "--persona", "a", "--all"])
                .unwrap();
        assert!(matches!(
            all_cli.command,
            Some(Command::Colony { ref personas, all: true }) if personas == &["a"]
        ));
    }

    #[test]
    fn despawn_takes_an_optional_name_and_an_optional_report() {
        for arguments in [
            &[][..],
            &["a-name"],
            &["--report", "The purpose is fulfilled."],
            &["a-name", "--report", "@report.txt", "--persona", "agent-cc"],
            &[
                "a-name",
                "--why",
                "resting it for the night",
                "--persona",
                "agent-cc",
            ],
        ] {
            Cli::try_parse_from(["zooid", "--pile", "p", "despawn"].iter().chain(arguments))
                .unwrap_or_else(|error| panic!("{arguments:?}: {error}"));
        }
    }

    /// `--name` addresses a zooid that exists: `zooid spawn` keeps it, with
    /// help that offers no chosen name for a new zooid, and `zooid goal`,
    /// whose zooid is always new, takes none.
    #[test]
    fn names_address_existing_zooids_and_a_goal_takes_none() {
        Cli::try_parse_from(["zooid", "--pile", "p", "spawn", "--name", "zooid-x"]).unwrap();
        assert!(Cli::try_parse_from([
            "zooid", "--pile", "p", "goal", "04c5bb0d", "--name", "zooid-x"
        ])
        .is_err());
        let mut command = Cli::command();
        for sub in ["spawn", "goal", "brief"] {
            let help = command
                .find_subcommand_mut(sub)
                .unwrap()
                .render_long_help()
                .to_string();
            for offer in ["instead of the brief's proquints", "a new one takes it"] {
                assert!(!help.contains(offer), "{sub}: {help}");
            }
        }
    }

    #[test]
    fn permanent_cli_has_no_scope_or_branch_selector() {
        let command = Cli::command();
        for forbidden in ["scope", "branch", "branch_id"] {
            assert!(!command
                .get_arguments()
                .any(|argument| argument.get_id() == forbidden));
        }
    }
}
