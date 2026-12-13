//! Shell syntax and local wall-clock parsing for Orient.
use super::{NewsForm, Orient, ShowOptions, WaitOptions, WakeOptions, WakePairsOptions};
use anyhow::{anyhow, bail, Context, Result};
use chrono::{
    DateTime, Duration as ChronoDuration, Local, LocalResult, NaiveDateTime, NaiveTime, TimeZone,
};
use clap::{CommandFactory, Parser, Subcommand};
use std::ffi::OsString;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};
use triblespace::core::collection::records::CollectionHandle;
use triblespace::prelude::Id;

#[path = "callback.rs"]
pub(super) mod callback;

#[derive(Parser)]
#[command(
    version = crate::GIT_VERSION,
    name = "orient",
    about = "Orient the agent with local swarm health, recent messages and goals"
)]
pub struct Cli {
    /// Path to the pile file to use
    #[arg(long, env = "PILE")]
    pile: PathBuf,
    /// Contact/routing selector for directed news (Relations label or
    /// 32-char hex ID). Receipt history belongs to the signing zooid's key,
    /// not to this selector.
    ///
    /// Directed news for a persona: messages and mail to it or its groups;
    /// Goals and notes that `@`-mention it or a group it belongs to;
    /// other people's status changes and notes on goals tagged with its own
    /// label (assignment); Teams, Discord and
    /// health news. Group-name tags are topics, and writing on a goal does
    /// not subscribe you to it. Your own actions never wake you.
    #[arg(long, env = "PERSONA")]
    persona: Option<String>,
    /// Zooid identity and durable signing key. Defaults to the pile-adjacent key.
    #[arg(long, env = "TRIBLESPACE_KEY")]
    key: Option<PathBuf>,
    #[command(flatten)]
    workspace: crate::cli_workspace::WorkspaceArgs,
    /// Explicit role IDs and descriptor handles as a JSON object. Unlisted roles remain unavailable.
    #[arg(long, global = true, conflicts_with = "workspace", value_name = "JSON")]
    collection_routes: Option<String>,
    /// Maximum age of a current local health report, in seconds (reader policy).
    #[arg(
        long,
        global = true,
        env = "TRIBLESPACE_HEALTH_MAX_AGE_SECS",
        default_value_t = crate::schemas::swarm_health::DEFAULT_MAX_AGE.as_secs(),
        value_name = "SECONDS"
    )]
    health_max_age: u64,
    /// Exact admitted metrics descriptor containing native service events.
    /// Optional: no metrics root is created or inferred when absent.
    /// Without workspace selection, falls back to
    /// TRIBLESPACE_ORIENT_SERVICE_EVENTS_COLLECTION. With workspace selection,
    /// this flag is unsupported and the inherited environment value is ignored.
    #[arg(long, global = true, value_name = "COLLECTION")]
    service_events_collection: Option<String>,
    #[command(subcommand)]
    command: Option<Command>,
}

