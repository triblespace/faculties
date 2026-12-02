//! The `feed` command.
//!
//! Generic verbs (`show`, `search`, `coverage`, `index`) read any source;
//! adapter verbs live under the source's label (`feed hn ...`).
//!
//! Writes go where the selected workspace routes the Feed role
//! (`--workspace` / `FACULTIES_WORKSPACE`). Without a selection a write
//! refuses unless `--standalone` says the pile's own Feed collection is
//! meant (a scratch or test pile): an unselected faculty writes the node's
//! default collection, and JP wants feed data out of the personal one.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Instant;

use anyhow::{bail, Context, Result};
use clap::{CommandFactory, Parser, Subcommand};
use triblespace::core::metadata;
use triblespace::prelude::inlineencodings::{Handle, NsTAIInterval};
use triblespace::prelude::*;

use super::hn::{self, Answer, Fetched};
use super::{
    answered_runs, coverage_fragment, coverage_intervals, covered_count, cutoff_fragment, cutoffs,
    gaps, law_fragment, merge_intervals, numbers_with_versions, sighting_fragment, source_by_label,
    version_fragment, Batch, Feed, Source, TextHandle, HACKER_NEWS,
};
use crate::out::Out;
use crate::schemas::archive::archive;
use crate::schemas::feed::{feed, KIND_DEAD, KIND_DELETED};

#[derive(Parser)]
#[command(
    version = crate::GIT_VERSION,
    name = "feed",
    about = "Outside feeds observed into the pile: items, their versions and sightings, with coverage"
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
    /// Write the pile's own Feed collection when no workspace is selected
    /// (scratch and test piles). Without it, a write needs a workspace.
    #[arg(long, global = true)]
    standalone: bool,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Hacker News adapter (official Firebase API).
    Hn {
        #[command(subcommand)]
        command: HnCommand,
    },
    /// One item: its parent chain, its versions with their latest sighting,
    /// and the items that name it as parent.
    Show {
        /// The source's id for the item (a number for HN).
        id: String,
        #[arg(long, default_value = "hn")]
        source: String,
        /// Print the newest sighting's raw payload too.
        #[arg(long)]
        raw: bool,
    },
    /// BM25 over titles and texts (needs `feed index` once).
    Search {
        query: String,
        #[arg(long, default_value_t = 20)]
        top: usize,
    },
    /// What a numbered source's ids look like in the pile: answered (items
    /// and nulls) and unanswered (failed or never asked). Items count
    /// answered ids only; an item seen only through `updates.json` outside
    /// every answered range is counted apart.
    Coverage {
        #[arg(long, default_value = "hn")]
        source: String,
        #[arg(long, default_value_t = 1)]
        from: u64,
        /// Defaults to the newest cutoff.
        #[arg(long)]
        to: Option<u64>,
        /// List up to this many unanswered ranges.
        #[arg(long, default_value_t = 10)]
        gaps: usize,
    },
    /// Register the BM25 covers over titles and texts and bring them up to date.
    Index,
}

#[derive(Subcommand)]
enum HnCommand {
    /// Record the API's current maxitem as a cutoff: the end a backfill takes.
    Cutoff,
    /// Fetch every unanswered id in the ranges (default: 1 through the newest
    /// cutoff). Resumable: answered ids are skipped, a killed run resumes from
    /// its last committed batch, and a failed request stays unanswered. A run
    /// with failures exits non-zero and names the failed ranges.
    Backfill {
        /// An inclusive range `A-B`. Repeatable.
        #[arg(long = "range", value_name = "A-B")]
        ranges: Vec<String>,
        #[command(flatten)]
        fetch: FetchArgs,
        /// Stop after this many ids have been asked.
        #[arg(long)]
        max_ids: Option<usize>,
    },
    /// The live tail: discovery of every unanswered id above the oldest
    /// cutoff (the backfill's end) through the API's maxitem, which it
    /// records as a new cutoff, then a refetch of every item `updates.json`
    /// names. Discovery loses nothing to a killed or failed tail: an id it did
    /// not answer is asked by the next one. Refetches have no such guarantee:
    /// `updates.json` lists only recent changes and may never name an item
    /// again, so an edit a failed refetch (or a killed tail's missing one)
    /// would have seen can be lost. Versions are what the pile saw, not a
    /// complete edit history. A run with failures exits non-zero and names
    /// them.
    Tail {
        #[command(flatten)]
        fetch: FetchArgs,
    },
}

