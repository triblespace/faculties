//! Goals's explicit CLI grammar, file/stdin input, and output presentation.

use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{CommandFactory, Parser, Subcommand};
use hifitime::Epoch;
use triblespace::prelude::Id;

use super::{render, AddOptions, Goals, ListOptions, NoteOptions};
use crate::out::Out;
use crate::storage::Storage;

#[derive(Parser)]
#[command(
    version = crate::GIT_VERSION,
    name = "goals",
    about = "A small TribleSpace kanban faculty",
    long_about = "A small TribleSpace kanban faculty.\n\n\
        Addressing people: an `@label` in a goal title or note (a persona label, alias \
        or Relations group name, matched case-insensitively) mentions that person or \
        every member of that group, and `orient` reports it to them once. A mention \
        starts the text or follows a non-alphanumeric character, so `ada@example.org` \
        mentions nobody; an `@label` matching nobody is warned about on stderr and the \
        write still succeeds. A title or note that BEGINS with a mention must start \
        with `@@` (`@@ada please look`), because a leading `@` reads the text from a \
        file. Tagging a goal with a persona's own label assigns it: \
        that persona hears about other people's status changes and notes on it. Group \
        names as tags are only topics, and writing on a goal subscribes nobody to it."
)]
pub struct Cli {
    #[command(flatten)]
    workspace: crate::cli_workspace::WorkspaceArgs,
    /// Path to the pile file to use
    #[arg(long, env = "PILE")]
    pile: PathBuf,
    /// Existing durable signing-key file. Reads and writes never create it.
    #[arg(long, env = "TRIBLESPACE_KEY")]
    key: Option<PathBuf>,
    /// Acting persona (relations label or 32-char hex id). When set,
    /// status, note, and priority events record who made them — the audit trail gains the
    /// actor, and `orient wait` watchers can absorb their own edits.
    #[arg(long, env = "PERSONA")]
    persona: Option<String>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Add a new goal
    Add {
        #[arg(
            help = "Goal title. Use @path for file input or @- for stdin. An `@label` inside the title mentions that persona or group."
        )]
        title: String,
        #[arg(long, default_value = "todo")]
        status: String,
        /// Parent goal id (full 32-char hex id; use `goals resolve` to look up by prefix)
        #[arg(long)]
        parent: Option<String>,
        /// Tag (repeatable). A persona's own Relations label assigns the goal
        /// to that persona; any other tag, a group name included, is a topic.
        #[arg(long)]
        tag: Vec<String>,
        #[arg(
            long,
            help = "Initial note. Use @path for file input or @- for stdin. `@label` mentions inside it are recorded."
        )]
        note: Option<String>,
    },
    /// List goals in kanban columns (hides done by default)
    List {
        /// Show done goals too
        #[arg(long)]
        all: bool,
        /// Filter by tag (repeatable, shows goals matching any)
        #[arg(long)]
        tag: Vec<String>,
        #[arg(value_name = "STATUS")]
        status: Vec<String>,
    },
    /// Print a JSON boolean: attributed move/note since a cutoff on a goal
    /// with a selected explicit current status. Missing status does not match.
    /// Does not fetch titles or note bodies.
    HasActivity {
        /// Exact nonzero 32-hex actor id (no Relations lookup)
        #[arg(long)]
        actor: String,
        /// Inclusive activity lower bound, with an explicit time scale, e.g.
        /// "2026-11-09T12:00:00 TAI"
        #[arg(long)]
        since: Epoch,
        /// Current goal status to include (repeatable)
        #[arg(long, required = true)]
        status: Vec<String>,
    },
    /// Count attributed status moves and notes per UTC day since a cutoff:
    /// one line per day (moves, notes, goals touched), then per actor with
    /// --by-actor. A measuring aid for comparing days, e.g. a quiet day
    /// without JP against a normal one. Events without an actor are not counted.
    Activity {
        /// Inclusive lower bound with an explicit time scale, e.g.
        /// "2026-11-15T00:00:00 UTC"
        #[arg(long)]
        since: Epoch,
        /// Also print one line per day and actor (exact hex id)
        #[arg(long)]
        by_actor: bool,
    },
    /// Show priority layers and explicit/child-before-parent relations
    Priorities {
        /// Show done goals too; hidden goals still contribute ordering evidence
        #[arg(long)]
        all: bool,
        /// Filter displayed goals by tag (repeatable, matching any)
        #[arg(long)]
        tag: Vec<String>,
        #[arg(value_name = "STATUS")]
        status: Vec<String>,
    },
    /// Move a goal to a new status
    Move {
        /// Full 32-char hex id
        id: String,
        status: String,
    },
    /// Add tags to an existing goal (monotone: a tag cannot be removed)
    Tag {
        /// Full 32-char hex id
        id: String,
        /// Tags to add (at least one)
        #[arg(required = true)]
        tags: Vec<String>,
    },
    /// Add a note to a goal
    Note {
        /// Full 32-char hex id
        id: String,
        #[arg(
            help = "Note text. Use @path for file input or @- for stdin. An `@label` inside the note mentions that persona or every member of that group."
        )]
        note: String,
        /// Short note tag (repeatable). A persona's own Relations label also
        /// directs the note to that persona; group names are topics (use an
        /// `@group` mention in the text to address a group).
        #[arg(long)]
        tag: Vec<String>,
        /// Opaque exact reference stored on the note (repeatable). Recognized
        /// inline `[text](faculty:hex)` links are stored automatically too.
        #[arg(long = "ref", value_name = "REFERENCE")]
        reference: Vec<String>,
        /// Existing note this note supersedes (repeatable). The edge is
        /// provenance only: Goals keeps and displays every note.
        #[arg(long, value_name = "NOTE_ID")]
        supersedes: Vec<String>,
    },
    /// Show a goal with history and notes
    Show {
        /// Full 32-char hex id
        id: String,
    },
    /// Mark a goal as more important than another
    Prioritize {
        /// The more important goal (full 32-char hex id)
        higher: String,
        /// The less important goal (full 32-char hex id)
        #[arg(long)]
        over: String,
    },
    /// Remove a priority relationship
    Deprioritize {
        /// The goal that was marked more important (full 32-char hex id)
        higher: String,
        /// The goal it was prioritized over (full 32-char hex id)
        #[arg(long)]
        over: String,
    },
    /// Resolve a hex prefix to a full 32-char goal id
    Resolve {
        /// Hex prefix to search for
        prefix: String,
    },
}

