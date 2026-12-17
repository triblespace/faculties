//! The `code` command.
//!
//! `code` is what JP named this, and it is free on this box. It is also VS
//! Code's CLI on macOS, where the release cohort installs, so the two-second
//! pre-flight before a Mac build is `command -v code`. A collision there is
//! LOUD — an agent launches an editor and it visibly fails — not silent, and the
//! rename would be mechanical: one scope id, one `collection_names` entry, one
//! `src/bin/*.rs`, one module path.

use std::path::PathBuf;

use anyhow::{bail, Result};
use clap::{CommandFactory, Parser, Subcommand};

use super::index::Tier;
use super::operations::{Code, Filter, IngestOptions, Revision};
use super::render;
use super::share::{LineRange, ShareRequest};
use super::upward::{render_structure, StructureRequest};
use crate::out::Out;

#[derive(Parser)]
#[command(
    version = crate::GIT_VERSION,
    name = "code",
    about = "A source catalogue: what exists, what uses what, and what is defined where"
)]
pub struct Cli {
    #[command(flatten)]
    workspace: crate::cli_workspace::WorkspaceArgs,
    /// Path to the pile file.
    #[arg(long, env = "PILE")]
    pile: PathBuf,
    /// Existing durable signing-key file. Reads and writes never create it.
    #[arg(long, env = "TRIBLESPACE_KEY")]
    key: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Catalogue one or more git working copies. Re-ingesting an unchanged
    /// tree is a no-op, and two machines ingesting the same commit converge.
    Ingest {
        /// Repository roots. Defaults to the current directory.
        dirs: Vec<PathBuf>,
        /// Read one named revision from git objects instead of the working
        /// tree. An uncommitted tree is catalogued under a content digest.
        #[arg(long)]
        commit: Option<String>,
        /// Mark the scan as catalogued for this ref (`main`, `lane/x`).
        /// Repeatable. A ref is an annotation: the same commit under two refs
        /// is one scan with two marks. The default view of `find`, `uses` and
        /// `search` is the scan most recently marked `main`.
        #[arg(long = "ref", value_name = "REF")]
        refs: Vec<String>,
        /// Report what would be read without writing anything.
        #[arg(long)]
        dry_run: bool,
    },
    /// Where a name is DEFINED — or an affirmative ABSENT verdict with the
    /// denominator it is absent from.
    Find {
        name: String,
        #[command(flatten)]
        filter: FilterArgs,
    },
    /// Which declarations syntactically NAME an identifier. Zero rows is the
    /// answer, not an empty result.
    Uses {
        identifier: String,
        /// Count the units whose `use` paths start with this root instead.
        #[arg(long)]
        imports: bool,
        #[command(flatten)]
        filter: FilterArgs,
    },
    /// Go to definition: what the occurrence at PATH:LINE:COLUMN binds to,
    /// in ONE catalogued revision (--repo, --at). Reads the stored file text,
    /// not the working tree. Syntactic Rust resolution, not compiler-checked;
    /// what it cannot bind is reported with the reason.
    Def {
        /// Repo-relative `path:line:column`, 1-based, column in characters.
        position: String,
        /// The repository, when the pile catalogues more than one.
        #[arg(long)]
        repo: Option<String>,
        /// `<repo>@<commit prefix>`, `worktree`, or a bare commit prefix.
        #[arg(long)]
        at: Option<String>,
    },
    /// Find references: every occurrence in the same revision that binds to
    /// the declaration the occurrence at PATH:LINE:COLUMN binds to, plus the
    /// same spelling that did not bind (methods, macros), counted by reason.
    Refs {
        /// Repo-relative `path:line:column`, 1-based, column in characters.
        position: String,
        #[arg(long)]
        repo: Option<String>,
        #[arg(long)]
        at: Option<String>,
        /// Print at most this many references.
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// Everything the catalogue holds about one item.
    Show {
        /// An item id prefix, or a declaration name.
        selector: String,
        /// Print the declaration's source lines.
        #[arg(long)]
        source: bool,
        #[command(flatten)]
        filter: FilterArgs,
    },
    /// Post one declaration's exact catalogued source to a Discord channel,
    /// so a caller passes a reference and never the text. The bytes come from
    /// the pile, not the working tree; the header names path, lines and
    /// revision. Up to Discord's 2000 characters it is a code block, longer it
    /// is an attachment, never truncated. Nobody is pinged.
    Share {
        /// An item id prefix, or a declaration name. More than one matching
        /// placement refuses with the candidates, and nothing is sent.
        selector: String,
        /// Discord channel id (global snowflake).
        #[arg(long, value_name = "CHANNEL_ID")]
        channel: String,
        /// Only these file lines of the declaration: `A-B`, or `A`. They must
        /// lie inside its span.
        #[arg(long, value_name = "A-B")]
        lines: Option<String>,
        /// Post as a reply to this stored message (its id as `discord read`
        /// shows it).
        #[arg(long, value_name = "MESSAGE_ID")]
        reply_to: Option<String>,
        /// A line of prose above the code. Use @path or @- to read it.
        #[arg(long)]
        note: Option<String>,
        /// Only a placement in exactly this repo-relative file, as `code find`
        /// prints it.
        #[arg(long = "file", value_name = "REPO_RELATIVE_PATH")]
        path: Option<String>,
        /// Resolve and report what would be posted, without the bytes, and
        /// send nothing.
        #[arg(long)]
        dry_run: bool,
        #[command(flatten)]
        filter: FilterArgs,
    },
    /// Code that exists in more than one place.
    Dup {
        /// Ignore duplicates shorter than this many lines.
        #[arg(long, default_value_t = 8)]
        min_lines: u64,
        /// Only report duplication that crosses a repository boundary.
        #[arg(long)]
        cross_repo: bool,
        #[command(flatten)]
        filter: FilterArgs,
    },
    /// What the catalogue holds, per revision.
    Stats {
        #[command(flatten)]
        filter: FilterArgs,
    },
    /// Register the lexical covers and bring them up to date; ingests keep them current after that.
    Index,
    /// The capability question: what do we already have that is about this?
    Search {
        query: String,
        #[arg(long, default_value_t = 8)]
        top: usize,
        /// Which text to rank over: prose, declaration tokens, or both.
        #[arg(long, default_value = "both")]
        r#in: String,
        #[command(flatten)]
        filter: FilterArgs,
    },
    /// Explore declarations sharing lexical evidence or unresolved mentions.
    Candidates {
        /// Exact opaque item ID, as shown by `code show`.
        item: String,
        /// Admit up to this many items from EACH channel (union <= 2*top).
        #[arg(long, default_value_t = 20)]
        top: usize,
        /// Print source from each candidate's first reported placement.
        #[arg(long)]
        source: bool,
        #[command(flatten)]
        filter: FilterArgs,
    },
    /// Ask git which commits added or removed an occurrence of an identifier.
    Blame {
        identifier: String,
        /// Repository roots to search. Defaults to the current directory.
        dirs: Vec<PathBuf>,
        #[arg(long, default_value_t = 10)]
        limit: usize,
    },
    /// Upward-compile one catalogued revision via Avalanche: structural type
    /// containment (`--holds <TYPE>`) and derived UML edges (`--uml`).
    Structure {
        /// Target type name to trace directly and transitively through struct/
        /// enum/union fields and `type` aliases (repeatable).
        #[arg(long = "holds", value_name = "TYPE")]
        holds: Vec<String>,
        /// Restrict displayed hits and UML edges to this repo-relative path prefix.
        #[arg(long = "path", value_name = "PREFIX")]
        path_prefix: Option<String>,
        /// Emit a Mermaid `classDiagram` of derived UML composition and use edges.
        #[arg(long)]
        uml: bool,
        /// Maximum UML edges emitted per relation (0 means unlimited).
        #[arg(long, default_value_t = 200)]
        limit: usize,
        /// The repository, when the pile catalogues more than one.
        #[arg(long)]
        repo: Option<String>,
        /// `<repo>@<commit prefix>`, `worktree`, or a bare commit prefix.
        #[arg(long)]
        at: Option<String>,
    },
}

#[derive(clap::Args)]
struct FilterArgs {
    /// Only declarations of this kind: fn, struct, enum, trait, impl, mod,
    /// use, const, static, type, macro.
    #[arg(long)]
    kind: Option<String>,
    /// Only this repository.
    #[arg(long)]
    repo: Option<String>,
    /// Answer at these revisions: `<repo>@<commit prefix>`, `worktree`, a
    /// bare commit prefix, or `[<repo>@]ref:<name>` for the scan most recently
    /// catalogued for that ref. Defaults to the scan most recently marked
    /// `main` in each repository, or its newest scan when none is marked (and
    /// the answer says so).
    #[arg(long)]
    at: Option<String>,
}

impl From<FilterArgs> for Filter {
    fn from(args: FilterArgs) -> Self {
        Filter {
            kind: args.kind,
            repo: args.repo,
            revision: Revision::parse(args.at.as_deref()),
        }
    }
}

fn dirs_or_cwd(dirs: Vec<PathBuf>) -> Result<Vec<PathBuf>> {
    if dirs.is_empty() {
        return Ok(vec![std::env::current_dir()?]);
    }
    Ok(dirs)
}

pub fn run() -> Result<()> {
    let cli = Cli::parse();
    if cli.command.is_none() {
        // No subcommand prints usage and performs no write.
        Cli::command().print_help()?;
        println!();
        return Ok(());
    }
    crate::cli::with_output("code", |out| execute_to_exit(cli, out))
}

/// One-shot storage: every operation opens and closes its own store.
pub fn execute(cli: Cli, out: &mut Out<'_>) -> Result<()> {
    let storage = if cli.command.is_none() {
        crate::storage::Storage::new(cli.pile.clone(), cli.key.clone())
    } else {
        cli.workspace.storage(cli.pile.clone(), cli.key.clone())?
    };
    execute_in(&storage, cli, out)
}

/// The process's whole body: one store, closed for process exit.
fn execute_to_exit(cli: Cli, out: &mut Out<'_>) -> Result<()> {
    (if cli.command.is_none() {
        crate::storage::Storage::new(cli.pile.clone(), cli.key.clone())
    } else {
        cli.workspace.storage(cli.pile.clone(), cli.key.clone())?
    })
    .scope_to_exit(|storage| execute_in(storage, cli, out))
}

fn execute_in(storage: &crate::storage::Storage, cli: Cli, out: &mut Out<'_>) -> Result<()> {
    let Some(command) = cli.command else {
        return out.text(Cli::command().render_help().to_string());
    };
    let code = Code::with_storage(storage.clone());
    match command {
        Command::Ingest {
            dirs,
            commit,
            refs,
            dry_run,
        } => {
            let dirs = dirs_or_cwd(dirs)?;
            let report = code.ingest(
                &dirs,
                &IngestOptions {
                    commit,
                    refs,
                    dry_run,
                    ..IngestOptions::default()
                },
            )?;
            render::ingest(&report, out)
        }
        Command::Find { name, filter } => {
            let answer = code.find(&name, &filter.into())?;
            render::definition(&answer, out)
        }
        Command::Uses {
            identifier,
            imports,
            filter,
        } => {
            let filter = Filter::from(filter);
            if imports {
                let (count, provenance) = code.imports(&identifier, &filter)?;
                out.line(format!(
                    "{identifier} — first segment of a `use` path in {count} unit(s)"
                ))?;
                out.line("")?;
                return render::provenance(&provenance, out);
            }
            let answer = code.uses(&identifier, &filter)?;
            render::usage(&answer, out)
        }
        Command::Def { position, repo, at } => {
            let selection = super::navigate::Selection::parse(&position)?;
            let filter = Filter {
                kind: None,
                repo,
                revision: Revision::parse(at.as_deref()),
            };
            super::navigate::render::definition(&code.definition(&selection, &filter)?, out)
        }
        Command::Refs {
            position,
            repo,
            at,
            limit,
        } => {
            let selection = super::navigate::Selection::parse(&position)?;
            let filter = Filter {
                kind: None,
                repo,
                revision: Revision::parse(at.as_deref()),
            };
            super::navigate::render::references(&code.references(&selection, &filter)?, limit, out)
        }
        Command::Show {
            selector,
            source,
            filter,
        } => {
            let detail = code.show_at(&selector, source, &filter.into())?;
            render::detail(&detail, out)
        }
        Command::Share {
            selector,
            channel,
            lines,
            reply_to,
            note,
            path,
            dry_run,
            filter,
        } => {
            let request = ShareRequest {
                selector,
                filter: filter.into(),
                path,
                lines: lines.as_deref().map(LineRange::parse).transpose()?,
                note: note
                    .as_deref()
                    .map(|note| crate::text_arg(note, "share note"))
                    .transpose()?,
            };
            if dry_run {
                crate::discord::validate_snowflake(&channel)?;
                crate::discord::operations::validate_reply_to(reply_to.as_deref())?;
                return render::share_plan(&code.share_plan(&request)?, out);
            }
            let discord = crate::discord::Discord::with_storage(storage.clone());
            render::shared(
                &code.share(&request, &channel, reply_to.as_deref(), &discord)?,
                out,
            )
        }
        Command::Dup {
            min_lines,
            cross_repo,
            filter,
        } => {
            let report = code.duplicates(min_lines, cross_repo, &filter.into())?;
            render::duplicates(&report, out)
        }
        Command::Stats { filter } => {
            let report = code.stats(&filter.into())?;
            render::stats(&report, out)
        }
        Command::Index => {
            let report = code.index()?;
            render::index(&report, out)
        }
        Command::Search {
            query,
            top,
            r#in,
            filter,
        } => {
            let Some(tier) = Tier::from_name(&r#in) else {
                bail!("--in must be one of: docs, text, both");
            };
            let report = code.search(&query, tier, top, &filter.into())?;
            render::search(&report, out)
        }
        Command::Candidates {
            item,
            top,
            source,
            filter,
        } => {
            let item = triblespace::prelude::Id::from_hex(&item)
                .ok_or_else(|| anyhow::anyhow!("expected an exact Code item ID"))?;
            render::candidates(&code.candidates(item, top, source, &filter.into())?, out)
        }
        Command::Blame {
            identifier,
            dirs,
            limit,
        } => {
            let dirs = dirs_or_cwd(dirs)?;
            let report = code.blame(&identifier, &dirs, limit)?;
            render::blame(&report, out)
        }
        Command::Structure {
            holds,
            path_prefix,
            uml,
            limit,
            repo,
            at,
        } => {
            let report = code.structure(&StructureRequest {
                filter: Filter {
                    kind: None,
                    repo,
                    revision: Revision::parse(at.as_deref()),
                },
                holds,
                path_prefix,
                include_uml: uml,
                uml_limit: limit,
            })?;
            render_structure(&report, out)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_verb_list_is_what_this_faculty_promises() {
        let command = Cli::command();
        let verbs: Vec<String> = command
            .get_subcommands()
            .map(|sub| sub.get_name().to_owned())
            .collect();
        assert_eq!(
            verbs,
            vec![
                "ingest",
                "find",
                "uses",
                "def",
                "refs",
                "show",
                "share",
                "dup",
                "stats",
                "index",
                "search",
                "candidates",
                "blame",
                "structure",
            ]
        );
    }

    #[test]
    fn no_subcommand_is_a_help_request_and_never_a_write() {
        let parsed = Cli::try_parse_from(["code", "--pile", "/tmp/nonexistent.pile"])
            .expect("the pile argument alone parses");
        assert!(parsed.command.is_none());
    }

    #[test]
    fn a_revision_selector_reaches_the_filter() {
        let parsed = Cli::try_parse_from([
            "code",
            "--pile",
            "/tmp/nonexistent.pile",
            "uses",
            "maintain_admitted_fact_targets",
            "--at",
            "faculties@336a8765",
        ])
        .expect("parses");
        let Some(Command::Uses { filter, .. }) = parsed.command else {
            panic!("expected uses");
        };
        assert_eq!(
            Filter::from(filter).revision,
            Revision::Selector("faculties@336a8765".to_owned())
        );
    }
}