#[derive(clap::Args, Clone)]
struct FetchArgs {
    /// Requests in flight.
    #[arg(long, default_value_t = 6)]
    concurrency: usize,
    /// Ids per committed batch.
    #[arg(long, default_value_t = 1000)]
    batch: usize,
    /// Tries per request.
    #[arg(long, default_value_t = 4)]
    attempts: u32,
    /// Do not keep the raw JSON on sightings.
    #[arg(long)]
    no_raw: bool,
    /// Bring derived views (fact indexes, BM25) up to date every this many
    /// batches; always at the end.
    #[arg(long, default_value_t = 10)]
    ensure_every: usize,
    /// API base URL.
    #[arg(long, default_value = hn::API_BASE)]
    api: String,
}

pub fn run() -> Result<()> {
    let cli = Cli::parse();
    if cli.command.is_none() {
        Cli::command().print_help()?;
        println!();
        return Ok(());
    }
    crate::cli::with_output("feed", |out| execute(cli, out))
}

pub fn execute(cli: Cli, out: &mut Out<'_>) -> Result<()> {
    let storage = cli.workspace.storage(cli.pile.clone(), cli.key.clone())?;
    let selected = storage.selected_workspace().is_some();
    let feed = Feed::new(storage);
    let require_destination = || -> Result<()> {
        if !selected && !cli.standalone {
            bail!(
                "feed writes need a destination: select a workspace (--workspace / \
FACULTIES_WORKSPACE) whose routes bind the Feed role, or pass --standalone to write this \
pile's own Feed collection (scratch and test piles)"
            );
        }
        Ok(())
    };
    match cli.command.expect("checked above") {
        Command::Hn { command } => {
            require_destination()?;
            match command {
                HnCommand::Cutoff => cutoff(&feed, out),
                HnCommand::Backfill {
                    ranges,
                    fetch,
                    max_ids,
                } => backfill(&feed, &ranges, &fetch, max_ids, out),
                HnCommand::Tail { fetch } => tail(&feed, &fetch, out),
            }
        }
        Command::Show { id, source, raw } => show(&feed, &source_by_label(&source)?, &id, raw, out),
        Command::Search { query, top } => search(&feed, &query, top, out),
        Command::Coverage {
            source,
            from,
            to,
            gaps,
        } => coverage(&feed, &source_by_label(&source)?, from, to, gaps, out),
        Command::Index => {
            // Registering and maintaining the covers publishes: a write.
            require_destination()?;
            let (titles, texts) = feed.index()?;
            out.line(format!("indexed: {titles} titles, {texts} texts"))
        }
    }
}

fn cutoff(feed: &Feed, out: &mut Out<'_>) -> Result<()> {
    let client = hn::Client::new(hn::API_BASE)?;
    let max = client.maxitem(4)?;
    let at = crate::clock::point_now()?;
    let mut fragment = law_fragment(HACKER_NEWS);
    fragment += cutoff_fragment(HACKER_NEWS.id, max, at);
    feed.commit(fragment, "feed hn cutoff", false)?;
    out.line(format!("cutoff: hn maxitem {max}"))
}

fn parse_range(raw: &str) -> Result<(u64, u64)> {
    let (a, b) = raw
        .split_once('-')
        .with_context(|| format!("range {raw:?} is not A-B"))?;
    let a: u64 = a
        .trim()
        .parse()
        .with_context(|| format!("range start {a:?}"))?;
    let b: u64 = b
        .trim()
        .parse()
        .with_context(|| format!("range end {b:?}"))?;
    if a == 0 || b < a {
        bail!("range {raw:?} must be 1 <= A <= B");
    }
    Ok((a, b))
}