/// The orientation modes, and which is for what (operator, 2026-07-28 — stated
/// after a window inferred it wrong from the fact that `show` is the cheap one):
///
/// - `wake`  — **session start, after a compaction.** The whole self: memory
///   cover + cover-tagged beliefs + goals. Deliberately large; the point is
///   wholeness, not efficiency, so it is read whole. `wake --pairs` prints the
///   same selection as command/result pairs for a harness that wakes a model
///   from commands it could have issued (`memory <range>` or `memory <id>`,
///   `knowledge show <id>`, `orient goals ...`), never a pasted document.
/// - `goals` — the Goals and Horizons sections of `wake`, alone.
/// - `show`  — a general overview mid-session, for "what's up right now".
///   **Neither memories nor knowledge entries belong here** — it is a situation
///   snapshot, not a self. Keeping it cheap is what makes it runnable often.
/// - `wait`  — blocking. Things you might want to deal with, so it wakes you
///   out of idling. Terse by design: the reasons plus what changed.
/// - `poll`  — the same content as `wait`, returned immediately. For per-turn
///   hooks that cannot block.
/// - `daemon` — one persistent observer, delivering complete reports through
///   an executable callback instead of stdout or per-turn hooks.
///
/// The distinction that is easy to get backwards: `wake` and `show` are not
/// long and short versions of one thing. `wake` answers "who am I", `show`
/// answers "what is happening" — which is why the belief set lives in one and
/// is out of place in the other however cheap it would be to add.
///
/// These modes eagerly maintain their inputs when the existing signer has
/// derived WRITE authority, then query one immutable observation. Other
/// readers attach the resident targets without acquiring new authority.
/// Background maintenance remains useful, but is not the freshness boundary
/// for an authorized foreground read. Accepted output publishes Presented
/// receipt COMMITs; `--peek` performs upkeep but never records presentation.
#[derive(Subcommand)]
enum Command {
    /// Mid-session overview, with resident local swarm health first (no memories, no knowledge)
    Show {
        /// Max local messages to show
        #[arg(long, default_value_t = 10)]
        message_limit: usize,
        /// Max doing goals to show
        #[arg(long, default_value_t = 5)]
        doing_limit: usize,
        /// Max todo goals to show
        #[arg(long, default_value_t = 5)]
        todo_limit: usize,
    },
    /// Recall the journal, read knowledge and show current goals.
    ///
    /// With `--pairs`, the same selection as JSON lines, one
    /// `{"command": ..., "output": ...}` object per line (a memory recall also
    /// carries `"range": "<from>..<to>"`, the memory's range as the cover
    /// prints it, for the harness's own bookkeeping: a `memory <id>` recall
    /// prints no time; and a leading run of recalls carries `"sealed": true`
    /// and `"sealed_level": <u32>`, those that stand in finished pieces of the
    /// cover, where larger levels are older/coarser buckets and `0` is the
    /// youngest finished bucket, non-increasing in oldest-first order), for a
    /// harness that
    /// wakes a model from commands rather than a pasted document: first one
    /// recall per cover entry, `memory <from>..<to>` when memory's range lookup
    /// selects exactly that memory and `memory <id>` otherwise (always for a
    /// point). The Knowledge pairs read the cover-tagged beliefs with
    /// `knowledge show <id>` (or `--exact` for a fork); with `--about` the
    /// selected topic revisions not already among them follow, with `knowledge
    /// show --exact <id>`. Both forms end with one `orient goals
    /// --doing-limit N --todo-limit M`. Each `output` is exactly what its
    /// command prints to stdout when run against the same pile; for an image
    /// memory it is the placeholder line of the cover text, without the image.
    /// Without a topic or a preferred author, the memory selection is exactly
    /// `memory context --chars N --chunk-overhead K`. Pair wakes never record
    /// presentation. Memory diagnostics go to stderr.
    Wake {
        /// Character budget for the journal and, with --about, selected Knowledge
        /// readings. Standing beliefs, goals and diagnostics render
        /// separately. A smaller budget gives a coarser recollection.
        #[arg(long, default_value_t = super::WAKE_CHARS)]
        chars: usize,
        /// Max doing goals to show
        #[arg(long, default_value_t = 5)]
        doing_limit: usize,
        /// Max todo goals to show
        #[arg(long, default_value_t = 5)]
        todo_limit: usize,
        /// Print the wake as command/result JSON lines instead of a report
        #[arg(long)]
        pairs: bool,
        /// Preserve Memory text bytes with `memory raw <full-id>` pairs.
        /// Image recalls remain text placeholders, not raw image payloads.
        #[arg(long, requires = "pairs")]
        raw_memory: bool,
        /// Characters the consumer adds around each selected memory (its recall
        /// command), charged by the memory selection as `memory context
        /// --chunk-overhead` charges it. Only with `--pairs`.
        #[arg(long, default_value_t = 0, requires = "pairs")]
        chunk_overhead: usize,
        /// Select Knowledge readings for a task, beside the memory budget and at most
        /// 40,000 characters or half of it. The cover
        /// tag is a ranking prior. An empty topic selects general readings.
        /// The cover-tagged beliefs render with or without this argument, and
        /// readings skip what already stands.
        /// Prefer matching recollections when memories cover the same span.
        /// Shares a semantic query across the available WeMM indexes, with lexical fallback.
        #[arg(long)]
        about: Option<String>,
        /// Accepted for callers that still pass it (Drive): a tinted wake keeps
        /// the standing beliefs anyway.
        #[arg(long, requires = "pairs")]
        keep_standing_beliefs: bool,
        /// Prefer this exact writing persona in a successor wake. Used only
        /// for ranking recall. Supply its full Relations ID as 32 hex digits.
        #[arg(long, requires = "pairs", value_name = "PERSON_ID", value_parser = |input: &str| {
            Id::from_hex(input).ok_or("expected one full nonzero 32-hex Relations ID")
        })]
        preferred_author: Option<Id>,
        /// Bring this persona's own recollections forward: its Relations label
        /// or 32-hex ID, resolved as `--persona` is and given to the same
        /// ranking as `--preferred-author`. The shared cover stays; nothing is
        /// recorded and no workspace is chosen by it. With `--preferred-author`
        /// both must name the same person.
        #[arg(long = "for", value_name = "PERSONA")]
        recipient: Option<String>,
    },
    /// The Goals section of `orient wake`: priority-ranked doing and todo
    /// goals, then every not-done `horizon` goal, longest unmoved first.
    /// Never records presentation.
    Goals {
        /// Max doing goals to show
        #[arg(long, default_value_t = 5)]
        doing_limit: usize,
        /// Max todo goals to show
        #[arg(long, default_value_t = 5)]
        todo_limit: usize,
    },
    /// Wait for directed news, an actionable local health alert, or a stale report
    ///
    /// Goals news is addressed, not subscribed: an `@label` mention of the
    /// persona or of a group it belongs to, or a change by someone else on a
    /// goal tagged with the persona's own label. See `--persona`.
    Wait {
        #[command(subcommand)]
        target: Option<WaitTarget>,
        /// Poll interval for the append-only pile growth gate
        #[arg(long, default_value_t = 1000)]
        poll_ms: u64,
        /// Never exit: print each batch of news as it comes and wait again,
        /// stdout flushed after every batch, so the output IS the news
        /// stream. One line per item, every body whole (`<sender>: <text>`,
        /// `[voice|text] <speaker>: <text>`), no `News:` reasons or detail
        /// blocks. What counts as news and when it is recorded as presented
        /// are exactly those of repeated `wait` calls; diagnostics go to
        /// stderr. A `for`/`until` target bounds the stream instead of
        /// ending it at the first batch. Ends on SIGINT/SIGTERM, or when
        /// stdout closes (that batch is then not recorded as presented).
        #[arg(long)]
        stream: bool,
        /// Directory of the per-persona owner lock and delivery ledger
        /// (default $XDG_STATE_HOME/orient, else ~/.local/state/orient). A
        /// `--stream` is an owner: it takes the same lock as `daemon` and a
        /// bound delivery, and is refused while another owner holds it.
        #[arg(long, env = "TRIBLESPACE_ORIENT_OWNER_DIR", value_name = "DIR")]
        owner_dir: Option<PathBuf>,
    },
    /// Keep the pile open and deliver each news report to one executable's stdin.
    /// Callback success records presentation, not completion of the reported work.
    Daemon {
        /// Delivery executable, invoked directly without a shell
        #[arg(long, value_name = "EXECUTABLE")]
        callback: PathBuf,
        /// Literal argument to the callback (repeat; use = for arguments starting with -)
        #[arg(long = "callback-arg", value_name = "ARG")]
        callback_args: Vec<OsString>,
        /// Maximum time for each callback, including writing its input
        #[arg(long, default_value = "30s", value_parser = parse_positive_duration)]
        callback_timeout: Duration,
        /// Trust callback exit 75 as known-not-submitted and retry this report.
        #[arg(long)]
        retry_known_not_submitted: bool,
        /// Stop observing after this duration (otherwise run until interrupted)
        #[arg(long, value_parser = parse_positive_duration)]
        run_for: Option<Duration>,
        /// Poll interval for the append-only pile growth gate
        #[arg(long, default_value_t = 1000)]
        poll_ms: u64,
        /// Directory of the per-persona owner lock (default
        /// $XDG_STATE_HOME/orient, else ~/.local/state/orient). A second owner
        /// of the same persona and pile is refused before it observes anything.
        #[arg(long, env = "TRIBLESPACE_ORIENT_OWNER_DIR", value_name = "DIR")]
        owner_dir: Option<PathBuf>,
    },
    /// Non-blocking news check for per-turn hooks: if there are unpresented
    /// directed events, print the same terse report `wait` prints (News:
    /// reasons + new message bodies), then record those exact events as
    /// presented; otherwise print nothing and exit 0
    Poll {
        /// Print news WITHOUT recording it as presented. For harnesses that
        /// fire hooks identically
        /// for root and subagents (e.g. Codex, openai/codex#16226): a
        /// peeking hook can never consume the root watcher's receipt
        /// history from a worker turn. Peek may re-print the same news on
        /// consecutive turns until the watcher fires or messages are
        /// acked — lossless by design; acks are the real handled-marker.
        #[arg(long)]
        peek: bool,
    },
    /// Mark every attention event currently visible to this routing selector
    /// in the signing zooid's receipt history. This is an explicit subscription
    /// baseline for operators who do not want existing backlog reported.
    Baseline,
    /// Import resident legacy receipt facts into this key's private history.
    /// Keeps existing IDs and timestamps; does not baseline unseen events or
    /// maintain either projection.
    ImportReceipts {
        /// Exact legacy routing selector (Relations label or 32-char hex ID).
        /// Required explicitly here; neither PERSONA nor the top-level
        /// --persona supplies the historical ownership choice.
        #[arg(long, value_name = "LEGACY_SELECTOR")]
        persona: String,
    },
    /// When one persona's zooid moves to another host: write the receipts that
    /// count for it here to FILE, each scoped to it, for `adopt-receipts` with
    /// the other host's key, and print the file's digest for it. Run after the
    /// moving run has ended: that is yours to check (`zooid show`). This only
    /// refuses while an owner here holds the persona's owner lock, or its
    /// delivery ledger here holds an offered delivery.
    /// Receipts naming nobody counted for every persona here; in the export
    /// they name only this one. No receipt here changes and no unseen event
    /// is marked; it may bring the receipt projection forward and creates the
    /// owner lock file if it was missing. FILE is a SimpleArchive and must
    /// not exist.
    ExportReceipts {
        /// The moving persona (Relations label or 32-char hex ID). Required
        /// explicitly; PERSONA and the top-level --persona do not supply it.
        #[arg(long, value_name = "SELECTOR")]
        persona: String,
        /// The directory where this host's owner of the persona keeps its
        /// owner lock and delivery ledger; it must exist. For an Erlkönig
        /// node, `<data-dir>/orient` of that node. Required explicitly: a
        /// default or mistyped directory holds no lock and no ledger.
        #[arg(long, value_name = "DIR")]
        owner_dir: PathBuf,
        /// The persona has no delivery ledger in --owner-dir because no
        /// claimed owner on this host ever delivered for it. Without this, a
        /// missing ledger is refused.
        #[arg(long)]
        no_delivery_ledger: bool,
        /// Where to write the export (created with mode 0600).
        file: PathBuf,
    },
    /// Record an `export-receipts` FILE for the same persona in this key's
    /// receipt root, so the moved zooid is not shown again what it was shown
    /// on the old host. Refuses a file whose digest isn't the one the export
    /// printed, and one holding anything but this persona's receipts. It never
    /// baselines: an event that arrived after the export is still news.
    /// Repeating it records nothing.
    AdoptReceipts {
        /// The moving persona (Relations label or 32-char hex ID), as exported.
        #[arg(long, value_name = "SELECTOR")]
        persona: String,
        /// The digest `export-receipts` printed on the exporting host, carried
        /// here separately (for example read over ssh). The file is adopted
        /// only if its bytes have exactly this digest.
        #[arg(long, value_name = "HEX")]
        digest: String,
        /// The export to adopt.
        file: PathBuf,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub(super) enum WaitTarget {
    /// Wait for a duration (e.g. 30s, 15m, 9h)
    For {
        /// Duration to wait
        duration: String,
    },
    /// Wait until a specific time (e.g. 09:00, 9am, or 2026-02-13T09:00:00+01:00)
    Until {
        /// Time to wake up
        when: String,
    },
}

fn parse_positive_duration(raw: &str) -> Result<Duration, String> {
    let value = humantime::parse_duration(raw).map_err(|error| error.to_string())?;
    if value.is_zero() {
        return Err("duration must be greater than zero".into());
    }
    Ok(value)
}

fn parse_service_events_collection(raw: &str) -> Result<CollectionHandle, String> {
    let raw = raw.strip_prefix("blake3:").unwrap_or(raw);
    let mut bytes = [0_u8; 32];
    hex::decode_to_slice(raw, &mut bytes).map_err(|_| {
        "service-events collection must be one exact 64-digit hexadecimal descriptor handle"
            .to_owned()
    })?;
    Ok(triblespace::prelude::Inline::new(bytes))
}

fn cli_service_events_collection(
    workspace_selected: bool,
    explicit: Option<&str>,
) -> Result<Option<CollectionHandle>> {
    if workspace_selected {
        if explicit.is_some() {
            bail!("--service-events-collection is unsupported with workspace selection: service events are node telemetry, not a workspace role");
        }
        return Ok(None);
    }
    // Read this manually, after selection is known: Clap must not parse an
    // inherited node-telemetry handle for a workspace-selected invocation.
    let raw = match explicit {
        Some(raw) => Some(raw.to_owned()),
        None => match std::env::var("TRIBLESPACE_ORIENT_SERVICE_EVENTS_COLLECTION") {
            Ok(raw) => Some(raw),
            Err(std::env::VarError::NotPresent) => None,
            Err(std::env::VarError::NotUnicode(_)) => {
                bail!("TRIBLESPACE_ORIENT_SERVICE_EVENTS_COLLECTION is not valid UTF-8")
            }
        },
    };
    raw.as_deref()
        .map(parse_service_events_collection)
        .transpose()
        .map_err(anyhow::Error::msg)
}

pub(super) fn parse_wait_target(target: Option<&WaitTarget>) -> Result<Option<Duration>> {
    let Some(target) = target else {
        return Ok(None);
    };
    match target {
        WaitTarget::For { duration } => {
            let duration = duration.trim();
            if duration.is_empty() {
                bail!("wait for requires a duration (e.g. 30s, 15m, 9h)");
            }
            let parsed = humantime::parse_duration(duration)
                .map_err(|e| anyhow!("invalid wait duration '{duration}': {e}"))?;
            if parsed.is_zero() {
                bail!("wait duration must be greater than zero");
            }
            Ok(Some(parsed))
        }
        WaitTarget::Until { when } => {
            let (parsed, _) = parse_until_spec(when)?;
            Ok(Some(parsed))
        }
    }
}

fn parse_until_spec(raw: &str) -> Result<(Duration, DateTime<Local>)> {
    let when = raw.trim();
    if when.is_empty() {
        bail!("wait until requires a time (e.g. 09:00, 9am, 2026-02-13T09:00:00+01:00)");
    }

    if let Ok(system_time) = humantime::parse_rfc3339_weak(when) {
        let target_local = DateTime::<Local>::from(system_time);
        let timeout = system_time
            .duration_since(SystemTime::now())
            .unwrap_or(Duration::ZERO);
        return Ok((timeout, target_local));
    }

    if let Some(local_datetime) = parse_local_datetime_spec(when)? {
        let timeout = chrono_duration_to_std(local_datetime.signed_duration_since(Local::now()));
        return Ok((timeout, local_datetime));
    }

    if let Some(local_time) = parse_local_time_spec(when) {
        let now = Local::now();
        let mut target_naive = now.date_naive().and_time(local_time);
        let mut target_local = localize_naive_datetime(target_naive)?;
        if target_local <= now {
            target_naive += ChronoDuration::days(1);
            target_local = localize_naive_datetime(target_naive)?;
        }
        let timeout = chrono_duration_to_std(target_local.signed_duration_since(now));
        return Ok((timeout, target_local));
    }

    bail!(
        "invalid wait until value '{when}'. Use HH:MM, 9am, local datetime, or RFC3339 timestamp"
    );
}

fn parse_local_datetime_spec(raw: &str) -> Result<Option<DateTime<Local>>> {
    for fmt in [
        "%Y-%m-%d %H:%M",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%dT%H:%M:%S",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(raw, fmt) {
            return Ok(Some(localize_naive_datetime(naive)?));
        }
    }
    Ok(None)
}