pub fn execute(cli: Cli, output: &mut Out<'_>) -> Result<()> {
    let Some(command) = cli.command else {
        return output.line(Cli::command().render_help().to_string());
    };
    let persona = cli.persona.as_deref();
    if matches!(command, Command::HasActivity { .. }) {
        return cli.workspace.scoped(cli.pile, cli.key, |storage| {
            execute_command(command, storage, persona, output)
        });
    }
    execute_command(
        command,
        cli.workspace.storage(cli.pile, cli.key)?,
        persona,
        output,
    )
}

fn execute_command(
    command: Command,
    storage: Storage,
    persona: Option<&str>,
    output: &mut Out<'_>,
) -> Result<()> {
    let goals = Goals::with_storage(storage);
    match command {
        Command::Add {
            title,
            status,
            parent,
            tag,
            note,
        } => {
            let title = crate::text_arg(&title, "goal title")?;
            let note = note
                .as_deref()
                .map(|value| crate::text_arg(value, "goal note"))
                .transpose()?;
            let receipt = goals.add(
                &title,
                AddOptions {
                    status: &status,
                    parent: parent.as_deref(),
                    tags: &tag,
                    note: note.as_deref(),
                    persona,
                },
            )?;
            render::added(&receipt, output)
        }
        Command::List { status, tag, all } => render::board(
            &goals.board(ListOptions {
                statuses: &status,
                tags: &tag,
                all,
            })?,
            output,
        ),
        Command::HasActivity {
            actor,
            since,
            status,
        } => {
            let actor = Id::from_hex(&actor).context("actor must be an exact nonzero 32-hex id")?;
            output.line(serde_json::to_string(
                &goals.has_activity(actor, since, &status)?,
            )?)
        }
        Command::Activity { since, by_actor } => {
            let mut days: std::collections::BTreeMap<
                i64,
                (usize, usize, std::collections::BTreeSet<Id>),
            > = Default::default();
            let mut actors: std::collections::BTreeMap<(i64, Id), (usize, usize)> =
                Default::default();
            for (at, actor, goal, note) in goals.activity(since)? {
                let day = (at.to_unix_seconds() / 86_400.0).floor() as i64;
                let d = days.entry(day).or_default();
                let a = actors.entry((day, actor)).or_default();
                if note {
                    d.1 += 1;
                    a.1 += 1;
                } else {
                    d.0 += 1;
                    a.0 += 1;
                }
                d.2.insert(goal);
            }
            let date = |day: i64| {
                let e = Epoch::from_unix_seconds((day * 86_400) as f64);
                let (y, m, dd, ..) = e.to_gregorian_utc();
                format!("{y:04}-{m:02}-{dd:02}")
            };
            output.line("day (UTC)   moves  notes  goals".to_string())?;
            for (day, (moves, notes, goals)) in &days {
                output.line(format!(
                    "{}  {moves:>5}  {notes:>5}  {:>5}",
                    date(*day),
                    goals.len()
                ))?;
            }
            if by_actor {
                for ((day, actor), (moves, notes)) in &actors {
                    output.line(format!(
                        "{}  {actor:x}  moves {moves}  notes {notes}",
                        date(*day)
                    ))?;
                }
            }
            Ok(())
        }
        Command::Priorities { status, tag, all } => render::board(
            &goals.priorities(ListOptions {
                statuses: &status,
                tags: &tag,
                all,
            })?,
            output,
        ),
        Command::Move { id, status } => {
            render::moved(&goals.move_goal(&id, &status, persona)?, output)
        }
        Command::Tag { id, tags } => render::tagged(&goals.tag(&id, &tags)?, output),
        Command::Note {
            id,
            note,
            tag,
            reference,
            supersedes,
        } => {
            let note = crate::text_arg(&note, "goal note")?;
            let receipt = goals.note(
                &id,
                &note,
                NoteOptions {
                    tags: &tag,
                    references: &reference,
                    supersedes: &supersedes,
                    persona,
                },
            )?;
            render::noted(&receipt, output)
        }
        Command::Show { id } => render::board(&goals.show(&id)?, output),
        Command::Prioritize { higher, over } => {
            render::prioritized(&goals.prioritize(&higher, &over, persona)?, output)
        }
        Command::Deprioritize { higher, over } => {
            render::prioritized(&goals.deprioritize(&higher, &over, persona)?, output)
        }
        Command::Resolve { prefix } => output.line(format!("{:x}", goals.resolve(&prefix)?)),
    }
}

/// Preserve the tailored CLI grammar; delivery uses the shared sensory/stdout
/// emitter only after parsing and help handling have finished.
pub fn run() -> Result<()> {
    let cli = Cli::parse();
    if cli.command.is_none() {
        Cli::command().print_help()?;
        println!();
        return Ok(());
    }
    crate::cli::with_output("goals", |output| execute(cli, output))
}