fn backfill(
    feed: &Feed,
    ranges: &[String],
    fetch: &FetchArgs,
    max_ids: Option<usize>,
    out: &mut Out<'_>,
) -> Result<()> {
    // Anything a killed run committed but did not ensure is brought up to
    // date first, so its receipts are read and its ids are not asked again.
    feed.ensure()?;
    let (covered, latest) = feed.read(|facts, _, notes| {
        for note in notes {
            eprintln!("note: {note}");
        }
        Ok((
            merge_intervals(coverage_intervals(facts, HACKER_NEWS.id)?),
            cutoffs(facts, HACKER_NEWS.id)?.last().copied(),
        ))
    })?;
    let mut wanted: Vec<(u64, u64)> = ranges
        .iter()
        .map(|r| parse_range(r))
        .collect::<Result<_>>()?;
    if wanted.is_empty() {
        let Some(latest) = latest else {
            bail!("no cutoff recorded: run `feed hn cutoff`, or name --range A-B");
        };
        wanted.push((1, latest));
    }
    let wanted = merge_intervals(wanted.into_iter().map(|(a, b)| (a - 1, b)));
    let ids = super::plan(&covered, &wanted, max_ids.unwrap_or(usize::MAX));
    out.line(format!(
        "backfill: {} ids unanswered of {} wanted; concurrency {}, batch {}, raw {}",
        ids.len(),
        wanted.iter().map(|(a, b)| b - a + 1).sum::<u64>(),
        fetch.concurrency,
        fetch.batch,
        if fetch.no_raw { "off" } else { "on" },
    ))?;
    let failed = run_ids(feed, &ids, fetch, true, out)?;
    if !failed.is_empty() {
        bail!(
            "{} ids failed and stay unanswered (the next backfill asks them again): {}",
            failed.len(),
            id_ranges(&failed)
        );
    }
    Ok(())
}

fn tail(feed: &Feed, fetch: &FetchArgs, out: &mut Out<'_>) -> Result<()> {
    let client = hn::Client::new(&fetch.api)?;
    feed.ensure()?;
    // The tail's ids start above the OLDEST cutoff, the backfill's end, and
    // are read from coverage: a cutoff records what maxitem said, not what was
    // fetched, so neither a killed or failed tail nor a later cutoff can move
    // the start past an id nobody answered.
    let (covered, oldest) = feed.read(|facts, _, _| {
        Ok((
            merge_intervals(coverage_intervals(facts, HACKER_NEWS.id)?),
            cutoffs(facts, HACKER_NEWS.id)?.first().copied(),
        ))
    })?;
    let Some(oldest) = oldest else {
        bail!("no cutoff recorded: the tail starts above the backfill's cutoff (`feed hn cutoff`)");
    };
    let max = client.maxitem(fetch.attempts)?;
    feed.commit(
        cutoff_fragment(HACKER_NEWS.id, max, crate::clock::point_now()?),
        "feed hn tail cutoff",
        false,
    )?;
    let mut new_ids = Vec::new();
    for (a, b) in gaps(&covered, oldest + 1, max) {
        new_ids.extend(a..=b);
    }
    out.line(format!(
        "tail: {} unanswered ids in ({oldest}, {max}]",
        new_ids.len()
    ))?;
    let failed = run_ids(feed, &new_ids, fetch, true, out)?;
    let mut reasons = Vec::new();
    if !failed.is_empty() {
        reasons.push(format!(
            "{} ids failed and stay unanswered (the next tail asks them again): {}",
            failed.len(),
            id_ranges(&failed)
        ));
    }
    // An updates.json failure does not hide the discovery failures above.
    match client.updates(fetch.attempts) {
        Err(error) => reasons.push(format!(
            "reading updates.json failed, so no edits were refetched (the next tail reads it \
again, but edits it no longer lists can be lost): {error:#}"
        )),
        Ok(updated) => {
            let updated: BTreeSet<u64> = updated.into_iter().collect();
            let updated: Vec<u64> = updated.into_iter().filter(|id| *id <= max).collect();
            out.line(format!("tail: {} updated items to refetch", updated.len()))?;
            // A refetch is a sighting of an id already answered: no receipt.
            let refetch_failed = run_ids(feed, &updated, fetch, false, out)?;
            if !refetch_failed.is_empty() {
                reasons.push(format!(
                    "{} refetches failed: {}. Their earlier answers stand, but updates.json may \
never name these items again, so the edits they would have seen can be lost",
                    refetch_failed.len(),
                    id_ranges(&refetch_failed)
                ));
            }
        }
    }
    if !reasons.is_empty() {
        bail!("{}", reasons.join("; "));
    }
    Ok(())
}

/// Sorted ids as `a..=b` ranges, at most 20 listed.
fn id_ranges(ids: &[u64]) -> String {
    let runs: Vec<String> = super::answered_runs(ids)
        .into_iter()
        .map(|(after, through)| format!("{}..={through}", after + 1))
        .collect();
    let mut text = runs.iter().take(20).cloned().collect::<Vec<_>>().join(", ");
    if runs.len() > 20 {
        text.push_str(&format!(" and {} more ranges", runs.len() - 20));
    }
    text
}