fn parse_local_time_spec(raw: &str) -> Option<NaiveTime> {
    for fmt in [
        "%H:%M", "%H:%M:%S", "%I:%M %P", "%I:%M%P", "%I %P", "%I%P", "%I:%M %p", "%I:%M%p",
        "%I %p", "%I%p",
    ] {
        if let Ok(time) = NaiveTime::parse_from_str(raw, fmt) {
            return Some(time);
        }
    }
    None
}

fn localize_naive_datetime(naive: NaiveDateTime) -> Result<DateTime<Local>> {
    match Local.from_local_datetime(&naive) {
        LocalResult::Single(dt) => Ok(dt),
        LocalResult::Ambiguous(a, b) => Ok(if a <= b { a } else { b }),
        LocalResult::None => bail!(
            "local time '{}' does not exist (likely DST transition)",
            naive.format("%Y-%m-%d %H:%M:%S")
        ),
    }
}

fn chrono_duration_to_std(duration: ChronoDuration) -> Duration {
    if duration <= ChronoDuration::zero() {
        Duration::ZERO
    } else {
        duration.to_std().unwrap_or(Duration::MAX)
    }
}

/// The writer a wake prefers: `--for`'s persona, resolved as `--persona` is,
/// or the `--preferred-author` ID installed callers pass. Both may be given
/// when they name the same person.
fn wake_author(
    orient: &Orient,
    recipient: Option<&str>,
    explicit: Option<Id>,
) -> Result<Option<Id>> {
    let Some(recipient) = recipient else {
        return Ok(explicit);
    };
    let resolved = orient.resolve_persona(recipient)?;
    match explicit {
        Some(explicit) if explicit != resolved => bail!(
            "--for {recipient} names {resolved:x}, but --preferred-author names {explicit:x}; \
             give one of them, or both naming the same person"
        ),
        _ => Ok(Some(resolved)),
    }
}

