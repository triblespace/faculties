//! `rules tick`: run the sensors, settle the driver, and in shadow mode log the
//! rules' conclusions beside what `ignite.sh --dry-run` and `ask-jp-due.sh`
//! decide. Conclusions are published and reported; nothing acts on them.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command as Process;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use triblespace::core::collection::CollectionSnapshotExt;
use triblespace::core::query::register::Resolution;
use triblespace::core::reactive::driver::{Bounds, CollectionDriver};
use triblespace::core::repo::{SnapshotSource, StorageFlush};
use triblespace::prelude::*;

use super::{
    analyze_collection_facts, analyze_files, analyze_seed, ask_quiet_since, builtin_labels,
    eligible_goals, nudges_in, open_asks, program, quota_ok, read_ignited, render_analysis,
    run_requests_in, settle, tick_fragment, Sensed,
};
use crate::goals::Goals;
use crate::out::Out;
use crate::quota::operations::Quota;
use crate::schemas::rules::{DEFAULT_SCOPE_ID as RULES_SCOPE_ID, ENVIRONMENT_ANCHOR};
use crate::storage::Storage;

#[derive(Parser)]
#[command(
    version = crate::GIT_VERSION,
    name = "rules",
    about = "The colony's rule environment: positive sensors, text rules, one driver"
)]
pub struct Cli {
    /// Pile the sensors read Goals and Quota from (required for `tick` and pile-backed `analyze`).
    #[arg(long, env = "PILE")]
    pile: Option<PathBuf>,
    /// Existing durable signing-key file. Reads and writes never create it.
    #[arg(long, env = "TRIBLESPACE_KEY")]
    key: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// One tick: sense, publish the tick, settle the driver, report.
    Tick {
        /// Pile holding the rules collection; defaults to --pile.
        #[arg(long)]
        rules_pile: Option<PathBuf>,
        /// Persona tag whose goals ignition considers (ignite.sh's OWNER).
        #[arg(long, env = "RULES_OWNER")]
        owner: String,
        /// ignite.sh's state directory (its `ignited` list, the `asked` marker).
        #[arg(long, env = "RULES_IGNITE_STATE")]
        ignite_state: PathBuf,
        /// Most driver polls in one tick; each poll is itself bounded.
        #[arg(long, default_value_t = 16)]
        max_polls: usize,
        /// Also run ignite.sh --dry-run and ask-jp-due.sh, and compare.
        #[arg(long)]
        compare: bool,
        /// ignite.sh, for --compare.
        #[arg(long, env = "RULES_IGNITE_SCRIPT")]
        ignite_script: Option<PathBuf>,
        /// ask-jp-due.sh, for --compare.
        #[arg(long, env = "RULES_ASK_SCRIPT")]
        ask_script: Option<PathBuf>,
        /// Append one JSON line per tick here.
        #[arg(long)]
        log: Option<PathBuf>,
    },
    /// Reconstruct implicit structure, strata, FKMP termination verdict, and optional backward slice.
    Analyze {
        /// Analyze one or more self-contained `.rules` files instead of reading a pile.
        #[arg(long = "file", value_name = "PATH")]
        files: Vec<PathBuf>,
        /// Analyze the built-in colony seed rules (`ignite.rules` + `ask_jp.rules`).
        #[arg(long)]
        seed: bool,
        /// Analyze the built-in automated paper-review Avalanche rules (`paper_review.rules`).
        #[arg(long)]
        paper_review: bool,
        /// Pile holding the rules collection when analyzing a pile; defaults to --pile.
        #[arg(long)]
        rules_pile: Option<PathBuf>,
        /// Compute a backward may-dependence slice from this attribute (alias, 32-hex id, or prefix).
        #[arg(long)]
        slice: Option<String>,
    },
    /// Scan a paper's tabular source-data deposit (CSV/TSV) and/or GRIM mean checks,
    /// run the automated paper-review Avalanche rules, and print the findings report.
    PaperReview {
        /// Path to a CSV or TSV source-data deposit to scan.
        #[arg(long)]
        csv: Option<PathBuf>,
        /// One or more GRIM checks formatted as `LABEL=MEAN:N:DECIMALS` (or `MEAN:N:DECIMALS`).
        #[arg(long = "grim", value_name = "SPEC")]
        grim: Vec<String>,
        /// Optional paper DOI metadata.
        #[arg(long)]
        doi: Option<String>,
        /// Optional paper title metadata.
        #[arg(long)]
        title: Option<String>,
        /// Publish observations (and install paper-review rules if needed) into a rules collection
        /// and settle `CollectionDriver` instead of evaluating in memory.
        #[arg(long)]
        publish: bool,
        /// Target pile when `--publish` is set; defaults to `--pile` / `PILE`.
        #[arg(long)]
        rules_pile: Option<PathBuf>,
    },
    /// Malleable Avalanche views: seed, list, inspect, publish edited revisions,
    /// and run ephemerally over frozen readings with zero intermediate pile writes.
    View {
        /// Pile holding the rules collection; defaults to `--pile` / `PILE`.
        #[arg(long)]
        rules_pile: Option<PathBuf>,
        #[command(subcommand)]
        action: ViewCommand,
    },
}