/// Fetch `ids` (ascending) in batches, committing each batch with the
/// receipts of its answered runs when `receipts`. Returns the ids whose
/// requests failed, ascending.
fn run_ids(
    feed: &Feed,
    ids: &[u64],
    fetch: &FetchArgs,
    receipts: bool,
    out: &mut Out<'_>,
) -> Result<Vec<u64>> {
    let client = hn::Client::new(&fetch.api)?;
    let started = Instant::now();
    let (mut items, mut nulls, mut failed, mut raw_bytes) = (0usize, 0usize, 0usize, 0usize);
    let (mut fetch_secs, mut commit_secs) = (0f64, 0f64);
    let mut first = true;
    let mut failed_ids = Vec::new();
    let batch_size = fetch.batch.max(1);
    let chunks: Vec<&[u64]> = ids.chunks(batch_size).collect();
    for (index, chunk) in chunks.iter().enumerate() {
        let fetch_started = Instant::now();
        let results = fetch_all(&client, chunk, fetch.concurrency.max(1), fetch.attempts);
        fetch_secs += fetch_started.elapsed().as_secs_f64();
        let at = crate::clock::point_now()?;
        let batch = build_batch(HACKER_NEWS, &results, at, !fetch.no_raw, receipts)?;
        let commit_started = Instant::now();
        let mut fragment = if first {
            law_fragment(HACKER_NEWS)
        } else {
            Fragment::empty()
        };
        first = false;
        fragment += batch.fragment;
        let last = index + 1 == chunks.len();
        let ensure = last || (fetch.ensure_every > 0 && (index + 1) % fetch.ensure_every == 0);
        feed.commit(fragment, "feed hn fetch", ensure)?;
        commit_secs += commit_started.elapsed().as_secs_f64();
        items += batch.items;
        nulls += batch.nulls;
        failed += batch.failed.len();
        failed_ids.extend(batch.failed.iter().map(|(id, _)| *id));
        raw_bytes += batch.raw_bytes;
        for (id, error) in batch.failed.iter().take(3) {
            eprintln!("failed: hn {id}: {error}");
        }
        let elapsed = started.elapsed().as_secs_f64();
        let asked = items + nulls + failed;
        out.line(format!(
            "batch {}/{}: ids {}..={} items {} nulls {} failed {} | total asked {asked} \
items {items} nulls {nulls} failed {failed} raw_bytes {raw_bytes} | {:.1} ids/s, fetch {:.1}s \
commit {:.1}s{}",
            index + 1,
            chunks.len(),
            chunk.first().copied().unwrap_or(0),
            chunk.last().copied().unwrap_or(0),
            batch.items,
            batch.nulls,
            batch.failed.len(),
            asked as f64 / elapsed.max(1e-9),
            fetch_secs,
            commit_secs,
            if ensure { " (ensured)" } else { "" },
        ))?;
    }
    out.line(format!(
        "done: asked {} items {items} nulls {nulls} failed {failed} raw_bytes {raw_bytes} in {:.1}s \
(fetch {fetch_secs:.1}s, commit {commit_secs:.1}s)",
        ids.len(),
        started.elapsed().as_secs_f64(),
    ))?;
    failed_ids.sort_unstable();
    failed_ids.dedup();
    Ok(failed_ids)
}

fn fetch_all(
    client: &hn::Client,
    ids: &[u64],
    concurrency: usize,
    attempts: u32,
) -> Vec<(u64, Fetched)> {
    let cursor = AtomicUsize::new(0);
    let results = Mutex::new(Vec::with_capacity(ids.len()));
    std::thread::scope(|scope| {
        for _ in 0..concurrency.min(ids.len().max(1)) {
            scope.spawn(|| loop {
                let at = cursor.fetch_add(1, Ordering::Relaxed);
                let Some(&id) = ids.get(at) else { break };
                let fetched = client.item(id, attempts);
                results.lock().expect("results lock").push((id, fetched));
            });
        }
    });
    let mut results = results.into_inner().expect("results lock");
    results.sort_by_key(|(id, _)| *id);
    results
}