pub fn execute(cli: Cli, out: &mut crate::out::Out<'_>) -> Result<()> {
    let Some(command) = cli.command else {
        out.line(Cli::command().render_help().to_string())?;
        return Ok(());
    };
    let service_events_collection = cli_service_events_collection(
        cli.workspace.workspace.is_some() || cli.collection_routes.is_some(),
        cli.service_events_collection.as_deref(),
    )?;
    let mut storage = cli.workspace.storage(cli.pile, cli.key)?;
    if let Some(raw) = cli.collection_routes {
        let map: std::collections::BTreeMap<String, String> =
            serde_json::from_str(&raw).context("decode explicit collection routes")?;
        let routes = map
            .into_iter()
            .map(|(role, root)| {
                let scope =
                    crate::cli_workspace::parse_revision(&role).map_err(anyhow::Error::msg)?;
                let mut digest = [0_u8; 32];
                hex::decode_to_slice(&root, &mut digest)
                    .context("parse explicit collection descriptor")?;
                Ok((scope, triblespace::prelude::Inline::new(digest)))
            })
            .collect::<Result<_>>()?;
        storage = storage.with_collections(routes);
    }
    let mut orient =
        Orient::with_storage(storage).with_health_max_age(Duration::from_secs(cli.health_max_age));
    if let Some(collection) = service_events_collection {
        orient = orient.with_service_events_collection(collection);
    }
    match command {
        Command::Show {
            message_limit,
            doing_limit,
            todo_limit,
        } => orient.show(
            cli.persona.as_deref(),
            &ShowOptions {
                message_limit,
                doing_limit,
                todo_limit,
                evaluate_habits: true,
            },
            out,
        ),
        Command::Wake {
            chars,
            doing_limit,
            todo_limit,
            pairs: true,
            raw_memory,
            chunk_overhead,
            about,
            keep_standing_beliefs,
            preferred_author,
            recipient,
        } => {
            let preferred_author = wake_author(&orient, recipient.as_deref(), preferred_author)?;
            // Diagnostics are about the memory selection, not part of any
            // pair, and stdout carries nothing but the pairs.
            let diagnostics = orient.wake_pairs(
                &WakePairsOptions {
                    chars,
                    chunk_overhead,
                    raw_memory,
                    doing_limit,
                    todo_limit,
                    about,
                    keep_standing_beliefs,
                    preferred_author,
                },
                out,
            )?;
            for diagnostic in diagnostics {
                eprintln!("{diagnostic}");
            }
            Ok(())
        }
        Command::Goals {
            doing_limit,
            todo_limit,
        } => orient.goals(doing_limit, todo_limit, out),
        Command::Wake {
            chars,
            doing_limit,
            todo_limit,
            pairs: false,
            about,
            recipient,
            ..
        } => {
            let preferred_author = wake_author(&orient, recipient.as_deref(), None)?;
            orient.wake(
                cli.persona.as_deref(),
                &WakeOptions {
                    chars,
                    doing_limit,
                    todo_limit,
                    tint: about.map(|about| orient.topic(&about, chars)),
                    preferred_author,
                },
                out,
            )
        }
        Command::Poll { peek } => {
            let persona = cli.persona.as_deref().ok_or_else(|| {
                anyhow!("poll requires a persona (pass --persona <label-or-hex> or set $PERSONA)")
            })?;
            if !peek {
                super::delivery::refuse_if_held_here(&orient, persona)?;
            }
            orient.poll(persona, peek, out)
        }
        Command::Baseline => {
            let persona = cli.persona.as_deref().ok_or_else(|| {
                anyhow!(
                    "baseline requires a persona (pass --persona <label-or-hex> or set $PERSONA)"
                )
            })?;
            let receipt = orient.baseline(persona)?;
            out.line(format!(
                "Baselined {} current attention event(s) for {persona}.",
                receipt.events
            ))
        }
        Command::ImportReceipts { persona } => {
            let events = orient.import_receipts(&persona)?;
            out.line(format!(
                "Imported {events} distinct resident legacy event(s) for {persona} into this key's receipt source. Projection maintenance remains separate."
            ))
        }
        Command::ExportReceipts {
            persona,
            owner_dir,
            no_delivery_ledger,
            file,
        } => {
            out.line(format!(
                "Checking the owner lock and delivery ledger in {} for pile {}.",
                owner_dir.display(),
                orient.pile_path().display()
            ))?;
            let export = orient.export_receipts(&persona, &owner_dir, !no_delivery_ledger)?;
            let digest = write_new(&file, &export.facts)?;
            if let Some(lag) = &export.lag {
                out.line(format!(
                    "Warning: the receipt projection could not be brought forward ({lag}). Receipts recorded since its last upkeep are not in this export, so their events may be shown again after the move."
                ))?;
            }
            if export.ambiguous > 0 {
                out.line(format!(
                    "Warning: left out {} receipt(s) whose shape is ambiguous (several events, habits or instants on one receipt). Their events may be shown again after the move.",
                    export.ambiguous
                ))?;
            }
            if export.events + export.due == 0 {
                out.line(format!(
                    "Warning: this export holds no receipts for {:x}. Adopting it records nothing, and the persona will be shown its old news again on the new host.",
                    export.persona
                ))?;
            }
            out.line(format!(
                "Exported {} event and {} due receipt(s) for {:x} to {}. {} of them named nobody here and now name only this persona.",
                export.events,
                export.due,
                export.persona,
                file.display(),
                export.unscoped
            ))?;
            out.line(format!(
                "Digest: {digest}. Carry it to the new host separately and pass it to adopt-receipts --digest."
            ))?;
            out.line(
                "This checked offered deliveries and the owner lock on this host only; that the moving run has ended is for you to check.",
            )
        }
        Command::AdoptReceipts {
            persona,
            digest,
            file,
        } => {
            let facts = read_export(&file, &digest)?;
            let adopted = orient.adopt_receipts(&persona, &facts)?;
            if adopted.events + adopted.due == 0 {
                out.line(format!(
                    "Warning: {} holds no receipts. Nothing was recorded, and {persona} will be shown its old news again here.",
                    file.display()
                ))?;
            }
            out.line(format!(
                "Adopted {} event and {} due receipt(s) for {persona} from {}: {} added to this key's receipt root, {} already there.",
                adopted.events,
                adopted.due,
                file.display(),
                adopted.added,
                adopted.already
            ))
        }
        Command::Wait {
            target,
            poll_ms,
            stream: false,
            owner_dir,
        } => {
            let persona = cli.persona.as_deref().ok_or_else(|| {
                anyhow!("wait requires a persona (pass --persona <label-or-hex> or set $PERSONA)")
            })?;
            let owner_dir = match owner_dir {
                Some(dir) => dir,
                None => super::delivery::default_owner_dir()?,
            };
            super::delivery::refuse_if_held_in(&orient, persona, &owner_dir)?;
            orient.wait(
                persona,
                &WaitOptions {
                    timeout: parse_wait_target(target.as_ref())?,
                    poll_interval: Duration::from_millis(poll_ms.max(1)),
                    form: NewsForm::Report,
                    evaluate_habits: true,
                    habit_root: None,
                },
                out,
            )
        }
        Command::Wait {
            target,
            poll_ms,
            stream: true,
            owner_dir,
        } => {
            let persona = cli.persona.as_deref().ok_or_else(|| {
                anyhow!("wait requires a persona (pass --persona <label-or-hex> or set $PERSONA)")
            })?;
            // The daemon's one continuous observation, writing each report
            // to stdout instead of a callback: the same state machine that
            // repeated one-shot waits run, without re-opening the pile.
            // A maintenance note is not news: the frontend delivers it as a
            // note, never as a line of the stream. A stream is an owner: it
            // holds the persona's owner lock for as long as it runs.
            let owner_dir = match owner_dir {
                Some(dir) => dir,
                None => super::delivery::default_owner_dir()?,
            };
            super::delivery::run_stream_owner(
                &orient,
                persona,
                &WaitOptions {
                    timeout: parse_wait_target(target.as_ref())?,
                    poll_interval: Duration::from_millis(poll_ms.max(1)),
                    form: NewsForm::Stream,
                    evaluate_habits: true,
                    habit_root: None,
                },
                &owner_dir,
                out,
            )
        }
        Command::Daemon {
            callback,
            callback_args,
            callback_timeout,
            retry_known_not_submitted,
            run_for,
            poll_ms,
            owner_dir,
        } => {
            let persona = cli.persona.as_deref().ok_or_else(|| {
                anyhow!("daemon requires a persona (pass --persona <label-or-hex> or set $PERSONA)")
            })?;
            let owner_dir = match owner_dir {
                Some(dir) => dir,
                None => super::delivery::default_owner_dir()?,
            };
            super::delivery::run_callback_owner(
                &orient,
                persona,
                &super::delivery::Callback {
                    executable: callback,
                    args: callback_args,
                    timeout: callback_timeout,
                    retry_known_not_submitted,
                },
                &super::delivery::OwnerOptions {
                    poll_interval: Duration::from_millis(poll_ms.max(1)),
                    run_for,
                    evaluate_habits: true,
                    habit_root: None,
                },
                &owner_dir,
                super::delivery::OwnerStop::Signals,
            )
            .map(drop)
        }
    }
}