#[derive(Subcommand)]
enum ViewCommand {
    /// Publish a built-in seed malleable view (`quota-summary` or `habit-due`) into the rules collection.
    Seed {
        /// Which seed view to publish (`quota-summary` or `habit-due`).
        #[arg(long, default_value = "quota-summary")]
        view: String,
    },
    /// List stored malleable view revisions and register heads.
    List,
    /// Render the editable Avalanche `.rules` source for one stored view revision.
    Show {
        /// 32-hex view revision ID.
        revision: String,
    },
    /// Parse, FKMP-certify, and publish an edited malleable view `.rules` file without rebuilding.
    Publish {
        /// View name (`metadata::name`), e.g. `quota-summary`.
        #[arg(long)]
        name: String,
        /// Path to the `.rules` source file.
        #[arg(long)]
        file: PathBuf,
        /// Optional prior view revision ID this revision supersedes.
        #[arg(long)]
        supersedes: Option<String>,
    },
    /// Evaluate a pinned malleable view revision ephemerally against frozen readings.
    Run {
        /// 32-hex view revision ID to run.
        revision: String,
        /// One or more target entity IDs (optional when `--seed` is set).
        #[arg(long = "target")]
        targets: Vec<String>,
        /// Optional snapshot-boundary seed (`latest_quota`, `active_habits`, `open_decisions`).
        #[arg(long)]
        seed: Option<String>,
        /// Collection holding the target readings (`quota`, `goals`, `habits`, `decisions`,
        /// `knowledge`, `rules`, `code`, `paper_review`, or a 32-hex scope ID).
        #[arg(long)]
        collection: Option<String>,
        /// Explicit as-of evaluation time (Unix seconds; defaults to current wall clock).
        #[arg(long)]
        as_of: Option<i64>,
        /// Firing budget for ephemeral evaluation.
        #[arg(long, default_value_t = 1024)]
        budget: usize,
    },
}

fn ignited(state: &Path) -> Result<BTreeSet<Id>> {
    read_ignited(&state.join("ignited"))
}