/// One batch's fragment from its fetch results (sorted by id).
pub fn build_batch(
    source: Source,
    results: &[(u64, Fetched)],
    at: Inline<NsTAIInterval>,
    keep_raw: bool,
    receipts: bool,
) -> Result<Batch> {
    let mut batch = Batch::default();
    let mut answered = Vec::new();
    for (id, fetched) in results {
        match fetched {
            Fetched::Answered { answer, raw } => {
                answered.push(*id);
                match answer {
                    Answer::Null => batch.nulls += 1,
                    Answer::Item {
                        item,
                        score,
                        descendants,
                    } => {
                        let (fragment, version) = version_fragment(source, item)?;
                        batch.fragment += fragment;
                        batch.raw_bytes += raw.len();
                        batch.fragment += sighting_fragment(
                            version,
                            at,
                            *score,
                            *descendants,
                            keep_raw.then(|| raw.clone()),
                        );
                        batch.items += 1;
                    }
                }
            }
            Fetched::Failed(error) => batch.failed.push((*id, error.clone())),
        }
    }
    if receipts {
        answered.sort_unstable();
        answered.dedup();
        for (after, through) in answered_runs(&answered) {
            batch.fragment += coverage_fragment(source.id, after, through, at)?;
        }
    }
    Ok(batch)
}

pub fn coverage(
    feed: &Feed,
    source: &Source,
    from: u64,
    to: Option<u64>,
    max_gaps: usize,
    out: &mut Out<'_>,
) -> Result<()> {
    feed.read(|facts, _, notes| {
        for note in notes {
            out.line(format!("note: {note}"))?;
        }
        let covered = merge_intervals(coverage_intervals(facts, source.id)?);
        let latest = cutoffs(facts, source.id)?.last().copied();
        let (to, whence) = match (to, latest) {
            (Some(to), _) => (to, "--to"),
            (None, Some(latest)) => (latest, "the newest cutoff"),
            (None, None) => (
                covered.last().map(|r| r.1).unwrap_or(from),
                "the highest answered id",
            ),
        };
        if to < from {
            bail!("coverage --from {from} is above --to {to} ({whence})");
        }
        let answered = covered_count(&covered, from, to);
        // Items count answered ids only: a version seen through updates.json
        // outside every receipt is not an item inside the answered ids.
        let (mut with_items, mut outside) = (0u64, 0u64);
        for number in numbers_with_versions(facts, source.id)?.range(from..=to) {
            if super::in_ranges(&covered, *number) {
                with_items += 1;
            } else {
                outside += 1;
            }
        }
        let total = to - from + 1;
        let holes = gaps(&covered, from, to);
        out.line(format!(
            "{} ids {from}..={to} (newest cutoff {}): {total} ids, answered {answered} \
(items {with_items}, nulls {}), unanswered {} in {} ranges",
            source.label,
            latest
                .map(|l| l.to_string())
                .unwrap_or_else(|| "none".into()),
            answered - with_items,
            total - answered,
            holes.len(),
        ))?;
        if outside > 0 {
            out.line(format!(
                "  {outside} items seen only through updates.json, outside every answered range"
            ))?;
        }
        for (a, b) in holes.iter().take(max_gaps) {
            out.line(format!("  unanswered {a}..={b}"))?;
        }
        Ok(())
    })
}

pub fn show(feed: &Feed, source: &Source, id: &str, raw: bool, out: &mut Out<'_>) -> Result<()> {
    feed.read(|facts, reader, notes| {
        for note in notes {
            out.line(format!("note: {note}"))?;
        }
        let anchors = super::anchors_of(facts, source.id, id);
        if anchors.is_empty() {
            out.line(format!("{} {id}: not in the pile", source.label))?;
            return Ok(());
        }
        for anchor in anchors {
            // The parent chain, nearest first, through each anchor's versions.
            let mut chain = Vec::new();
            let mut seen = BTreeSet::new();
            let mut frontier = vec![anchor];
            while let Some(next) = frontier.pop() {
                if !seen.insert(next) {
                    continue;
                }
                for version in super::versions_of(facts, next) {
                    for parent in super::parents_of(facts, version) {
                        if !seen.contains(&parent) {
                            chain.push(parent);
                            frontier.push(parent);
                        }
                    }
                }
            }
            for parent in chain.iter().rev() {
                out.line(format!("^ {}", summary(facts, reader, *parent)?))?;
            }
            out.line(format!("= {}", summary(facts, reader, anchor)?))?;
            for version in super::versions_of(facts, anchor) {
                out.line(format!("  version {version:X}"))?;
                print_version(facts, reader, version, out)?;
                let mut sightings = super::sightings_of(facts, version);
                sightings.sort_by_key(|(_, at)| super::interval_key(*at));
                out.line(format!("  sightings {}", sightings.len()))?;
                if let Some((sighting, _)) = sightings.last() {
                    if let Some(score) = super::sighting_score(facts, *sighting) {
                        out.line(format!("  score {score}"))?;
                    }
                    if raw {
                        for handle in find!(h: Inline<Handle<blobencodings::RawBytes>>,
                            pattern!(facts, [{ *sighting @ feed::raw_json: ?h }]))
                        {
                            out.line(
                                String::from_utf8_lossy(&super::read_raw(reader, handle)?)
                                    .into_owned(),
                            )?;
                        }
                    }
                }
            }
            let children = super::children_of(facts, anchor);
            out.line(format!("  replies in the pile: {}", children.len()))?;
            for child in children {
                out.line(format!("v {}", summary(facts, reader, child)?))?;
            }
        }
        Ok(())
    })
}