/// Write a receipt export as SimpleArchive bytes, never over an existing
/// file, and return its digest: the handle `adopt-receipts --digest` checks.
fn write_new(file: &std::path::Path, facts: &triblespace::prelude::TribleSet) -> Result<String> {
    use std::io::Write;
    use triblespace::core::blob::{encodings::simplearchive::SimpleArchive, Blob, IntoBlob};
    let blob: Blob<SimpleArchive> = facts.clone().to_blob();
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    // Private from the start, whatever the caller's umask.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut handle = options
        .open(file)
        .with_context(|| format!("create receipt export {}", file.display()))?;
    handle
        .write_all(&blob.bytes)
        .and_then(|()| handle.sync_all())
        .with_context(|| format!("write receipt export {}", file.display()))?;
    Ok(hex::encode(blob.get_handle().raw))
}

/// Read an export, but only if its bytes are exactly the ones the exporting
/// host reported: a valid archive alone proves nothing about where it came
/// from, and invented receipts would suppress real news.
fn read_export(file: &std::path::Path, digest: &str) -> Result<triblespace::prelude::TribleSet> {
    use triblespace::core::blob::{encodings::simplearchive::SimpleArchive, Blob, TryFromBlob};
    let bytes = std::fs::read(file).with_context(|| format!("read {}", file.display()))?;
    let blob: Blob<SimpleArchive> = Blob::new(anybytes::Bytes::from(bytes));
    let found = hex::encode(blob.get_handle().raw);
    if !found.eq_ignore_ascii_case(digest.trim()) {
        bail!(
            "{} has digest {found}, not the {} the export reported: not adopting it",
            file.display(),
            digest.trim()
        );
    }
    triblespace::prelude::TribleSet::try_from_blob(blob)
        .map_err(|error| anyhow!("{} is not a receipt export: {error:?}", file.display()))
}