fn last_asked(state: &Path) -> Result<Option<i64>> {
    let path = state.join("asked");
    match std::fs::metadata(&path) {
        Ok(meta) => Ok(Some(
            meta.modified()?.duration_since(UNIX_EPOCH)?.as_secs() as i64
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("stat {}", path.display())),
    }
}

fn hex(ids: impl IntoIterator<Item = Id>) -> Vec<String> {
    ids.into_iter().map(|id| format!("{id:x}")).collect()
}

/// What ignite.sh --dry-run printed: its pick, or its reason for none.
fn ignite_dry_run(script: &Path) -> Result<(Option<String>, String)> {
    let output = Process::new(script)
        .arg("--dry-run")
        .output()
        .with_context(|| format!("run {} --dry-run", script.display()))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let line = stdout.lines().next().unwrap_or("").to_owned();
    let pick = line
        .split("would ignite goal ")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .map(str::to_owned);
    Ok((pick, format!("{line} (exit {:?})", output.status.code())))
}

fn execute(cli: Cli, output: &mut Out<'_>) -> Result<()> {
    match cli.command {
        Command::Analyze {
            files,
            seed,
            paper_review,
            rules_pile,
            slice,
        } => {
            let modes =
                usize::from(seed) + usize::from(paper_review) + usize::from(!files.is_empty());
            if modes > 1 {
                bail!("--seed, --paper-review, and --file are mutually exclusive");
            }
            let (analysis, labels) = if seed {
                analyze_seed()?
            } else if paper_review {
                crate::paper_review::analyze()?
            } else if !files.is_empty() {
                analyze_files(&files)?
            } else {
                let pile = rules_pile.or(cli.pile).context(
                    "rules analyze requires --file, --seed, --paper-review, or a pile (--rules-pile / --pile / PILE)",
                )?;
                let rules_storage = Storage::new(pile, cli.key);
                let facts: TribleSet =
                    super::read_scope(&rules_storage, RULES_SCOPE_ID, |facts, _| Ok(facts))?;
                let mut labels = builtin_labels();
                labels.extend(crate::paper_review::labels());
                let analysis = analyze_collection_facts(&facts, &mut labels)?;
                (analysis, labels)
            };
            let rendered = render_analysis(&analysis, &labels, slice.as_deref())?;
            output.text(rendered)?;
            Ok(())
        }
        Command::PaperReview {
            csv,
            grim,
            doi,
            title,
            publish,
            rules_pile,
        } => execute_paper_review(
            csv,
            grim,
            doi,
            title,
            publish,
            rules_pile.or(cli.pile),
            cli.key,
            output,
        ),
        Command::View { rules_pile, action } => {
            execute_view(cli.pile, rules_pile, cli.key, action, output)
        }
        Command::Tick {
            rules_pile,
            owner,
            ignite_state,
            max_polls,
            compare,
            ignite_script,
            ask_script,
            log,
        } => execute_tick(
            cli.pile.context("rules tick requires --pile or PILE")?,
            cli.key,
            rules_pile,
            owner,
            ignite_state,
            max_polls,
            compare,
            ignite_script,
            ask_script,
            log,
            output,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_paper_review(
    csv: Option<PathBuf>,
    grim_specs: Vec<String>,
    doi: Option<String>,
    title: Option<String>,
    publish: bool,
    pile: Option<PathBuf>,
    key: Option<PathBuf>,
    output: &mut Out<'_>,
) -> Result<()> {
    use crate::paper_review::{
        evaluate_in_memory, program as paper_program, query_outcomes, render_report,
        rng::ScanConfig, scan_deposit_into_fragment, GrimInput,
    };
    use triblespace::core::blob::MemoryBlobStore;

    if csv.is_none() && grim_specs.is_empty() {
        bail!("rules paper-review requires at least --csv <PATH> or --grim <SPEC>");
    }
    let csv_text = match &csv {
        Some(path) => Some(
            std::fs::read_to_string(path)
                .with_context(|| format!("read CSV/TSV deposit {}", path.display()))?,
        ),
        None => None,
    };
    let mut grim_inputs = Vec::with_capacity(grim_specs.len());
    for (idx, spec) in grim_specs.iter().enumerate() {
        let (label, rest) = match spec.split_once('=') {
            Some((l, r)) => (l.trim().to_owned(), r.trim()),
            None => (format!("grim_{}", idx + 1), spec.trim()),
        };
        let parts: Vec<&str> = rest.split(':').collect();
        if parts.len() != 3 {
            bail!("--grim {spec:?} must have format [LABEL=]MEAN:N:DECIMALS");
        }
        let reported_mean: f64 = parts[0]
            .parse()
            .with_context(|| format!("parse mean in --grim {spec:?}"))?;
        let sample_size: u64 = parts[1]
            .parse()
            .with_context(|| format!("parse N in --grim {spec:?}"))?;
        let decimals: u32 = parts[2]
            .parse()
            .with_context(|| format!("parse decimals in --grim {spec:?}"))?;
        grim_inputs.push(GrimInput {
            label,
            reported_mean,
            sample_size,
            decimals,
            items_per_score: 1,
        });
    }

    let config = ScanConfig::default();
    if !publish {
        let mut blobs = MemoryBlobStore::new();
        let (obs_frag, report) = scan_deposit_into_fragment(
            &mut blobs,
            None,
            None,
            doi.as_deref(),
            title.as_deref(),
            csv_text.as_deref(),
            &grim_inputs,
            &config,
        )?;
        let (_, outcomes) = evaluate_in_memory(&obs_frag.into_facts())?;
        output.text(render_report(&report, &outcomes))?;
        return Ok(());
    }

    let pile_path =
        pile.context("rules paper-review --publish requires --rules-pile / --pile / PILE")?;
    let storage = Storage::new(pile_path, key);
    let rendered = storage.with_authored(|writer, runtime| {
        let signer = writer.key();
        let root = storage.open_collection_write_as(
            writer.store(),
            RULES_SCOPE_ID,
            &signer.id(),
            runtime,
        )?;
        let (obs_frag, report) = scan_deposit_into_fragment(
            writer.store(),
            None,
            None,
            doi.as_deref(),
            title.as_deref(),
            csv_text.as_deref(),
            &grim_inputs,
            &config,
        )?;
        writer.commit(root, paper_program()?)?;
        writer.commit(root, obs_frag)?;
        writer.store().flush()?;
        let mut driver = CollectionDriver::new(
            root,
            ENVIRONMENT_ANCHOR,
            signer.clone(),
            Bounds {
                firings: 256,
                chunk: 32,
                time: Duration::from_secs(5),
            },
        );
        let _ = settle(&mut driver, writer.store(), 16)?;
        let snap = writer.store().snapshot()?;
        let facts: TribleSet = snap.collection(root)?.view()?;
        let outcomes = query_outcomes(&facts);
        Ok(render_report(&report, &outcomes))
    })?;
    output.text(rendered)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn execute_tick(
    pile: PathBuf,
    key: Option<PathBuf>,
    rules_pile: Option<PathBuf>,
    owner: String,
    ignite_state: PathBuf,
    max_polls: usize,
    compare: bool,
    ignite_script: Option<PathBuf>,
    ask_script: Option<PathBuf>,
    log: Option<PathBuf>,
    output: &mut Out<'_>,
) -> Result<()> {
    // Sense: one read of Goals and Quota, then the two local state files.
    let states = Goals::with_storage(Storage::new(pile.clone(), key.clone()))
        .goal_states()
        .context("sense compass")?;
    let view = Quota::with_storage(Storage::new(pile.clone(), key.clone()))
        .show()
        .context("sense quota")?;
    let now_unix = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64;
    let sensed = Sensed {
        eligible: eligible_goals(&states, &owner, &ignited(&ignite_state)?),
        quota_ok: quota_ok(&view),
        ask_open: open_asks(&states),
        ask_quiet_since: ask_quiet_since(last_asked(&ignite_state)?, now_unix),
    };
    // The scripts read the same world as close in time as possible.
    let scripts = if compare {
        let (Some(ignite_script), Some(ask_script)) = (ignite_script, ask_script) else {
            bail!("--compare needs --ignite-script and --ask-script (or RULES_IGNITE_SCRIPT and RULES_ASK_SCRIPT)");
        };
        let ignite = ignite_dry_run(&ignite_script)?;
        let ask_due = Process::new(&ask_script)
            .arg("--due")
            .output()
            .with_context(|| format!("run {}", ask_script.display()))?
            .status
            .code();
        Some((ignite, ask_due))
    } else {
        None
    };

    let at = crate::clock::point_now()?;
    let tick = tick_fragment(at, &sensed)?;
    let tick_id = tick.root().expect("a tick exports one root");
    let rules_storage = Storage::new(rules_pile.unwrap_or(pile), key);
    let (settled, seeded, requests, nudges) = rules_storage.with_authored(|writer, runtime| {
        let signer = writer.key();
        let root = rules_storage.open_collection_write_as(
            writer.store(),
            RULES_SCOPE_ID,
            &signer.id(),
            runtime,
        )?;
        writer.commit(root, tick.clone())?;
        writer.store().flush()?;
        let bounds = Bounds {
            firings: 4096,
            chunk: 64,
            time: Duration::from_secs(20),
        };
        let mut driver = CollectionDriver::new(root, ENVIRONMENT_ANCHOR, signer.clone(), bounds);
        let mut settled = settle(&mut driver, writer.store(), max_polls)?;
        // The rules the driver runs are the pile's current reading. The
        // compiled-in text is only the seed, published when no reading exists.
        let seeded = driver.environment().reading() == Some(&Resolution::Empty);
        if seeded {
            writer.commit(root, program()?)?;
            writer.store().flush()?;
            settled = settle(&mut driver, writer.store(), max_polls)?;
        }
        let facts = driver.environment().facts();
        Ok((
            settled,
            seeded,
            run_requests_in(facts, tick_id),
            nudges_in(facts, tick_id),
        ))
    })?;

    let requested: BTreeSet<Id> = requests.values().copied().collect();
    let mut record = serde_json::json!({
        "at": chrono_now(now_unix),
        "tick": format!("{tick_id:x}"),
        "sensed": {
            "eligible": hex(sensed.eligible.iter().copied()),
            "quota_ok": sensed.quota_ok.map(|id| format!("{id:x}")),
            "ask_open": hex(sensed.ask_open.iter().copied()),
            "ask_quiet_since": sensed.ask_quiet_since,
        },
        "rules": {
            "run_requests": requests.iter().map(|(r, g)| serde_json::json!({"request": format!("{r:x}"), "goal": format!("{g:x}")})).collect::<Vec<_>>(),
            "nudges": nudges.iter().map(|(n, qs)| serde_json::json!({"nudge": format!("{n:x}"), "about": hex(qs.iter().copied())})).collect::<Vec<_>>(),
        },
        "driver": {
            "polls": settled.polls, "firings": settled.firings, "commits": settled.commits,
            "outcome": settled.outcome, "settled": settled.settled, "seeded": seeded,
        },
    });
    if let Some(((pick, line), ask_due)) = scripts {
        let ignite_verdict = match &pick {
            Some(goal) if requested.iter().any(|g| format!("{g:x}") == *goal) => "match",
            Some(_) => "MISMATCH: ignite's pick is not among the rules' requests",
            None if line.contains("spawn unit(s) already running") => {
                "differs by design: ignite held by spawn room, which the rules do not see"
            }
            None if requested.is_empty() => "match",
            None => "MISMATCH: rules request but ignite picks nothing",
        };
        let due = ask_due == Some(0);
        let ask_verdict = if due == !nudges.is_empty() {
            "match"
        } else {
            "MISMATCH"
        };
        record["compare"] = serde_json::json!({
            "ignite_dry_run": line, "ignite_pick": pick, "ignite": ignite_verdict,
            "ask_jp_due_exit": ask_due, "ask_jp": ask_verdict,
        });
    }
    let line = serde_json::to_string(&record)?;
    if let Some(log) = log {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log)
            .with_context(|| format!("open {}", log.display()))?;
        writeln!(file, "{line}")?;
    }
    output.line(serde_json::to_string_pretty(&record)?)?;
    Ok(())
}

fn chrono_now(unix: i64) -> String {
    chrono::DateTime::from_timestamp(unix, 0)
        .map(|t| t.format("%FT%TZ").to_string())
        .unwrap_or_else(|| unix.to_string())
}

fn parse_id_hex(label: &str, raw: &str) -> Result<Id> {
    Id::from_hex(raw.trim()).with_context(|| format!("invalid 32-hex {label} id {raw:?}"))
}

fn execute_view(
    data_pile: Option<PathBuf>,
    rules_pile: Option<PathBuf>,
    key: Option<PathBuf>,
    action: ViewCommand,
    output: &mut Out<'_>,
) -> Result<()> {
    use super::view as mv;

    let rp = rules_pile
        .or_else(|| data_pile.clone())
        .context("rules view requires --rules-pile, --pile, or PILE")?;
    let rules_storage = Storage::new(rp.clone(), key.clone());

    match action {
        ViewCommand::Seed { view } => {
            let (view_name, source) = match view.as_str() {
                "quota-summary" => ("quota-summary", mv::quota_summary_v1_source()),
                "habit-due" => ("habit-due", mv::habit_due_v1_source()),
                other => bail!("unknown seed view {other:?}; expected quota-summary or habit-due"),
            };
            let compiled = mv::compile_view_revision(view_name, &source, None)?;
            super::publish_view(&rules_storage, compiled.fragment)?;
            output.line(format!(
                "seeded {view_name} view_revision={:x} ({} rule(s), WeaklyAcyclic)",
                compiled.view_revision,
                compiled.rule_revisions.len()
            ))?;
            Ok(())
        }
        ViewCommand::List => {
            let views = super::read_scope(&rules_storage, RULES_SCOPE_ID, |facts, snapshot| {
                Ok(mv::list_views(&facts, Some(snapshot)))
            })?;
            if views.is_empty() {
                output.line("no malleable views stored")?;
            } else {
                for v in views {
                    let head = if v.is_head { " [head]" } else { "" };
                    let name = v.name.as_deref().unwrap_or("<unnamed>");
                    output.line(format!(
                        "{:x}  {name}  ({} rule(s)){head}",
                        v.view_revision,
                        v.rule_revisions.len()
                    ))?;
                }
            }
            Ok(())
        }
        ViewCommand::Show { revision } => {
            let rev = parse_id_hex("view revision", &revision)?;
            let source = super::read_scope(&rules_storage, RULES_SCOPE_ID, |facts, _| {
                mv::render_view_source(&facts, rev)
            })?;
            output.text(source)?;
            Ok(())
        }
        ViewCommand::Publish {
            name,
            file,
            supersedes,
        } => {
            let source = std::fs::read_to_string(&file)
                .with_context(|| format!("read view source {}", file.display()))?;
            let prev = supersedes
                .as_deref()
                .map(|raw| parse_id_hex("supersedes", raw))
                .transpose()?;
            let compiled = mv::compile_view_revision(&name, &source, prev)?;
            super::publish_view(&rules_storage, compiled.fragment)?;
            output.line(format!(
                "published {name:?} view_revision={:x} ({} rule(s), WeaklyAcyclic)",
                compiled.view_revision,
                compiled.rule_revisions.len()
            ))?;
            Ok(())
        }
        ViewCommand::Run {
            revision,
            targets,
            seed,
            collection,
            as_of,
            budget,
        } => {
            let parsed_seed = seed.as_deref().map(mv::SnapshotSeed::parse).transpose()?;
            if targets.is_empty() && parsed_seed.is_none() {
                bail!("rules view run requires either --target <ID> or --seed <KIND>");
            }
            let rev = parse_id_hex("view revision", &revision)?;
            let mut target_ids: Vec<Id> = targets
                .iter()
                .map(|t| parse_id_hex("target", t))
                .collect::<Result<_>>()?;
            let collection_name = collection
                .as_deref()
                .unwrap_or_else(|| parsed_seed.map_or("quota", |s| s.default_collection()));
            let readings_scope = super::mcp::resolve_collection_scope(collection_name)?;
            let as_of_val = match as_of {
                Some(secs) => crate::quota::unix_point(secs)?,
                None => crate::clock::point_now()?,
            };
            let rules_facts: TribleSet =
                super::read_scope(&rules_storage, RULES_SCOPE_ID, |facts, _| Ok(facts))?;
            let dp = data_pile.unwrap_or(rp);
            let data_storage = Storage::new(dp, key);
            let (readings_facts, extra_facts) =
                super::read_scope(&data_storage, readings_scope, |df, snapshot| {
                    let mut extra = TribleSet::new();
                    if let Some(seed_kind) = parsed_seed {
                        let seeded = mv::seed_snapshot_demands(seed_kind, &df, Some(snapshot))?;
                        target_ids.extend(seeded.targets);
                        extra += seeded.extra_facts;
                    }
                    Ok((df, extra))
                })?;
            let result = mv::evaluate_view_with_extra(
                &rules_facts,
                rev,
                &readings_facts,
                &extra_facts,
                &target_ids,
                as_of_val,
                budget,
            )?;
            output.text(mv::render_eval_result(&result))?;
            Ok(())
        }
    }
}

pub fn run() -> Result<()> {
    let cli = Cli::parse();
    crate::cli::with_output("rules", |output| execute(cli, output))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::Author;
    use triblespace::core::{repo::KeyedCommitRead, signing::SCHEME_ML_DSA_44, signing_key_file};

    #[test]
    fn typed_only_tick_and_paper_review_use_the_active_author() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let key = directory.path().join("self.key");
        signing_key_file::init_typed(&key, SCHEME_ML_DSA_44)?;
        // Separate roots let each command publish its own initial reading.
        for tick in [true, false] {
            let path = directory
                .path()
                .join(if tick { "tick.pile" } else { "paper.pile" });
            std::fs::File::create(&path)?;
            let mut text = String::new();
            let mut collect = |part| {
                if let crate::out::Part::Text { text: chunk } = part {
                    text.push_str(&chunk);
                }
                Ok(())
            };
            let mut out = Out::new(&mut collect);
            if tick {
                execute_tick(
                    path.clone(),
                    Some(key.clone()),
                    None,
                    "test".into(),
                    directory.path().to_owned(),
                    16,
                    false,
                    None,
                    None,
                    None,
                    &mut out,
                )?;
                let record: serde_json::Value = serde_json::from_str(&text)?;
                assert_eq!(record["driver"]["seeded"], true);
                assert_eq!(record["driver"]["settled"], true);
            } else {
                execute_paper_review(
                    None,
                    vec!["1.23:3:2".into()],
                    None,
                    None,
                    true,
                    Some(path.clone()),
                    Some(key.clone()),
                    &mut out,
                )?;
                assert!(!text.is_empty());
            }
            let storage = Storage::new(path, Some(key.clone()));
            storage.with_authored(|writer, runtime| {
                let node = writer.key().id();
                let root = storage.open_collection_read_as(
                    writer.store(),
                    RULES_SCOPE_ID,
                    &node,
                    runtime,
                )?;
                let commits = writer.store().snapshot()?.keyed_commits(root.handle())?;
                assert!(commits.len() >= 2, "expected both program and inputs");
                assert!(commits
                    .iter()
                    .all(|commit| Author::Keyed(commit.public_key()) == node.author()));
                Ok(())
            })?;
        }
        Ok(())
    }
}