/// `<source id> <type> by <author>: <title or first line>` for one anchor.
fn summary(
    facts: &crate::storage::FactArchive,
    reader: &super::Reader,
    anchor: Id,
) -> Result<String> {
    let label = super::ids_of(facts, reader, anchor)?.join("/");
    let Some(version) = super::versions_of(facts, anchor).into_iter().next() else {
        return Ok(format!("{label} (not fetched)"));
    };
    let mut parts = vec![label];
    for t in find!(t: TextHandle, pattern!(facts, [{ version @ feed::item_type: ?t }])) {
        parts.push(super::read_text(reader, t)?);
    }
    for user in find!(u: Id, pattern!(facts, [{ version @ archive::author: ?u }])) {
        for handle in find!(h: TextHandle, pattern!(facts, [{ user @ feed::user_handle: ?h }])) {
            parts.push(format!("by {}", super::read_text(reader, handle)?));
        }
    }
    let mut line = parts.join(" ");
    let title = find!(t: TextHandle, pattern!(facts, [{ version @ feed::title: ?t }])).next();
    let content =
        find!(t: TextHandle, pattern!(facts, [{ version @ archive::content: ?t }])).next();
    if let Some(text) = title.or(content) {
        let text = super::read_text(reader, text)?;
        let first: String = text
            .lines()
            .next()
            .unwrap_or("")
            .chars()
            .take(100)
            .collect();
        line.push_str(": ");
        line.push_str(&first);
    }
    Ok(line)
}

fn print_version(
    facts: &crate::storage::FactArchive,
    reader: &super::Reader,
    version: Id,
    out: &mut Out<'_>,
) -> Result<()> {
    for at in
        find!(at: Inline<NsTAIInterval>, pattern!(facts, [{ version @ metadata::created_at: ?at }]))
    {
        let (lower, _): (hifitime::Epoch, hifitime::Epoch) = at
            .try_from_inline()
            .map_err(|_| anyhow::anyhow!("bad created_at"))?;
        out.line(format!("  created {lower}"))?;
    }
    for (name, tag) in [("deleted", KIND_DELETED), ("dead", KIND_DEAD)] {
        if find!((), pattern!(facts, [{ version @ metadata::tag: tag }]))
            .next()
            .is_some()
        {
            out.line(format!("  {name}"))?;
        }
    }
    for t in find!(t: TextHandle, pattern!(facts, [{ version @ feed::title: ?t }])) {
        out.line(format!("  title {}", super::read_text(reader, t)?))?;
    }
    for t in find!(t: TextHandle, pattern!(facts, [{ version @ feed::url: ?t }])) {
        out.line(format!("  url {}", super::read_text(reader, t)?))?;
    }
    for t in find!(t: TextHandle, pattern!(facts, [{ version @ archive::content: ?t }])) {
        out.line("  text:")?;
        for line in super::read_text(reader, t)?.lines() {
            out.line(format!("    {line}"))?;
        }
    }
    Ok(())
}

pub fn search(feed: &Feed, query: &str, top: usize, out: &mut Out<'_>) -> Result<()> {
    let (ranked, notes) = feed.search(query)?;
    for note in &notes {
        out.line(format!("note: {note}"))?;
    }
    if ranked.is_empty() {
        return out.line(format!("no items match {query:?}"));
    }
    feed.read(|facts, reader, _| {
        for (anchor, score) in ranked.iter().take(top) {
            out.line(format!("{score:7.3}  {}", summary(facts, reader, *anchor)?))?;
        }
        Ok(())
    })
}