pub fn run() -> Result<()> {
    let cli = Cli::parse();
    if cli.command.is_none() {
        Cli::command().print_help()?;
        println!();
        return Ok(());
    }
    crate::cli::with_output("orient", |out| execute(cli, out))
}

pub(super) fn prepare_daemon_report(text: &str, prepared: hifitime::Epoch) -> Result<String> {
    let seconds = prepared.to_unix_seconds();
    if !seconds.is_finite() || seconds < i64::MIN as f64 || seconds > i64::MAX as f64 {
        bail!("Orient report preparation time is outside the UTC display range");
    }
    let stamp = chrono::Utc
        .timestamp_opt(seconds.floor() as i64, 0)
        .single()
        .ok_or_else(|| {
            anyhow!("Orient report preparation time is outside the UTC display range")
        })?;
    Ok(format!(
        "Orient report prepared at {} UTC; delivery may be delayed.\n\n{text}",
        stamp.format("%Y-%m-%dT%H:%M:%S")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wake_author_requires_pairs_and_a_full_person_id() {
        let parses = |arguments: &[&str]| {
            Cli::try_parse_from(["orient", "--pile", "p", "wake"].iter().chain(arguments)).is_ok()
        };
        let author = format!("{:x}", *triblespace::prelude::ufoid());
        assert!(parses(&[
            "--pairs",
            "--raw-memory",
            "--preferred-author",
            &author
        ]));
        assert!(!parses(&["--preferred-author", &author]));
        assert!(!parses(&[
            "--pairs",
            "--preferred-author",
            "a-persona-label"
        ]));
        assert!(!parses(&["--pairs", "--preferred-author", &"0".repeat(32)]));
        assert!(!parses(&["--keep-standing-beliefs"]));
    }

    #[test]
    fn service_events_environment_policy_is_process_isolated() {
        let revision = format!("{:X}", triblespace::prelude::genid().id);
        let valid = "01".repeat(32);
        let mut cases = vec![
            "absent", "valid", "invalid", "empty", "override", "explicit", "help",
        ];
        #[cfg(unix)]
        cases.push("nonunicode");
        for selector in ["legacy", "flag", "environment"] {
            for case in &cases {
                let mut child = std::process::Command::new(std::env::current_exe().unwrap());
                child
                    .args([
                        "--exact",
                        "orient::cli::tests::service_events_environment_child",
                        "--nocapture",
                    ])
                    .env("FACULTIES_ORIENT_TELEMETRY_TEST_CASE", case)
                    .env("FACULTIES_ORIENT_TELEMETRY_TEST_SELECTOR", selector)
                    .env("FACULTIES_ORIENT_TELEMETRY_TEST_REVISION", &revision);
                for name in [
                    "PILE",
                    "PERSONA",
                    "TRIBLESPACE_KEY",
                    "TRIBLESPACE_HEALTH_MAX_AGE_SECS",
                    "FACULTIES_WORKSPACE",
                    "TRIBLESPACE_ORIENT_SERVICE_EVENTS_COLLECTION",
                ] {
                    child.env_remove(name);
                }
                if selector == "environment" {
                    child.env("FACULTIES_WORKSPACE", &revision);
                }
                let variable = "TRIBLESPACE_ORIENT_SERVICE_EVENTS_COLLECTION";
                match *case {
                    "valid" => {
                        child.env(variable, &valid);
                    }
                    "invalid" | "override" | "explicit" | "help" => {
                        child.env(variable, "invalid");
                    }
                    "empty" => {
                        child.env(variable, "");
                    }
                    #[cfg(unix)]
                    "nonunicode" => {
                        use std::os::unix::ffi::OsStringExt;
                        child.env(variable, OsString::from_vec(vec![0xff]));
                    }
                    _ => {}
                }
                let result = child.output().unwrap();
                assert!(
                    result.status.success(),
                    "{selector}/{case}: {} {}",
                    String::from_utf8_lossy(&result.stdout),
                    String::from_utf8_lossy(&result.stderr)
                );
            }
        }
    }

    #[test]
    fn service_events_environment_child() {
        let Ok(case) = std::env::var("FACULTIES_ORIENT_TELEMETRY_TEST_CASE") else {
            return;
        };
        let selector = std::env::var("FACULTIES_ORIENT_TELEMETRY_TEST_SELECTOR").unwrap();
        let revision = std::env::var("FACULTIES_ORIENT_TELEMETRY_TEST_REVISION").unwrap();
        let directory = tempfile::tempdir().unwrap();
        let pile = directory.path().join("absent.pile");
        let key = directory.path().join("absent.key");
        let mut base = vec![
            "orient",
            "--pile",
            pile.to_str().unwrap(),
            "--key",
            key.to_str().unwrap(),
        ];
        if selector == "flag" {
            base.extend(["--workspace", &revision]);
        }
        let selected = selector != "legacy";
        let valid = "01".repeat(32);
        if case == "help" {
            execute(
                Cli::try_parse_from(base.clone()).unwrap(),
                &mut crate::out::Out::new(&mut |_| Ok(())),
            )
            .unwrap();
            base.push("--help");
            let error = Cli::try_parse_from(base).err().unwrap();
            assert_eq!(error.kind(), clap::error::ErrorKind::DisplayHelp);
        } else if case == "explicit" && selected {
            // Both global placements and even malformed explicit handles get
            // the policy error before any bootstrap path is opened.
            for raw in [&valid[..], "malformed"] {
                for after_command in [false, true] {
                    let mut args = base.clone();
                    if !after_command {
                        args.extend(["--service-events-collection", raw]);
                    }
                    args.push("wake");
                    if after_command {
                        args.extend(["--service-events-collection", raw]);
                    }
                    let cli = Cli::try_parse_from(args).unwrap();
                    let error =
                        execute(cli, &mut crate::out::Out::new(&mut |_| Ok(()))).unwrap_err();
                    let error = error.to_string();
                    assert!(
                        error.contains("unsupported with workspace selection"),
                        "{error}"
                    );
                    assert!(error.contains("node telemetry"), "{error}");
                }
            }
        } else {
            if case == "override" || case == "explicit" {
                base.extend(["--service-events-collection", &valid]);
            }
            base.push("wake");
            let cli = Cli::try_parse_from(base).unwrap();
            assert_eq!(cli.workspace.workspace.is_some(), selected);
            let resolved =
                cli_service_events_collection(selected, cli.service_events_collection.as_deref());
            if selected && case == "override" {
                assert!(resolved
                    .unwrap_err()
                    .to_string()
                    .contains("unsupported with workspace selection"));
            } else if selected || case == "absent" {
                assert_eq!(resolved.unwrap(), None);
            } else if matches!(case.as_str(), "valid" | "override" | "explicit") {
                assert_eq!(resolved.unwrap(), Some(CollectionHandle::new([1; 32])));
            } else {
                let error = resolved.unwrap_err().to_string();
                assert!(
                    error.contains(if case == "nonunicode" {
                        "not valid UTF-8"
                    } else {
                        "64-digit hexadecimal"
                    }),
                    "{error}"
                );
            }
        }
        assert!(!pile.exists());
        assert!(!key.exists());
    }

    #[test]
    fn workspace_selector_is_global_and_help_does_not_resolve_it() {
        let revision = triblespace::prelude::genid().id;
        let id = format!("{revision:X}");
        for args in [
            vec![
                "orient",
                "--pile",
                "/absent.pile",
                "--workspace",
                &id,
                "wake",
            ],
            vec![
                "orient",
                "--pile",
                "/absent.pile",
                "wake",
                "--workspace",
                &id,
            ],
        ] {
            assert_eq!(
                Cli::try_parse_from(args).unwrap().workspace.workspace,
                Some(revision)
            );
        }
        let cli =
            Cli::try_parse_from(["orient", "--pile", "/absent.pile", "--workspace", &id]).unwrap();
        execute(cli, &mut crate::out::Out::new(&mut |_| Ok(()))).unwrap();
        let help = Cli::try_parse_from(["orient", "--workspace", &id, "--help"])
            .err()
            .unwrap();
        assert_eq!(help.kind(), clap::error::ErrorKind::DisplayHelp);
    }

    #[test]
    fn daemon_report_discloses_preparation_time_without_refreshing_facts() {
        let report = prepare_daemon_report(
            "frozen health/habit observation\n",
            hifitime::Epoch::from_unix_seconds(1_700_000_000.0),
        )
        .unwrap();
        assert_eq!(report, "Orient report prepared at 2023-11-14T22:13:20 UTC; delivery may be delayed.\n\nfrozen health/habit observation\n");
    }

    #[test]
    fn wait_stream_is_a_flag_that_keeps_an_optional_bound() {
        let cli = Cli::try_parse_from([
            "orient",
            "--pile",
            "unused.pile",
            "--persona",
            "agent",
            "wait",
            "--stream",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Wait {
                target: None,
                stream: true,
                ..
            })
        ));
        let cli = Cli::try_parse_from([
            "orient",
            "--pile",
            "unused.pile",
            "wait",
            "--stream",
            "for",
            "10s",
        ])
        .unwrap();
        let Some(Command::Wait {
            target: Some(target),
            stream: true,
            ..
        }) = cli.command
        else {
            panic!("expected a bounded stream");
        };
        assert_eq!(
            parse_wait_target(Some(&target)).unwrap(),
            Some(Duration::from_secs(10))
        );
        let cli = Cli::try_parse_from(["orient", "--pile", "unused.pile", "wait"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Wait { stream: false, .. })
        ));
    }

    #[test]
    fn daemon_requires_a_callback() {
        assert!(Cli::try_parse_from(["orient", "--pile", "unused.pile", "daemon"]).is_err());
    }

    #[test]
    fn daemon_preserves_literal_arguments_and_parses_bounds() {
        let cli = Cli::try_parse_from([
            "orient",
            "--pile",
            "unused.pile",
            "--persona",
            "agent",
            "daemon",
            "--callback",
            "/path with spaces/deliver",
            "--callback-arg=--thread",
            "--callback-arg",
            "literal $(not-a-command)",
            "--callback-timeout",
            "2s",
            "--run-for",
            "1m",
            "--poll-ms",
            "25",
        ])
        .unwrap();
        let Some(Command::Daemon {
            callback,
            callback_args,
            callback_timeout,
            retry_known_not_submitted,
            run_for,
            poll_ms,
            owner_dir: _,
        }) = cli.command
        else {
            panic!("expected daemon command");
        };
        assert_eq!(callback, PathBuf::from("/path with spaces/deliver"));
        assert_eq!(
            callback_args,
            [
                OsString::from("--thread"),
                OsString::from("literal $(not-a-command)")
            ]
        );
        assert_eq!(callback_timeout, Duration::from_secs(2));
        assert!(!retry_known_not_submitted);
        assert_eq!(run_for, Some(Duration::from_secs(60)));
        assert_eq!(poll_ms, 25);
    }

    #[test]
    fn daemon_rejects_zero_callback_or_run_duration() {
        for option in ["--callback-timeout", "--run-for"] {
            assert!(Cli::try_parse_from([
                "orient",
                "--pile",
                "unused.pile",
                "daemon",
                "--callback",
                "/bin/true",
                option,
                "0s",
            ])
            .is_err());
        }
    }

    #[test]
    fn daemon_retry_requires_the_explicit_opt_in() {
        let cli = Cli::try_parse_from([
            "orient",
            "--pile",
            "unused.pile",
            "daemon",
            "--callback",
            "/bin/true",
            "--retry-known-not-submitted",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Daemon {
                retry_known_not_submitted: true,
                ..
            })
        ));
    }

    #[test]
    fn receipt_import_requires_its_own_explicit_persona() {
        let missing = Cli::try_parse_from([
            "orient",
            "--pile",
            "unused.pile",
            "--persona",
            "ordinary-routing-selector",
            "import-receipts",
        ])
        .err()
        .expect("top-level routing selection cannot choose a legacy import");
        assert_eq!(
            missing.kind(),
            clap::error::ErrorKind::MissingRequiredArgument
        );
    }

    #[test]
    fn receipt_moves_require_their_own_explicit_persona() {
        for command in [
            vec!["export-receipts", "--owner-dir", "owners", "moved.receipts"],
            vec!["adopt-receipts", "--digest", "00", "moved.receipts"],
        ] {
            let mut args = vec![
                "orient",
                "--pile",
                "unused.pile",
                "--persona",
                "ordinary-routing-selector",
            ];
            args.extend(command);
            let missing = Cli::try_parse_from(args)
                .err()
                .expect("the routing selector cannot choose whose receipts move");
            assert_eq!(
                missing.kind(),
                clap::error::ErrorKind::MissingRequiredArgument
            );
        }
        let no_owner_dir = Cli::try_parse_from([
            "orient",
            "--pile",
            "unused.pile",
            "export-receipts",
            "--persona",
            "mover",
            "moved.receipts",
        ])
        .err()
        .expect("the owner directory is never defaulted");
        assert_eq!(
            no_owner_dir.kind(),
            clap::error::ErrorKind::MissingRequiredArgument
        );
        let cli = Cli::try_parse_from([
            "orient",
            "--pile",
            "unused.pile",
            "export-receipts",
            "--persona",
            "mover",
            "--owner-dir",
            "owners",
            "moved.receipts",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::ExportReceipts { persona, owner_dir, no_delivery_ledger: false, file })
                if persona == "mover"
                    && owner_dir == std::path::Path::new("owners")
                    && file == std::path::Path::new("moved.receipts")
        ));
    }

    #[test]
    fn a_receipt_export_is_adopted_only_with_its_digest_and_never_overwritten() {
        use triblespace::core::metadata;
        use triblespace::macros::entity;
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("moved.receipts");
        let facts = triblespace::prelude::TribleSet::from(crate::orient::receipt_fragment(
            Id::new([3; 16]).unwrap(),
            [Id::new([4; 16]).unwrap()],
            crate::clock::point_now().unwrap(),
        ));
        assert!(!facts.is_empty());
        let digest = write_new(&file, &facts).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        assert_eq!(read_export(&file, &digest).unwrap(), facts);
        assert_eq!(read_export(&file, &digest.to_uppercase()).unwrap(), facts);
        let tag = Id::new([5; 16]).unwrap();
        let other = triblespace::prelude::TribleSet::from(entity! { metadata::tag: &tag });
        assert!(write_new(&file, &other).is_err());
        assert_eq!(
            read_export(&file, &digest).unwrap(),
            facts,
            "the first export stays"
        );

        // A changed file, even a valid archive, is refused by its digest.
        let elsewhere = directory.path().join("other.receipts");
        let other_digest = write_new(&elsewhere, &other).unwrap();
        std::fs::copy(&elsewhere, &file).unwrap();
        let error = read_export(&file, &digest).unwrap_err();
        assert!(format!("{error:#}").contains("not adopting"), "{error:#}");
        assert_eq!(read_export(&file, &other_digest).unwrap(), other);
        std::fs::write(&file, b"not an archive").unwrap();
        assert!(read_export(&file, &digest).is_err());
    }

    #[test]
    fn raw_memory_flag_requires_pairs_and_leaves_default_off() {
        assert!(
            Cli::try_parse_from(["orient", "--pile", "unused.pile", "wake", "--raw-memory",])
                .is_err()
        );
        let raw = Cli::try_parse_from([
            "orient",
            "--pile",
            "unused.pile",
            "wake",
            "--pairs",
            "--raw-memory",
        ])
        .unwrap();
        assert!(matches!(
            raw.command,
            Some(Command::Wake {
                pairs: true,
                raw_memory: true,
                ..
            })
        ));
        let plain =
            Cli::try_parse_from(["orient", "--pile", "unused.pile", "wake", "--pairs"]).unwrap();
        assert!(matches!(
            plain.command,
            Some(Command::Wake {
                pairs: true,
                raw_memory: false,
                ..
            })
        ));
    }

    #[test]
    fn receipt_import_accepts_the_explicit_legacy_selector() {
        let cli = Cli::try_parse_from([
            "orient",
            "--pile",
            "unused.pile",
            "import-receipts",
            "--persona",
            "legacy-alias",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::ImportReceipts { persona }) if persona == "legacy-alias"
        ));
    }
}
