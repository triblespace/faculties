//! Projection of one Codex app-server rollout onto Archive's canonical block
//! DAG.
//!
//! Codex writes several overlapping views of a turn. `event_msg` user and
//! agent messages are the visible dialogue stream, while `agent_reasoning`
//! carries usable model reasoning. `response_item/message` mirrors dialogue
//! while also carrying harness-only context. This adapter projects the useful
//! event stream exactly once.
//!
//! The event stream has two spellings. Rollouts up to 2026-08 carry one
//! `event_msg` per event: `user_message` (`message`, `images`,
//! `local_images`), `agent_message` (`message`) and `agent_reasoning` (`text`,
//! one record per reasoning summary part). Rollouts from 2026-09 put an
//! `ordinal` on every record and carry the same three events as
//! `event_msg/item_completed`, whose `item.type` is `UserMessage` (`content`:
//! `text` parts, plus `image`/`localImage` pointers in Codex's input
//! protocol), `AgentMessage` (`content`: `Text` parts) or `Reasoning`
//! (`summary_text`: the summary parts, one string each). Both spellings
//! project to the same content facts. `Reasoning.raw_content` mirrors the old
//! `agent_reasoning_raw_content` event, which was never projected either.
//!
//! A Codex fork or resume replays its parent's records into a new file under
//! new timestamps. A node is its predecessors and its content, and a receipt
//! is the source namespace and the node, so a replayed message lands on the
//! parent's node and receipt; the replayed copy's time is not kept. The
//! file's first `session_meta` is its own; a 2025 resume follows it with
//! the header of every ancestor under the ancestor's own id. Those ids are
//! parse-only and never refuse the file: the replay converges with each
//! ancestor's own rollout by structure.
//!
//! Every record with content sits in the main chain in file order, which is
//! the order the model experienced it: the dialogue events, tool calls and
//! their outputs, harness context (developer and user-role `response_item`
//! messages), inter-agent messages, compaction summaries and `world_state`,
//! the last five perceived (`in`). Each fact is one node after the one
//! before it; acts and perceptions are the runs of one direction along that
//! chain. A tool output's node names the call node it answers; call ids and
//! envelope times stay out of every hashed text.
//!
//! Sealed tokens are kept as the bytes they are: a reasoning item's
//! `encrypted_content` (a token only the provider can decrypt) as THINKING
//! blob output, and a compaction's sealed history as THINKING blob input.
//!
//! No source bytes are stored. Skipped, with the reason:
//! `token_count`, `token_usage_record`, `task_started`, `task_complete`,
//! `turn_aborted`, `thread_settings_applied`, `inter_agent_communication_metadata`
//! and legacy `record_type/state` are bookkeeping; the summary of a
//! `response_item/reasoning` in a file with events mirrors the
//! `agent_reasoning`/`Reasoning` events (its sealed token is kept);
//! assistant `response_item` messages in a file with events mirror
//! `agent_message`; `*_begin`, `*_end`, `item_completed` tool items
//! (`CommandExecution`, `FileChange`, `McpToolCall`, ...) and `patch_apply_end`
//! are UI mirrors of the model-visible call and output items; a compaction's
//! `replacement_history` repeats earlier items plus sealed tokens;
//! `ghost_snapshot` holds git object references; `session_meta` and
//! `turn_context` are session state (the session id names the leaf, the model
//! annotates receipts; the first header's `id`, `thread_source`, `agent_path`
//! and `agent_nickname` annotate the leaves, exactly as spelled).
//!
//! A live rollout is planned at its last newline-terminated record; appends
//! are harmless and mutation of already observed bytes aborts before
//! `ArchiveImportWriter` can publish its COMMIT. In a rollout that writes
//! response items, a prompt's event at the tail whose response item is not
//! written yet is held back with what follows it, so a longer rollout only
//! appends nodes.

use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use anybytes::{Bytes, View};
use anyhow::{anyhow, bail, Context, Result};
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine as _;
use hifitime::Epoch;
use memchr::{memchr_iter, memmem};
use triblespace::core::import::scanner as sc;
use triblespace::core::inline::encodings::time::NsTAIInterval;
use triblespace::core::inline::{Inline, TryToInline};
use triblespace::core::trible::Fragment;
use triblespace::prelude::*;

use crate::archive_source::{
    json_document, json_elements, json_members, json_number, json_str, JsonNumber, SourceClaims,
    SourcePart, SourceRecord, ToolLink,
};
use crate::schemas::blockdag as schema;
use crate::{archive_source, files};

/// Observable projection accounting. Non-dialogue records are contracted, not
/// silently mistaken for additional messages.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ProjectionStats {
    /// Non-empty, newline-terminated JSONL records in the frozen prefix.
    pub records_seen: usize,
    /// Nodes emitted: one per fact, in the main chain.
    pub source_projections: usize,
    /// Ordered content parts emitted before set-level deduplication.
    pub content_parts: usize,
    /// Bookkeeping, mirrors and other rows that project to nothing.
    pub skipped_records: usize,
    /// Source timestamp strings that were present but not decodable.
    pub invalid_timestamps: usize,
    /// Data-URI assets whose bytes could not be decoded.
    pub undecodable_assets: usize,
    /// Tool outputs whose call the rollout does not hold.
    pub unresolved_tool_results: usize,
    /// User-message events dropped because a response item carries the same
    /// prompt (counted among `skipped_records` too).
    pub mirrored_prompts: usize,
    /// Records held back at the tail: a prompt's event whose response item is
    /// not yet written, and what follows it. They land on a later import.
    pub held_back_records: usize,
    /// The facts of those records: the nodes a later import adds for them.
    pub held_back_facts: usize,
}

/// One frozen rollout projection.
#[derive(Debug)]
pub struct ProjectedFile {
    pub source_path: PathBuf,
    pub fragment: Fragment,
    /// The part of `fragment` that is node identity; the rest annotates.
    pub identity: crate::blockdag::Identity,
    pub stats: ProjectionStats,
}

/// Result returned after the frozen source prefix reaches the sink.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ProjectionSummary {
    pub files_scanned: usize,
    pub fragments_emitted: usize,
    pub frozen_bytes: u64,
    /// A final non-newline record retained exactly but deferred semantically.
    pub trailing_bytes_ignored: u64,
    pub stats: ProjectionStats,
    /// The rollout's session, as its leaf names it: `session/<id>`.
    pub source_locator: String,
    /// The rollout as it was given.
    pub source_path: PathBuf,
    /// Complete lines of the frozen prefix that are not readable JSON, in
    /// file order. None of them is imported; the import continues past
    /// each one, and the receipt names it.
    pub damaged_lines: Vec<DamagedLine>,
}

/// One complete line of a rollout that is not readable JSON.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DamagedLine {
    /// Its line number, counting from 1.
    pub line: u64,
    /// Its bytes in the source, `start..end`, without the newline.
    pub start: u64,
    pub end: u64,
    pub damage: Damage,
}

/// What is known about a damaged line.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Damage {
    /// A write torn off and written again: the next line is a complete
    /// record with the same ordinal, and everything this line holds after
    /// its timestamp is a byte prefix of what the retry holds after its
    /// own. The retry is imported; only the first attempt's timestamp is
    /// not kept.
    Retried {
        ordinal: u64,
        retry_line: u64,
        retry_start: u64,
        retry_end: u64,
    },
    /// Not readable and not recovered: what it held is not known.
    Unreadable {
        /// Every byte of the line is NUL.
        all_nul: bool,
        /// Why the JSON reader refused it.
        reason: String,
    },
}

#[derive(Clone, Debug)]
struct PrefixPlan {
    session_id: String,
    /// The file carries an `event_msg` stream, which is then the dialogue.
    has_events: bool,
    /// The legacy bare format: a header line, then bare response items.
    legacy: bool,
    /// Creation time (Unix ms) of a fork that opens by replaying its
    /// parent's records; `None` for a file that replays nothing.
    fork_start_ms: Option<i64>,
    /// What the rollout's own `session_meta` says about its thread.
    labels: ThreadLabels,
    observed_bytes: u64,
    complete_bytes: u64,
    trailing_bytes: u64,
    digest: [u8; 32],
}

/// What a rollout's own (first) `session_meta` says about its thread, each
/// exactly as spelled there and only when present: `id` (the thread; a
/// subagent's `session_id` is its root's), `thread_source` (`user` or
/// `subagent`), `agent_path` and `agent_nickname`. They annotate the leaves;
/// none is ever derived from anything else.
#[derive(Clone, Debug, Default)]
struct ThreadLabels {
    thread_id: Option<String>,
    thread_source: Option<String>,
    agent_path: Option<String>,
    agent_nickname: Option<String>,
}

#[derive(Clone, Copy, Debug)]
struct LineScan {
    complete_bytes: u64,
    records_seen: usize,
}

struct Projector<'a> {
    source_path: &'a Path,
    has_events: bool,
    legacy: bool,
    current_model: Option<String>,
    /// Every record with content, in file order: the main chain, linked and
    /// linked by [`Projector::chain`].
    records: Vec<SourceRecord>,
    /// For each record, the prompt texts of a user-message event; `None`
    /// for every other record.
    event_prompts: Vec<Option<Vec<String>>>,
    /// Text the model was given in user-role response items.
    response_prompts: std::collections::HashSet<String>,
    /// The rollout writes response items at all: a prompt's event is then
    /// mirrored by the response item that carries it.
    response_items: bool,
    /// The rollout is known finished: nothing at its tail is held back.
    finished: bool,
    /// Inside a fork's replay of its parent: record times are the copy's,
    /// not the event's, and are not kept.
    replaying: bool,
    fork_start_ms: i64,
    last_ms: i64,
    stats: ProjectionStats,
}

#[derive(Default)]
struct CodexRecord {
    record_type: Option<View<str>>,
    timestamp: Option<View<str>>,
    payload: Option<CodexPayload>,
}

#[derive(Default)]
struct CodexPayload {
    payload_type: Option<View<str>>,
    id: Option<View<str>>,
    session_id: Option<View<str>>,
    model: Option<View<str>>,
    message: Option<View<str>>,
    text: Option<View<str>>,
    images: Vec<View<str>>,
    local_images: Vec<View<str>>,
    audio: Vec<View<str>>,
    local_audio: Vec<View<str>>,
    item: Option<CodexItem>,
}

/// The `item` of a 2026-09 `event_msg/item_completed` record.
#[derive(Default)]
struct CodexItem {
    item_type: Option<View<str>>,
    content: Vec<ItemContent>,
    summary_text: Vec<View<str>>,
}

/// One element of an item's `content` array.
#[derive(Default)]
struct ItemContent {
    content_type: Option<View<str>>,
    text: Option<View<str>>,
    image_url: Option<View<str>>,
    url: Option<View<str>>,
    path: Option<View<str>>,
}

/// Project one explicit Codex rollout file.
///
/// Recursive session-directory ingestion is intentionally absent: Codex child
/// rollouts replay large parent prefixes, and a normal local installation can
/// contain hundreds of gigabytes of them. Callers choose each lived stream
/// deliberately. Records are emitted as bounded fragments as soon as they are
/// projected from the frozen prefix, then the leaf annotation. Callers must
/// stage every emitted fragment and publish only after this function returns
/// successfully.
pub fn project_path<F>(path: &Path, emit: F) -> Result<ProjectionSummary>
where
    F: FnMut(ProjectedFile) -> Result<()>,
{
    project_path_finished(path, None, emit)
}

/// [`project_path`], treating a rollout last modified before
/// `finished_before` as finished: a prompt's event at its tail is emitted
/// rather than held back, exactly as if a later record had shown it is no
/// mirror. The modification time only decides WHEN that event is emitted,
/// never what any node or receipt is: identity stays free of time.
pub fn project_path_finished<F>(
    path: &Path,
    finished_before: Option<std::time::SystemTime>,
    emit: F,
) -> Result<ProjectionSummary>
where
    F: FnMut(ProjectedFile) -> Result<()>,
{
    if path.is_dir() {
        bail!(
            "Codex Archive import requires one explicit rollout JSONL file; recursive session-directory ingestion is intentionally unsupported"
        );
    }

    let plan = plan_prefix(path)?;
    let frozen = archive_source::freeze_prefix(path, plan.observed_bytes)?;
    if frozen.digest != plan.digest {
        bail!(
            "Codex rollout {} changed inside its planned prefix before projection",
            path.display()
        );
    }
    // Read after the records, so a write after them can only make the file
    // look unfinished, never flush a tail the frozen prefix leaves open.
    let finished = match finished_before {
        Some(cutoff) => {
            std::fs::metadata(path)
                .and_then(|metadata| metadata.modified())
                .with_context(|| format!("read the modification time of {}", path.display()))?
                < cutoff
        }
        None => false,
    };
    project_planned(path, plan, frozen, finished, emit)
}

fn project_planned<F>(
    path: &Path,
    plan: PrefixPlan,
    frozen: archive_source::FrozenSource,
    finished: bool,
    mut emit: F,
) -> Result<ProjectionSummary>
where
    F: FnMut(ProjectedFile) -> Result<()>,
{
    let mut projector = Projector {
        source_path: path,
        has_events: plan.has_events,
        legacy: plan.legacy,
        current_model: None,
        records: Vec::new(),
        event_prompts: Vec::new(),
        response_prompts: Default::default(),
        response_items: false,
        finished,
        replaying: plan.fork_start_ms.is_some(),
        fork_start_ms: plan.fork_start_ms.unwrap_or(0),
        last_ms: plan.fork_start_ms.unwrap_or(0),
        stats: ProjectionStats::default(),
    };
    let mut damaged_lines = Vec::new();
    let projected = scan_readable_prefix(&frozen.bytes, path, &mut damaged_lines, |line, raw| {
        projector.project_record(line, raw)
    })?;
    if projected.complete_bytes != plan.complete_bytes {
        bail!(
            "Codex rollout {} frozen-prefix length changed during projection",
            path.display()
        );
    }
    projector.stats.records_seen = projected.records_seen;

    // One whole node per fact; the session id and path
    // annotate the file's leaf only.
    let mut fragments_emitted = 0usize;
    let common = archive_source::project_records(
        schema::source_projection::SOURCE_CODEX,
        path,
        projector.chain(),
        archive_source::UnitAnnotations {
            source_locator: Some(format!("session/{}", plan.session_id)),
            raw_agent_name: plan.labels.agent_nickname.clone(),
            source_thread: plan
                .labels
                .thread_id
                .as_ref()
                .map(|id| format!("thread/{id}")),
            raw_thread_source: plan.labels.thread_source.clone(),
            raw_agent_path: plan.labels.agent_path.clone(),
        },
        |projected| {
            fragments_emitted += 1;
            emit(ProjectedFile {
                source_path: path.to_path_buf(),
                fragment: projected.fragment,
                identity: projected.identity,
                stats: ProjectionStats::default(),
            })
        },
    )?;
    let mut stats = projector.stats;
    stats.source_projections = common.projections_emitted;
    stats.content_parts = common.content_parts;
    stats.unresolved_tool_results = common.unresolved_tool_results;
    Ok(ProjectionSummary {
        files_scanned: 1,
        fragments_emitted,
        frozen_bytes: plan.observed_bytes,
        trailing_bytes_ignored: plan.trailing_bytes,
        stats,
        source_locator: format!("session/{}", plan.session_id),
        source_path: path.to_path_buf(),
        damaged_lines,
    })
}

/// What the planning pass learns from the records of one rollout.
#[derive(Default)]
struct PlanScan {
    session_id: Option<String>,
    legacy_id: Option<String>,
    has_events: bool,
    first: bool,
    /// Leading `session_meta` records; a fork names its ancestors after itself.
    metas: usize,
    first_meta_ms: Option<i64>,
    forked: bool,
    /// Headers naming another session than the rollout's own: ancestors a
    /// resume or fork replays.
    ancestor_sessions: usize,
    /// The first header's thread labels.
    labels: ThreadLabels,
}

impl PlanScan {
    fn observe(&mut self, raw: &[u8], path: &Path) -> Result<()> {
        let first = !self.first;
        self.first = true;
        if contains(raw, b"\"event_msg\"") {
            self.has_events = true;
        }
        if first && !contains(raw, b"\"payload\"") {
            // The legacy bare format opens with a header naming the session.
            if let Ok(header) = json_document(Bytes::from_source(raw.to_vec())) {
                let [id] = json_members(&header, ["id"]);
                self.legacy_id = id
                    .as_ref()
                    .and_then(json_str)
                    .filter(|id| !id.as_ref().trim().is_empty())
                    .map(|id| id.as_ref().to_owned());
                self.labels.thread_id = self.legacy_id.clone();
            }
        }
        if !contains(raw, b"\"session_meta\"") {
            return Ok(());
        }
        let raw = Bytes::from_source(raw.to_vec());
        if json_syntax(&raw).is_err() {
            // Not readable: the projection leaves it out and reports it.
            return Ok(());
        }
        let record = parse_record(raw.clone(), path)?;
        if record.record_type.as_deref() != Some("session_meta") {
            return Ok(());
        }
        self.metas += 1;
        if self.metas == 1 {
            self.first_meta_ms = record
                .timestamp
                .as_deref()
                .and_then(parse_iso_timestamp)
                .map(epoch_ms);
            let payload = json_document(raw).ok().and_then(|value| {
                let [payload] = json_members(&value, ["payload"]);
                payload
            });
            let [forked_from, thread, source, path, nickname] = match &payload {
                Some(payload) => json_members(
                    payload,
                    [
                        "forked_from_id",
                        "id",
                        "thread_source",
                        "agent_path",
                        "agent_nickname",
                    ],
                ),
                None => Default::default(),
            };
            self.forked = forked_from
                .as_ref()
                .and_then(json_str)
                .is_some_and(|id| !id.as_ref().trim().is_empty());
            let label = |value: &Option<Bytes>| {
                value
                    .as_ref()
                    .and_then(json_str)
                    .filter(|value| !value.as_ref().trim().is_empty())
                    .map(|value| value.as_ref().to_owned())
            };
            self.labels = ThreadLabels {
                thread_id: label(&thread),
                thread_source: label(&source),
                agent_path: label(&path),
                agent_nickname: label(&nickname),
            };
        }
        let payload = record
            .payload
            .as_ref()
            .ok_or_else(|| anyhow!("Codex session_meta has no object field \"payload\""))?;
        let id = consistent_session_id(payload)?;
        // The first header is the rollout's own. A resume or fork written
        // before `session_id` existed (2025) names each ancestor after it
        // under the ancestor's own id and replays the ancestor's history;
        // provider ids are parse-only, so a later header never decides
        // identity: the replay converges with the ancestor's own rollout by
        // structure, and this rollout's continuation follows it.
        if self.session_id.is_none() {
            self.session_id = Some(id);
        } else if self.session_id.as_ref() != Some(&id) {
            self.ancestor_sessions += 1;
        }
        Ok(())
    }

    /// The session id, whether the file is in the legacy bare format,
    /// whether it carries events, and a replaying fork's creation time.
    fn finish(self, path: &Path) -> Result<(String, bool, bool, Option<i64>, ThreadLabels)> {
        let fork_start_ms = (self.forked || self.metas >= 2)
            .then_some(self.first_meta_ms)
            .flatten();
        match (self.session_id, self.legacy_id) {
            (Some(id), _) => Ok((id, false, self.has_events, fork_start_ms, self.labels)),
            (None, Some(id)) => Ok((id, true, self.has_events, None, self.labels)),
            (None, None) => bail!(
                "Codex rollout {} has no stable session_meta.payload.id/session_id or legacy header id in its complete prefix",
                path.display()
            ),
        }
    }
}

/// Project resident immutable rollout bytes. Like live-file imports, a trailing
/// non-newline record is retained exactly but deferred semantically. The source
/// name is provenance only; local media pointers are never opened.
pub fn project_bytes<F>(source_name: &str, bytes: Bytes, emit: F) -> Result<ProjectionSummary>
where
    F: FnMut(ProjectedFile) -> Result<()>,
{
    let path = Path::new(source_name);
    let mut planned = PlanScan::default();
    let scan = scan_frozen_prefix(&bytes, path, |_line, raw| {
        planned.observe(raw.as_ref(), path)
    })?;
    let (session_id, legacy, has_events, fork_start_ms, labels) = planned.finish(path)?;
    let observed_bytes = u64::try_from(bytes.len()).context("resident Codex length exceeds u64")?;
    let digest = *blake3::hash(bytes.as_ref()).as_bytes();
    let plan = PrefixPlan {
        session_id,
        has_events,
        legacy,
        fork_start_ms,
        labels,
        observed_bytes,
        complete_bytes: scan.complete_bytes,
        trailing_bytes: observed_bytes.saturating_sub(scan.complete_bytes),
        digest,
    };
    project_planned(
        path,
        plan,
        archive_source::FrozenSource { bytes, digest },
        false,
        emit,
    )
}

fn plan_prefix(path: &Path) -> Result<PrefixPlan> {
    let source_len = File::open(path)
        .with_context(|| format!("open Codex rollout {}", path.display()))?
        .metadata()
        .with_context(|| format!("stat Codex rollout {}", path.display()))?
        .len();
    let mut planned = PlanScan::default();
    let (scan, digest) = scan_prefix(path, source_len, |_line, raw| planned.observe(raw, path))?;
    let (session_id, legacy, has_events, fork_start_ms, labels) = planned.finish(path)?;
    Ok(PrefixPlan {
        session_id,
        has_events,
        legacy,
        fork_start_ms,
        labels,
        observed_bytes: source_len,
        complete_bytes: scan.complete_bytes,
        trailing_bytes: source_len.saturating_sub(scan.complete_bytes),
        digest,
    })
}

fn scan_prefix<F>(path: &Path, byte_limit: u64, mut visit: F) -> Result<(LineScan, [u8; 32])>
where
    F: FnMut(u64, &[u8]) -> Result<()>,
{
    let file =
        File::open(path).with_context(|| format!("open Codex rollout {}", path.display()))?;
    let actual_len = file
        .metadata()
        .with_context(|| format!("stat Codex rollout {}", path.display()))?
        .len();
    if actual_len < byte_limit {
        bail!(
            "Codex rollout {} shrank from frozen length {byte_limit} to {actual_len}",
            path.display()
        );
    }
    let mut reader = BufReader::new(file.take(byte_limit));
    let mut buffer = Vec::new();
    let mut line = 0u64;
    let mut complete_bytes = 0u64;
    let mut records_seen = 0usize;
    let mut digest = blake3::Hasher::new();
    loop {
        buffer.clear();
        let read = reader
            .read_until(b'\n', &mut buffer)
            .with_context(|| format!("read Codex rollout {}", path.display()))?;
        if read == 0 {
            break;
        }
        // Retain/hash the entire observed file. A final non-newline row is
        // exact source evidence even though it is not yet a semantic record.
        digest.update(&buffer);
        if !buffer.ends_with(b"\n") {
            break;
        }
        line = line
            .checked_add(1)
            .ok_or_else(|| anyhow!("Codex rollout has more than u64::MAX lines"))?;
        complete_bytes = complete_bytes
            .checked_add(u64::try_from(read).expect("one read length fits u64"))
            .ok_or_else(|| anyhow!("Codex rollout complete prefix exceeds u64 bytes"))?;
        let raw = &buffer[..buffer.len() - 1];
        if trim_ascii_whitespace(raw).is_empty() {
            continue;
        }
        records_seen += 1;
        let start = complete_bytes - u64::try_from(read).expect("one read length fits u64");
        visit(line, raw).with_context(|| {
            format!(
                "{} line {line} (bytes {start}..{})",
                path.display(),
                complete_bytes - 1
            )
        })?;
    }
    Ok((
        LineScan {
            complete_bytes,
            records_seen,
        },
        *digest.finalize().as_bytes(),
    ))
}

/// Scan the immutable snapshot without allocating a buffer for every JSONL
/// row. Each callback receives a zero-copy view backed by the frozen mapping.
fn scan_frozen_prefix<F>(frozen: &Bytes, path: &Path, mut visit: F) -> Result<LineScan>
where
    F: FnMut(u64, Bytes) -> Result<()>,
{
    let mut records_seen = 0usize;
    let mut complete = 0usize;
    for (line, start, end) in frozen_lines(frozen) {
        complete = end + 1;
        let raw = frozen.slice(start..end);
        if trim_ascii_whitespace(raw.as_ref()).is_empty() {
            continue;
        }
        records_seen += 1;
        visit(line, raw).with_context(|| line_context(path, line, start, end))?;
    }
    Ok(LineScan {
        complete_bytes: u64::try_from(complete).expect("frozen complete prefix length fits u64"),
        records_seen,
    })
}

/// [`scan_frozen_prefix`] for the projection: a complete line that is not
/// readable JSON is not visited. It is reported in `damaged`, as a torn
/// write recovered from its retry when it is exactly that, and as
/// unreadable otherwise, and the scan goes on.
fn scan_readable_prefix<F>(
    frozen: &Bytes,
    path: &Path,
    damaged: &mut Vec<DamagedLine>,
    mut visit: F,
) -> Result<LineScan>
where
    F: FnMut(u64, Bytes) -> Result<()>,
{
    let mut records_seen = 0usize;
    let mut complete = 0usize;
    let mut previous: Option<(usize, usize)> = None;
    let mut lines = frozen_lines(frozen).peekable();
    while let Some((line, start, end)) = lines.next() {
        complete = end + 1;
        let before = previous.replace((start, end));
        let raw = frozen.slice(start..end);
        if trim_ascii_whitespace(raw.as_ref()).is_empty() {
            continue;
        }
        records_seen += 1;
        let error = match json_syntax(&raw) {
            Ok(()) => {
                visit(line, raw).with_context(|| line_context(path, line, start, end))?;
                continue;
            }
            Err(error) => error,
        };
        let text = frozen.as_ref();
        let retried = lines
            .peek()
            .and_then(|&(retry_line, retry_start, retry_end)| {
                let ordinal = torn_retry(
                    before.map(|(start, end)| &text[start..end]),
                    &raw,
                    &frozen.slice(retry_start..retry_end),
                )?;
                Some(Damage::Retried {
                    ordinal,
                    retry_line,
                    retry_start: retry_start as u64,
                    retry_end: retry_end as u64,
                })
            });
        damaged.push(DamagedLine {
            line,
            start: start as u64,
            end: end as u64,
            damage: retried.unwrap_or_else(|| Damage::Unreadable {
                all_nul: raw.iter().all(|byte| *byte == 0),
                reason: error.to_string(),
            }),
        });
    }
    Ok(LineScan {
        complete_bytes: u64::try_from(complete).expect("frozen complete prefix length fits u64"),
        records_seen,
    })
}

/// Whether a line is one JSON value by the grammar alone: UTF-8, one
/// value, nothing but whitespace after it. Every byte is read, however
/// deep the nesting: open containers are kept on an explicit stack, not
/// the call stack. A number outside the importer's range or nesting
/// deeper than it reads is still readable here; the importer then
/// refuses that record by its line and bytes, as it did before, rather
/// than leaving it out.
fn json_syntax(raw: &Bytes) -> std::result::Result<(), sc::ScanError> {
    /// A member's key and colon, leaving the cursor at its value.
    fn key(bytes: &mut Bytes) -> std::result::Result<(), sc::ScanError> {
        sc::skip_ws(bytes);
        sc::parse_string(bytes)?;
        sc::skip_ws(bytes);
        sc::expect(bytes, b':')?;
        sc::skip_ws(bytes);
        Ok(())
    }
    std::str::from_utf8(raw.as_ref()).map_err(|_| scan_syntax("JSON is not UTF-8"))?;
    let mut bytes = raw.clone();
    // The containers still open, innermost last: the closer each expects.
    let mut open: Vec<u8> = Vec::new();
    sc::skip_ws(&mut bytes);
    'value: loop {
        // The cursor is at a value.
        match bytes.first().copied() {
            Some(opener @ (b'{' | b'[')) => {
                let closer = if opener == b'{' { b'}' } else { b']' };
                bytes.pop_front();
                sc::skip_ws(&mut bytes);
                if bytes.first() == Some(&closer) {
                    bytes.pop_front();
                } else {
                    open.push(closer);
                    if closer == b'}' {
                        key(&mut bytes)?;
                    }
                    continue 'value;
                }
            }
            // A scalar: no nesting, so the scanner reads it whole.
            _ => sc::skip_value(&mut bytes)?,
        }
        // A value is complete: separate or close.
        while let Some(&closer) = open.last() {
            sc::skip_ws(&mut bytes);
            match bytes.pop_front() {
                Some(b',') => {
                    if closer == b'}' {
                        key(&mut bytes)?;
                    } else {
                        sc::skip_ws(&mut bytes);
                    }
                    continue 'value;
                }
                Some(byte) if byte == closer => {
                    open.pop();
                }
                _ if closer == b'}' => return Err(scan_syntax("expected ',' or '}' in object")),
                _ => return Err(scan_syntax("expected ',' or ']' in array")),
            }
        }
        break;
    }
    sc::skip_ws(&mut bytes);
    if !bytes.is_empty() {
        return Err(scan_syntax("trailing bytes after JSON value"));
    }
    Ok(())
}

/// Every newline-terminated line: its number from 1, and its bytes
/// `start..end` without the newline.
fn frozen_lines(frozen: &Bytes) -> impl Iterator<Item = (u64, usize, usize)> + '_ {
    let mut start = 0usize;
    memchr_iter(b'\n', frozen.as_ref())
        .zip(1u64..)
        .map(move |(newline, line)| {
            let range = (line, start, newline);
            start = newline + 1;
            range
        })
}

fn line_context(path: &Path, line: u64, start: usize, end: usize) -> String {
    format!("{} line {line} (bytes {start}..{end})", path.display())
}

/// The ordinal of a torn write whose retry is `next`: `torn` is not
/// readable, `next` is a readable record, both carry the same ordinal
/// right after the timestamp, and what `torn` holds after its timestamp
/// is a strict byte prefix of what `next` holds after its own. `None` when
/// any of that fails, or when the line before `torn` is another torn
/// attempt at the same record: which attempt the retry answers is then
/// not known.
fn torn_retry(before: Option<&[u8]>, torn: &[u8], next: &Bytes) -> Option<u64> {
    let torn_body = after_timestamp(torn)?;
    let retry_body = after_timestamp(next.as_ref())?;
    if torn_body.len() >= retry_body.len() || !retry_body.starts_with(torn_body) {
        return None;
    }
    let ordinal = leading_ordinal(torn_body)?;
    let record = json_document(next.clone()).ok()?;
    let [kind, retry_ordinal] = json_members(&record, ["type", "ordinal"]);
    json_str(&kind?)?;
    let retry_ordinal = match json_number(&retry_ordinal?)? {
        JsonNumber::PosInt(ordinal) => ordinal,
        _ => return None,
    };
    if retry_ordinal != ordinal {
        return None;
    }
    let earlier_attempt = before
        .and_then(after_timestamp)
        .is_some_and(|body| body.len() < retry_body.len() && retry_body.starts_with(body));
    (!earlier_attempt).then_some(ordinal)
}

/// What a line holds after a leading `{"timestamp":"..."` field.
fn after_timestamp(line: &[u8]) -> Option<&[u8]> {
    let rest = line.strip_prefix(b"{\"timestamp\":\"")?;
    let close = rest.iter().position(|byte| *byte == b'"')?;
    if rest[..close].contains(&b'\\') {
        return None;
    }
    Some(&rest[close + 1..])
}

/// The ordinal a body opens with, `,"ordinal":N` followed by `,` or `}`.
fn leading_ordinal(body: &[u8]) -> Option<u64> {
    let digits = body.strip_prefix(b",\"ordinal\":")?;
    let length = digits
        .iter()
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    if length == 0 || (length > 1 && digits[0] == b'0') {
        return None;
    }
    if !matches!(digits.get(length), Some(b',' | b'}')) {
        return None;
    }
    std::str::from_utf8(&digits[..length]).ok()?.parse().ok()
}

impl Projector<'_> {
    /// End a fork's replay at its own first turn: a turn that starts at or
    /// after the fork's creation, or a pause the bulk copy never makes.
    fn observe_replay(&mut self, raw: &Bytes) {
        if contains(raw.as_ref(), b"\"session_meta\"") {
            return;
        }
        let at = line_ms(raw.as_ref());
        if let Some(at) = at {
            if at > self.last_ms + 3_000 {
                self.replaying = false;
                return;
            }
            self.last_ms = self.last_ms.max(at);
        }
        let turn_start = if contains(raw.as_ref(), b"\"task_started\"")
            || contains(raw.as_ref(), b"\"turn_context\"")
        {
            json_document(raw.clone()).ok().and_then(|value| {
                let [payload] = json_members(&value, ["payload"]);
                let [started_at, turn_id] = json_members(&payload?, ["started_at", "turn_id"]);
                started_at
                    .as_ref()
                    .and_then(json_number)
                    .and_then(JsonNumber::as_i64)
                    // A start too large for milliseconds is no start: fall back to
                    // the turn id rather than wrap.
                    .and_then(|seconds| seconds.checked_mul(1_000))
                    .or_else(|| json_str(&turn_id?).and_then(|id| uuid_v7_ms(id.as_ref())))
            })
        } else {
            None
        };
        if turn_start.is_some_and(|start| start >= self.fork_start_ms - 1_000) {
            self.replaying = false;
        }
    }

    fn project_record(&mut self, _line: u64, raw: Bytes) -> Result<()> {
        if self.replaying {
            self.observe_replay(&raw);
        }
        if self.legacy {
            return self.project_item_line(raw);
        }
        if contains(raw.as_ref(), b"\"turn_context\"") {
            let record = parse_record(raw.clone(), self.source_path)?;
            if record.record_type.as_deref() == Some("turn_context") {
                self.current_model = record
                    .payload
                    .as_ref()
                    .and_then(|payload| payload.model.as_deref())
                    .filter(|model| !model.trim().is_empty())
                    .map(ToString::to_string);
                self.stats.skipped_records += 1;
                return Ok(());
            }
        }

        if !contains(raw.as_ref(), b"\"event_msg\"") {
            return self.project_item_line(raw);
        }
        let record = parse_record(raw.clone(), self.source_path)?;
        if record.record_type.as_deref() != Some("event_msg") {
            return self.project_item_line(raw);
        }
        let payload = record
            .payload
            .as_ref()
            .ok_or_else(|| anyhow!("Codex event_msg has no object field \"payload\""))?;
        let (parts, raw_role) = match payload.payload_type.as_deref() {
            Some("user_message") => (
                project_message_parts(
                    payload,
                    schema::content_fact::direction::IN,
                    &mut self.stats,
                ),
                "user_message",
            ),
            Some("agent_message") => (
                project_message_parts(
                    payload,
                    schema::content_fact::direction::OUT,
                    &mut self.stats,
                ),
                "agent_message",
            ),
            Some("agent_reasoning") => (project_reasoning_parts(payload), "agent_reasoning"),
            Some("item_completed") => {
                let Some(item) = payload.item.as_ref() else {
                    self.stats.skipped_records += 1;
                    return Ok(());
                };
                match item.item_type.as_deref() {
                    Some("UserMessage") => (
                        project_item_message_parts(
                            item,
                            schema::content_fact::direction::IN,
                            &mut self.stats,
                        ),
                        "UserMessage",
                    ),
                    Some("AgentMessage") => (
                        project_item_message_parts(
                            item,
                            schema::content_fact::direction::OUT,
                            &mut self.stats,
                        ),
                        "AgentMessage",
                    ),
                    Some("Reasoning") => (project_item_reasoning_parts(item), "Reasoning"),
                    _ => {
                        self.stats.skipped_records += 1;
                        return Ok(());
                    }
                }
            }
            _ => {
                self.stats.skipped_records += 1;
                return Ok(());
            }
        };
        let timestamp = self.timestamp(record.timestamp.as_deref());
        let prompt = matches!(raw_role, "user_message" | "UserMessage").then(|| {
            parts
                .iter()
                .filter_map(|part| match part {
                    SourcePart::Text {
                        modality, value, ..
                    } if *modality == schema::content_fact::modality::TEXT => {
                        Some(value.as_ref().trim().to_owned())
                    }
                    _ => None,
                })
                .collect()
        });
        if self.push(parts, Vec::new(), raw_role, timestamp) {
            *self
                .event_prompts
                .last_mut()
                .expect("a pushed record has a prompt slot") = prompt;
        }
        Ok(())
    }

    fn timestamp(&mut self, value: Option<&str>) -> Option<Inline<NsTAIInterval>> {
        value
            .and_then(|value| match parse_iso_timestamp(value) {
                Some(timestamp) => Some(timestamp),
                None => {
                    self.stats.invalid_timestamps += 1;
                    None
                }
            })
            .and_then(epoch_interval)
    }

    /// Put one record with content on the main chain. Role and model ride
    /// with its receipt; its time is kept unless it is a fork's replayed
    /// copy, whose time records a tool copying lines rather than anything
    /// that happened. Time never enters the block, because Codex restamps
    /// replayed records. Returns whether the record had content.
    fn push(
        &mut self,
        parts: Vec<SourcePart>,
        links: Vec<(usize, ToolLink)>,
        raw_role: &str,
        timestamp: Option<Inline<NsTAIInterval>>,
    ) -> bool {
        if parts.is_empty() {
            self.stats.skipped_records += 1;
            return false;
        }
        let mut record = SourceRecord::new(
            archive_source::owned_text(format!("record/{}", self.records.len())),
            Vec::new(),
            parts,
        );
        record.links = links;
        record.claims = SourceClaims {
            timestamp: if self.replaying { None } else { timestamp },
            raw_role: Some(archive_source::owned_text(raw_role.to_owned())),
            raw_model: self.current_model.clone().map(archive_source::owned_text),
            ..SourceClaims::default()
        };
        self.records.push(record);
        self.event_prompts.push(None);
        true
    }

    /// The main chain: every record after the one before it.
    ///
    /// A user-message event is the UI's notice of a prompt; what the model was
    /// given is the user-role response item carrying the same text. The
    /// event is kept only where no response item carries its prompt (formats
    /// without response items), so a prompt is never perceived twice.
    ///
    /// In a rollout that writes response items, an event whose response item
    /// is not written yet, with nothing the model produced after it, is a
    /// live tail: whether the event is a mirror is not known yet. It is held
    /// back with everything after it, so a later import appends rather than
    /// leaving a dead end.
    fn chain(&mut self) -> Vec<SourceRecord> {
        let mut records = std::mem::take(&mut self.records);
        let prompts = std::mem::take(&mut self.event_prompts);
        let response_prompts = std::mem::take(&mut self.response_prompts);
        let mirrored = |texts: &Vec<String>| {
            !texts.is_empty() && texts.iter().all(|text| response_prompts.contains(text))
        };
        let produced_after = |index: usize| {
            records[index + 1..].iter().any(|record| {
                record
                    .parts
                    .iter()
                    .any(|part| part.direction() == schema::content_fact::direction::OUT)
            })
        };
        let held = (self.response_items && !self.finished)
            .then(|| {
                prompts.iter().enumerate().position(|(index, prompt)| {
                    prompt
                        .as_ref()
                        .is_some_and(|texts| !texts.is_empty() && !mirrored(texts))
                        && !produced_after(index)
                })
            })
            .flatten();
        if let Some(index) = held {
            for record in records.drain(index..) {
                self.stats.held_back_records += 1;
                self.stats.held_back_facts += record.parts.len();
            }
        }
        let mut chained: Vec<SourceRecord> = Vec::with_capacity(records.len());
        for (mut record, prompt) in records.into_iter().zip(prompts) {
            if let Some(texts) = prompt {
                if mirrored(&texts) {
                    self.stats.mirrored_prompts += 1;
                    self.stats.skipped_records += 1;
                    continue;
                }
            }
            record.predecessors = chained
                .last()
                .map(|previous| previous.locator.clone())
                .into_iter()
                .collect();
            chained.push(record);
        }
        chained
    }

    /// Project one non-event record: a response item, a compaction, a world
    /// state, or (legacy format) a bare response item.
    fn project_item_line(&mut self, raw: Bytes) -> Result<()> {
        let cheap = raw.as_ref();
        if !self.legacy
            && !contains(cheap, b"\"response_item\"")
            && !contains(cheap, b"\"compacted\"")
            && !contains(cheap, b"\"world_state\"")
        {
            self.stats.skipped_records += 1;
            return Ok(());
        }
        let value = json_document(raw)
            .with_context(|| format!("parse Codex record in {}", self.source_path.display()))?;
        let [kind, payload, timestamp] = json_members(&value, ["type", "payload", "timestamp"]);
        let kind = kind.as_ref().and_then(json_str);
        let (kind, payload) = if self.legacy {
            ("response_item", value)
        } else {
            (
                kind.as_ref().map_or("", |kind| kind.as_ref()),
                payload.unwrap_or_else(|| Bytes::from_source(&b"null"[..])),
            )
        };
        let [payload_timestamp] = json_members(&payload, ["timestamp"]);
        let timestamp = timestamp
            .as_ref()
            .and_then(json_str)
            .or_else(|| payload_timestamp.as_ref().and_then(json_str));
        let timestamp = self.timestamp(timestamp.as_ref().map(|timestamp| timestamp.as_ref()));
        match kind {
            "response_item" => self.response_item(&payload, timestamp),
            "compacted" => {
                // A compaction is what the model is shown in place of its
                // history: its summary and its sealed state are perceived.
                let mut parts = Vec::new();
                let [message, history] = json_members(&payload, ["message", "replacement_history"]);
                if let Some(message) = message
                    .as_ref()
                    .and_then(json_str)
                    .filter(|message| !message.as_ref().trim().is_empty())
                {
                    parts.push(text_part(
                        schema::content_fact::modality::TEXT,
                        schema::content_fact::direction::IN,
                        message.as_ref(),
                    ));
                }
                // The sealed compaction tokens; the rest of the replacement
                // history repeats items the file already holds.
                for token in history
                    .as_ref()
                    .and_then(json_elements)
                    .into_iter()
                    .flatten()
                    .filter_map(|item| {
                        let [token] = json_members(&item, ["encrypted_content"]);
                        json_str(&token?)
                    })
                    .filter(|token| !token.as_ref().is_empty())
                {
                    parts.push(sealed(
                        token.as_ref(),
                        schema::content_fact::sealed::OPENAI_COMPACTION,
                        schema::content_fact::direction::IN,
                    ));
                }
                self.push(parts, Vec::new(), "compacted", timestamp);
                Ok(())
            }
            "world_state" => {
                let parts = event_parts(
                    canonical_value(&payload)?,
                    schema::content_fact::direction::IN,
                );
                self.push(parts, Vec::new(), "world_state", timestamp);
                Ok(())
            }
            _ => {
                self.stats.skipped_records += 1;
                Ok(())
            }
        }
    }

    fn response_item(
        &mut self,
        payload: &Bytes,
        timestamp: Option<Inline<NsTAIInterval>>,
    ) -> Result<()> {
        self.response_items = true;
        let [kind, role, content, summary, encrypted, output, call_id] = json_members(
            payload,
            [
                "type",
                "role",
                "content",
                "summary",
                "encrypted_content",
                "output",
                "call_id",
            ],
        );
        let kind = kind.as_ref().and_then(json_str);
        let kind = kind.as_ref().map_or("", |kind| kind.as_ref());
        let call_id = call_id.as_ref().and_then(json_str);
        match kind {
            "message" => {
                let role = role.as_ref().and_then(json_str);
                let role = role.as_ref().map_or("", |role| role.as_ref());
                let direction = if role == "assistant" {
                    schema::content_fact::direction::OUT
                } else {
                    schema::content_fact::direction::IN
                };
                if self.has_events && role == "assistant" {
                    // The event stream carries the assistant's words.
                    self.stats.skipped_records += 1;
                    return Ok(());
                }
                // User-role items are the typed prompt and the harness
                // context around it; developer and system items are
                // instructions. All of it is what the model saw.
                if role == "user" {
                    for entry in content
                        .as_ref()
                        .and_then(json_elements)
                        .into_iter()
                        .flatten()
                    {
                        let [text] = json_members(&entry, ["text"]);
                        if let Some(text) = text.as_ref().and_then(json_str) {
                            self.response_prompts
                                .insert(text.as_ref().trim().to_owned());
                        }
                    }
                }
                let parts = response_content_parts(
                    content.as_ref(),
                    schema::content_fact::modality::TEXT,
                    direction,
                    &mut self.stats,
                )?;
                self.push(parts, Vec::new(), role, timestamp);
                Ok(())
            }
            "reasoning" => {
                // Readable reasoning, then the sealed token: one act with the
                // rest of the model's response.
                let mut parts = Vec::new();
                if !self.has_events {
                    // In a file with events the summary is the events'
                    // reasoning; only the sealed token is new here.
                    for field in [&summary, &content] {
                        for entry in field.as_ref().and_then(json_elements).into_iter().flatten() {
                            let [text] = json_members(&entry, ["text"]);
                            let Some(text) = text
                                .as_ref()
                                .and_then(json_str)
                                .filter(|text| !text.as_ref().trim().is_empty())
                            else {
                                continue;
                            };
                            parts.push(text_part(
                                schema::content_fact::modality::THINKING,
                                schema::content_fact::direction::OUT,
                                text.as_ref(),
                            ));
                        }
                    }
                }
                if let Some(token) = encrypted
                    .as_ref()
                    .and_then(json_str)
                    .filter(|token| !token.as_ref().is_empty())
                {
                    parts.push(sealed(
                        token.as_ref(),
                        schema::content_fact::sealed::OPENAI_REASONING,
                        schema::content_fact::direction::OUT,
                    ));
                }
                self.push(parts, Vec::new(), "reasoning", timestamp);
                Ok(())
            }
            // `ghost_snapshot` holds git object references; a record without
            // a kind is the legacy header or a legacy `record_type/state`.
            "ghost_snapshot" | "" => {
                self.stats.skipped_records += 1;
                Ok(())
            }
            kind if kind.ends_with("_output") => {
                let parts = tool_output_parts(output.as_ref(), &mut self.stats)?;
                let links = match call_id {
                    Some(call_id) => (0..parts.len())
                        .map(|index| (index, ToolLink::Result(call_id.clone())))
                        .collect(),
                    None => Vec::new(),
                };
                self.push(parts, links, kind, timestamp);
                Ok(())
            }
            kind if kind.ends_with("_call") => {
                let body = canonical_call(payload)?;
                let parts = vec![text_part(
                    schema::content_fact::modality::TOOL_CALL,
                    schema::content_fact::direction::OUT,
                    &body,
                )];
                let links = call_id
                    .map(|call_id| (0, ToolLink::Call(call_id)))
                    .into_iter()
                    .collect();
                self.push(parts, links, kind, timestamp);
                Ok(())
            }
            // Inter-agent messages and any item kind not named above.
            _ => {
                let parts = event_parts(
                    canonical_call(payload)?,
                    schema::content_fact::direction::IN,
                );
                self.push(parts, Vec::new(), kind, timestamp);
                Ok(())
            }
        }
    }
}

/// Fields of a response item that are envelope, not content: the vendor's
/// item and call ids, its status, and its timing metadata. Call ids link a
/// result to its call through `responds_to` instead.
const CALL_ENVELOPE: &[&str] = &[
    "id",
    "call_id",
    "status",
    "internal_chat_message_metadata_passthrough",
    "timestamp",
    "created_at",
    "create_time",
];

/// The canonical JSON of a response item without its envelope.
fn canonical_call(payload: &Bytes) -> Result<String> {
    archive_source::canonical_dynamic_json_without(payload.clone(), CALL_ENVELOPE)
        .map_err(|error| anyhow!("canonicalize Codex JSON: {error}"))
}

fn text_part(modality: Id, direction: Id, text: &str) -> SourcePart {
    SourcePart::text(
        modality,
        direction,
        archive_source::owned_text(text.to_owned()),
    )
}

/// One sealed token as a THINKING blob part in the given direction.
fn sealed(token: &str, media_type: &str, direction: Id) -> SourcePart {
    let (bytes, media_type) =
        archive_source::sealed_bytes(token, media_type, archive_source::SealedAlphabet::UrlSafe);
    SourcePart::Blob {
        modality: schema::content_fact::modality::THINKING,
        direction,
        bytes: Bytes::from_source(bytes),
        media_type: archive_source::owned_text(media_type),
    }
}

/// One EVENT part holding a canonical JSON `body`.
fn event_parts(body: String, direction: Id) -> Vec<SourcePart> {
    if body != "{}" && body != "null" {
        vec![text_part(
            schema::content_fact::modality::EVENT,
            direction,
            &body,
        )]
    } else {
        Vec::new()
    }
}

/// Text and image items of a response item's `content`, in order.
fn response_content_parts(
    content: Option<&Bytes>,
    modality: Id,
    direction: Id,
    stats: &mut ProjectionStats,
) -> Result<Vec<SourcePart>> {
    let items: Vec<Bytes> = match content {
        Some(items) if items.first() == Some(&b'[') => json_elements(items).unwrap_or_default(),
        Some(other) => vec![other.clone()],
        None => Vec::new(),
    };
    let mut parts = Vec::new();
    for item in items {
        let part = match item.first() {
            Some(b'"') => json_str(&item)
                .filter(|text| !text.as_ref().trim().is_empty())
                .map(|text| text_part(modality, direction, text.as_ref())),
            Some(b'{') => {
                let [text, image_url, url] = json_members(&item, ["text", "image_url", "url"]);
                if let Some(text) = text.as_ref().and_then(json_str) {
                    (!text.as_ref().trim().is_empty())
                        .then(|| text_part(modality, direction, text.as_ref()))
                } else if let Some(url) = image_url
                    .as_ref()
                    .and_then(json_str)
                    .or_else(|| url.as_ref().and_then(json_str))
                {
                    project_asset(
                        url.as_ref(),
                        schema::content_fact::modality::IMAGE,
                        direction,
                        stats,
                    )
                } else {
                    Some(text_part(
                        schema::content_fact::modality::EVENT,
                        direction,
                        &canonical_value(&item)?,
                    ))
                }
            }
            _ => None,
        };
        parts.extend(part);
    }
    Ok(parts)
}

/// The canonical JSON of one value, its numbers spelled as Codex tool
/// payloads were always hashed.
fn canonical_value(value: &Bytes) -> Result<String> {
    archive_source::canonical_dynamic_json(value.clone())
        .map_err(|error| anyhow!("canonicalize Codex JSON: {error}"))
}

/// The parts of a tool output: its text and images.
fn tool_output_parts(
    output: Option<&Bytes>,
    stats: &mut ProjectionStats,
) -> Result<Vec<SourcePart>> {
    let direction = schema::content_fact::direction::IN;
    let modality = schema::content_fact::modality::TOOL_RESULT;
    let Some(output) = output else {
        return Ok(Vec::new());
    };
    Ok(match output.first() {
        Some(b'"') => json_str(output)
            .filter(|text| !text.as_ref().is_empty())
            .map(|text| text_part(modality, direction, text.as_ref()))
            .into_iter()
            .collect(),
        Some(b'n') => Vec::new(),
        Some(b'[') => response_content_parts(Some(output), modality, direction, stats)?,
        _ => vec![text_part(modality, direction, &canonical_value(output)?)],
    })
}

/// Project a 2026-09 `UserMessage` or `AgentMessage` item's content, in order.
///
/// User input spells a text part `text` and agent output spells it `Text`.
/// `image` (`url`) and `localImage` (`path`) are Codex's input-protocol
/// pointers, the same pointers the old format listed in `images` and
/// `local_images`. Any other content kind is skipped.
fn project_item_message_parts(
    item: &CodexItem,
    direction: Id,
    stats: &mut ProjectionStats,
) -> Vec<SourcePart> {
    let mut parts = Vec::new();
    for content in &item.content {
        let part = match content.content_type.as_deref() {
            Some("text" | "Text") => content
                .text
                .as_ref()
                .filter(|text| !text.trim().is_empty())
                .map(|text| {
                    SourcePart::text(
                        schema::content_fact::modality::TEXT,
                        direction,
                        text.clone(),
                    )
                }),
            Some("image") => content
                .image_url
                .as_ref()
                .or(content.url.as_ref())
                .and_then(|pointer| {
                    project_asset(
                        pointer,
                        schema::content_fact::modality::IMAGE,
                        direction,
                        stats,
                    )
                }),
            Some("localImage" | "local_image") => content.path.as_ref().and_then(|pointer| {
                project_asset(
                    pointer,
                    schema::content_fact::modality::IMAGE,
                    direction,
                    stats,
                )
            }),
            _ => None,
        };
        parts.extend(part);
    }
    parts
}

/// Project a 2026-09 `Reasoning` item's summary parts, in order: each is what
/// one old-format `agent_reasoning` event carried.
fn project_item_reasoning_parts(item: &CodexItem) -> Vec<SourcePart> {
    item.summary_text
        .iter()
        .filter(|text| !text.trim().is_empty())
        .map(|text| {
            SourcePart::text(
                schema::content_fact::modality::THINKING,
                schema::content_fact::direction::OUT,
                text.clone(),
            )
        })
        .collect()
}

fn project_reasoning_parts(payload: &CodexPayload) -> Vec<SourcePart> {
    payload
        .text
        .as_ref()
        .filter(|text| !text.trim().is_empty())
        .map(|text| {
            SourcePart::text(
                schema::content_fact::modality::THINKING,
                schema::content_fact::direction::OUT,
                text.clone(),
            )
        })
        .into_iter()
        .collect()
}

fn project_message_parts(
    payload: &CodexPayload,
    direction: Id,
    stats: &mut ProjectionStats,
) -> Vec<SourcePart> {
    let mut parts = Vec::new();
    if let Some(message) = payload
        .message
        .as_ref()
        .filter(|message| !message.trim().is_empty())
    {
        parts.push(SourcePart::text(
            schema::content_fact::modality::TEXT,
            direction,
            message.clone(),
        ));
    }
    for pointer in payload.images.iter().chain(&payload.local_images) {
        parts.extend(project_asset(
            pointer,
            schema::content_fact::modality::IMAGE,
            direction,
            stats,
        ));
    }
    for pointer in payload.audio.iter().chain(&payload.local_audio) {
        parts.extend(project_asset(
            pointer,
            schema::content_fact::modality::AUDIO,
            direction,
            stats,
        ));
    }
    parts
}

fn project_asset(
    pointer: &str,
    modality: Id,
    direction: Id,
    stats: &mut ProjectionStats,
) -> Option<SourcePart> {
    if let Some(data) = pointer.strip_prefix("data:") {
        let Some((header, payload)) = data.split_once(',') else {
            stats.undecodable_assets += 1;
            return None;
        };
        if !header
            .split(';')
            .any(|component| component.eq_ignore_ascii_case("base64"))
        {
            stats.undecodable_assets += 1;
            return None;
        }
        let bytes = match BASE64_STANDARD.decode(payload.as_bytes()) {
            Ok(bytes) => bytes,
            Err(_) => {
                stats.undecodable_assets += 1;
                return None;
            }
        };
        let media_type = header
            .split(';')
            .next()
            .filter(|value| !value.trim().is_empty())
            .map(files::normalize_media_type_or_default)
            .unwrap_or_else(|| files::DEFAULT_MEDIA_TYPE.to_owned());
        return Some(SourcePart::Blob {
            modality,
            direction,
            bytes: Bytes::from_source(bytes),
            media_type: archive_source::owned_text(media_type),
        });
    }

    Some(SourcePart::Pointer {
        modality,
        direction,
        namespace: schema::source_projection::SOURCE_CODEX,
        pointer: archive_source::owned_text(pointer.to_owned()),
        media_type: None,
        size: None,
        resolved: None,
        sanitized: false,
        page_of: None,
    })
}

fn consistent_session_id(payload: &CodexPayload) -> Result<String> {
    let id = payload
        .id
        .as_deref()
        .filter(|value| !value.trim().is_empty());
    let session_id = payload
        .session_id
        .as_deref()
        .filter(|value| !value.trim().is_empty());
    // `id` and `session_id` are DIFFERENT THINGS in the post-2026-07 rollout
    // format, and requiring them equal refused every recent Codex session.
    // MEASURED 2026-09-01 over 8,265 rollouts in ~/.codex/sessions/2026:
    //
    //   2026-01..06   0% refused   (older shape: `id` only, no session_id)
    //   2026-07..09  99% refused   (3,161 files carrying both)
    //
    // That is a clean format cutover, not a data defect — and it meant the
    // Codex half of the archive silently stopped ingesting in July while
    // nothing announced it. Exactly the failure the archive epic exists to
    // prevent (goals 9d9768c9: "the absence of a transcript is
    // indistinguishable from its never having existed").
    //
    // `id` identifies THIS ROLLOUT and matches the filename; `session_id`
    // identifies the CONVERSATION and is stable across resumes. The archive's
    // unit is a conversation — a DAG whose complete ancestry `archive thread`
    // walks — so `session_id` is the correct identity and must WIN. Preferring
    // `id` would shatter one resumed conversation into as many conversations
    // as it had resumes.
    session_id
        .or(id)
        .map(ToString::to_string)
        .ok_or_else(|| anyhow!("Codex session_meta payload has neither id nor session_id"))
}

fn scan_syntax(message: &str) -> sc::ScanError {
    sc::ScanError::Syntax(message.to_owned())
}

fn scan_string(bytes: &mut Bytes) -> std::result::Result<Option<View<str>>, sc::ScanError> {
    if bytes.first().copied() != Some(b'"') {
        sc::skip_value(bytes)?;
        return Ok(None);
    }
    sc::parse_string(bytes)?
        .view::<str>()
        .map(Some)
        .map_err(|_| scan_syntax("JSON string is not UTF-8"))
}

#[derive(Default)]
struct PointerFields {
    image_url: Option<View<str>>,
    audio_url: Option<View<str>>,
    url: Option<View<str>>,
    path: Option<View<str>>,
}

fn scan_pointers(bytes: &mut Bytes) -> std::result::Result<Vec<View<str>>, sc::ScanError> {
    if bytes.first().copied() != Some(b'[') {
        sc::skip_value(bytes)?;
        return Ok(Vec::new());
    }
    sc::array(bytes, Vec::new(), |mut pointers, value| {
        let pointer = match value.first().copied() {
            Some(b'"') => scan_string(value)?,
            Some(b'{') => {
                let fields = sc::object(
                    value,
                    PointerFields::default(),
                    |mut fields, key, member| {
                        let key = key
                            .view::<str>()
                            .map_err(|_| scan_syntax("JSON object key is not UTF-8"))?;
                        match key.as_ref() {
                            "image_url" => fields.image_url = scan_string(member)?,
                            "audio_url" => fields.audio_url = scan_string(member)?,
                            "url" => fields.url = scan_string(member)?,
                            "path" => fields.path = scan_string(member)?,
                            _ => sc::skip_value(member)?,
                        }
                        Ok(fields)
                    },
                )?;
                fields
                    .image_url
                    .or(fields.audio_url)
                    .or(fields.url)
                    .or(fields.path)
            }
            _ => {
                sc::skip_value(value)?;
                None
            }
        };
        if let Some(pointer) = pointer.filter(|pointer| !pointer.as_ref().trim().is_empty()) {
            pointers.push(pointer);
        }
        Ok(pointers)
    })
}

fn scan_payload(bytes: &mut Bytes) -> std::result::Result<Option<CodexPayload>, sc::ScanError> {
    if bytes.first().copied() != Some(b'{') {
        sc::skip_value(bytes)?;
        return Ok(None);
    }
    sc::object(bytes, CodexPayload::default(), |mut payload, key, value| {
        let key = key
            .view::<str>()
            .map_err(|_| scan_syntax("JSON object key is not UTF-8"))?;
        match key.as_ref() {
            "type" => payload.payload_type = scan_string(value)?,
            "id" => payload.id = scan_string(value)?,
            "session_id" => payload.session_id = scan_string(value)?,
            "model" => payload.model = scan_string(value)?,
            "message" => payload.message = scan_string(value)?,
            "text" => payload.text = scan_string(value)?,
            "images" => payload.images = scan_pointers(value)?,
            "local_images" => payload.local_images = scan_pointers(value)?,
            "audio" => payload.audio = scan_pointers(value)?,
            "local_audio" => payload.local_audio = scan_pointers(value)?,
            "item" => payload.item = scan_item(value)?,
            _ => sc::skip_value(value)?,
        }
        Ok(payload)
    })
    .map(Some)
}

fn scan_item(bytes: &mut Bytes) -> std::result::Result<Option<CodexItem>, sc::ScanError> {
    if bytes.first().copied() != Some(b'{') {
        sc::skip_value(bytes)?;
        return Ok(None);
    }
    sc::object(bytes, CodexItem::default(), |mut item, key, value| {
        let key = key
            .view::<str>()
            .map_err(|_| scan_syntax("JSON object key is not UTF-8"))?;
        match key.as_ref() {
            "type" => item.item_type = scan_string(value)?,
            "content" => item.content = scan_item_content(value)?,
            "summary_text" => item.summary_text = scan_strings(value)?,
            _ => sc::skip_value(value)?,
        }
        Ok(item)
    })
    .map(Some)
}

fn scan_item_content(bytes: &mut Bytes) -> std::result::Result<Vec<ItemContent>, sc::ScanError> {
    if bytes.first().copied() != Some(b'[') {
        sc::skip_value(bytes)?;
        return Ok(Vec::new());
    }
    sc::array(bytes, Vec::new(), |mut contents, value| {
        if value.first().copied() != Some(b'{') {
            sc::skip_value(value)?;
            return Ok(contents);
        }
        let content = sc::object(value, ItemContent::default(), |mut content, key, member| {
            let key = key
                .view::<str>()
                .map_err(|_| scan_syntax("JSON object key is not UTF-8"))?;
            match key.as_ref() {
                "type" => content.content_type = scan_string(member)?,
                "text" => content.text = scan_string(member)?,
                "image_url" => content.image_url = scan_string(member)?,
                "url" => content.url = scan_string(member)?,
                "path" => content.path = scan_string(member)?,
                _ => sc::skip_value(member)?,
            }
            Ok(content)
        })?;
        contents.push(content);
        Ok(contents)
    })
}

fn scan_strings(bytes: &mut Bytes) -> std::result::Result<Vec<View<str>>, sc::ScanError> {
    if bytes.first().copied() != Some(b'[') {
        sc::skip_value(bytes)?;
        return Ok(Vec::new());
    }
    sc::array(bytes, Vec::new(), |mut strings, value| {
        if let Some(string) = scan_string(value)? {
            strings.push(string);
        }
        Ok(strings)
    })
}

fn parse_record(raw: Bytes, source_path: &Path) -> Result<CodexRecord> {
    std::str::from_utf8(raw.as_ref()).with_context(|| {
        format!(
            "parse candidate Codex record in {}: JSON is not UTF-8",
            source_path.display()
        )
    })?;
    let mut bytes = raw;
    sc::skip_ws(&mut bytes);
    if bytes.first().copied() != Some(b'{') {
        sc::skip_value(&mut bytes).with_context(|| {
            format!("parse candidate Codex record in {}", source_path.display())
        })?;
        sc::skip_ws(&mut bytes);
        if !bytes.is_empty() {
            bail!(
                "parse candidate Codex record in {}: trailing bytes after JSON value",
                source_path.display()
            );
        }
        return Ok(CodexRecord::default());
    }
    let record = sc::object(
        &mut bytes,
        CodexRecord::default(),
        |mut record, key, value| {
            let key = key
                .view::<str>()
                .map_err(|_| scan_syntax("JSON object key is not UTF-8"))?;
            match key.as_ref() {
                "type" => record.record_type = scan_string(value)?,
                "timestamp" => record.timestamp = scan_string(value)?,
                "payload" => record.payload = scan_payload(value)?,
                _ => sc::skip_value(value)?,
            }
            Ok(record)
        },
    )
    .with_context(|| format!("parse candidate Codex record in {}", source_path.display()))?;
    sc::skip_ws(&mut bytes);
    if !bytes.is_empty() {
        bail!(
            "parse candidate Codex record in {}: trailing bytes after JSON object",
            source_path.display()
        );
    }
    Ok(record)
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    memmem::find(haystack, needle).is_some()
}

fn trim_ascii_whitespace(mut bytes: &[u8]) -> &[u8] {
    while bytes.first().is_some_and(u8::is_ascii_whitespace) {
        bytes = &bytes[1..];
    }
    while bytes.last().is_some_and(u8::is_ascii_whitespace) {
        bytes = &bytes[..bytes.len() - 1];
    }
    bytes
}

fn parse_iso_timestamp(value: &str) -> Option<Epoch> {
    let value = value.trim();
    if value.is_empty() {
        None
    } else {
        value.parse().ok()
    }
}

fn epoch_ms(epoch: Epoch) -> i64 {
    epoch.to_unix_milliseconds() as i64
}

/// Unix ms of a UUIDv7 (its first 48 bits), if `id` is one.
fn uuid_v7_ms(id: &str) -> Option<i64> {
    let hex: String = id.chars().filter(|c| *c != '-').collect();
    if hex.len() != 32 || hex.as_bytes()[12] != b'7' {
        return None;
    }
    i64::from_str_radix(&hex[..12], 16).ok()
}

/// The envelope timestamp of a record line, read without a full parse.
fn line_ms(raw: &[u8]) -> Option<i64> {
    let start = memmem::find(raw, b"\"timestamp\":\"")? + 13;
    let end = start + raw[start..].iter().position(|byte| *byte == b'"')?;
    std::str::from_utf8(&raw[start..end])
        .ok()
        .and_then(parse_iso_timestamp)
        .map(epoch_ms)
}

fn epoch_interval(epoch: Epoch) -> Option<Inline<NsTAIInterval>> {
    (epoch, epoch).try_to_inline().ok()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::fs;

    use tempfile::TempDir;
    use triblespace::core::metadata;
    use triblespace::core::repo::BlobStoreGet;
    use triblespace::macros::{find, pattern};
    use triblespace::prelude::blobencodings::{RawBytes, UTF8String};
    use triblespace::prelude::inlineencodings::Handle;

    use super::*;
    use crate::archive_collection::ArchiveImportWriter;
    use crate::blockdag;
    use crate::storage::FactView;

    const ROLLOUT: &str = concat!(
        r#"{"timestamp":"2026-08-16T08:00:00.000Z","type":"session_meta","payload":{"id":"thread-1","session_id":"thread-1"}}"#,
        "\n",
        r#"{"timestamp":"2026-08-16T08:00:00.001Z","type":"turn_context","payload":{"model":"gpt-test"}}"#,
        "\n",
        r#"{"timestamp":"2026-08-16T08:00:00.002Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"hello"}]}}"#,
        "\n",
        r#"{"timestamp":"2026-08-16T08:00:00.003Z","type":"event_msg","payload":{"type":"user_message","message":"hello","images":[],"local_images":["/moved/reference.png"]}}"#,
        "\n",
        r#"{"timestamp":"2026-08-16T08:00:00.500Z","type":"event_msg","payload":{"type":"agent_reasoning","text":"I should answer directly."}}"#,
        "\n",
        r#"{"timestamp":"2026-08-16T08:00:01.000Z","type":"event_msg","payload":{"type":"agent_message","phase":"commentary","message":"hi"}}"#,
        "\n",
        r#"{"timestamp":"2026-08-16T08:00:01.001Z","type":"response_item","payload":{"type":"message","id":"msg_1","role":"assistant","content":[{"type":"output_text","text":"hi"}]}}"#,
        "\n",
        r#"{"timestamp":"2026-08-16T08:00:01.002Z","type":"event_msg","payload":{"type":"token_count"}}"#,
        "\n",
    );

    fn project_text(text: &str, name: &str) -> (TempDir, ProjectionSummary, Fragment) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(name);
        fs::write(&path, text).unwrap();
        let mut fragment = Fragment::empty();
        let summary = project_path(&path, |projected| {
            fragment += projected.fragment;
            Ok(())
        })
        .unwrap();
        (directory, summary, fragment)
    }

    fn ids_with_tag(fragment: &Fragment, tag: Id) -> BTreeSet<Id> {
        find!(
            entity: Id,
            pattern!(fragment.facts(), [{ ?entity @ metadata::tag: &tag }])
        )
        .collect()
    }

    fn has_tag(fragment: &Fragment, tag: Id) -> bool {
        !ids_with_tag(fragment, tag).is_empty()
    }

    /// Every fragment a rollout emits, in order.
    fn project_fragments(text: &str, name: &str) -> (TempDir, Vec<Fragment>) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(name);
        fs::write(&path, text).unwrap();
        let mut fragments = Vec::new();
        project_path(&path, |projected| {
            fragments.push(projected.fragment);
            Ok(())
        })
        .unwrap();
        (directory, fragments)
    }

    #[test]
    fn every_record_with_content_is_one_chain_of_perceptions_and_acts() {
        let (_directory, summary, fragment) = project_text(ROLLOUT, "rollout.jsonl");
        // The user-role response item is the prompt (the user event only
        // mirrors it); the reasoning and the reply follow it, one node each.
        assert_eq!(summary.stats.source_projections, 3);
        assert_eq!(summary.stats.content_parts, 3);
        assert_eq!(summary.stats.records_seen, 8);
        // One node each, then the leaf.
        assert_eq!(summary.fragments_emitted, 4);
        assert_eq!(summary.stats.skipped_records, 5);
        assert_eq!(summary.stats.mirrored_prompts, 1);
        assert_eq!(
            ids_with_tag(&fragment, schema::source_projection::KIND).len(),
            3
        );
        assert_eq!(ids_with_tag(&fragment, schema::block::KIND).len(), 3);
        assert!(!exists!(pattern!(fragment.facts(), [{
            _?receipt @ schema::source_projection::raw_record: _?raw
        }])));

        assert_eq!(
            find!(
                block: Id,
                pattern!(fragment.facts(), [{
                    ?block @ schema::block::previous: _?previous
                }])
            )
            .count(),
            2
        );
        assert_eq!(
            find!(
                projection: Id,
                pattern!(fragment.facts(), [{
                    ?projection @ schema::source_projection::source_timestamp: _?timestamp
                }])
            )
            .count(),
            3,
            "each node's receipt carries the time of its record"
        );
        assert_eq!(
            find!(
                projection: Id,
                pattern!(fragment.facts(), [{
                    ?projection @ schema::source_projection::source_locator: _?locator
                }])
            )
            .count(),
            1,
            "the session names the leaf only"
        );
        let thinking_payloads: Vec<Inline<Handle<UTF8String>>> = find!(
            payload: Inline<Handle<UTF8String>>,
            pattern!(fragment.facts(), [
                {
                    _?fact @ schema::content_fact::modality:
                        schema::content_fact::modality::THINKING
                },
                {
                    _?fact @ schema::content_fact::direction:
                        schema::content_fact::direction::OUT
                },
                { _?fact @ schema::content_fact::payload: ?payload }
            ])
        )
        .collect();
        assert_eq!(thinking_payloads.len(), 1);
        let mut blobs = fragment.blobs().clone();
        let blob_reader = blobs.snapshot().unwrap();
        let reasoning = blob_reader
            .get::<View<str>, UTF8String>(thinking_payloads[0])
            .unwrap();
        assert_eq!(reasoning.as_ref(), "I should answer directly.");
        assert!(!exists!(pattern!(fragment.facts(), [{
            _?block @ schema::block::timestamp: _?timestamp
        }])));
    }

    /// The rollout's own header labels its thread exactly as spelled: the
    /// thread id, `thread_source`, `agent_path` and `agent_nickname`, on the
    /// leaf only. A subagent shares its root's `session_id`, so its locator
    /// is the root's; the thread tells them apart. Nothing else changes, and
    /// a header field nobody knows yet is tolerated.
    #[test]
    fn the_thread_labels_annotate_the_leaf_and_move_no_identity() {
        let root_header = r#"{"timestamp":"2026-08-16T08:00:00.000Z","type":"session_meta","payload":{"id":"thread-1","session_id":"thread-1"}}"#;
        let subagent_header = r#"{"timestamp":"2026-08-16T08:00:00.000Z","type":"session_meta","payload":{"id":"thread-sub","session_id":"thread-1","thread_source":"subagent","agent_path":"/root/stars_inventory","agent_nickname":"Noether the 2nd","parent_thread_id":"thread-1","futureField":{"x":[1]}}}"#;
        let body = ROLLOUT.split_once('\n').unwrap().1;
        let (_root_dir, _, root) = project_text(ROLLOUT, "root.jsonl");
        let (_sub_dir, _, sub) = project_text(&format!("{subagent_header}\n{body}"), "sub.jsonl");
        assert!(ROLLOUT.starts_with(root_header));

        assert_eq!(
            ids_with_tag(&root, schema::block::KIND),
            ids_with_tag(&sub, schema::block::KIND)
        );
        assert_eq!(
            ids_with_tag(&root, schema::source_projection::KIND),
            ids_with_tag(&sub, schema::source_projection::KIND)
        );
        let labels = [
            schema::source_projection::source_thread.id(),
            schema::source_projection::raw_thread_source.id(),
            schema::source_projection::raw_agent_path.id(),
            schema::source_projection::raw_agent_name.id(),
        ];
        let difference = sub.facts().difference(root.facts());
        assert!(!difference.is_empty());
        assert!(difference.iter().all(|trible| labels.contains(trible.a())));

        assert!(exists!(pattern!(sub.facts(), [{
            _?receipt @ schema::source_projection::source_locator: "session/thread-1",
            schema::source_projection::source_thread: "thread/thread-sub",
            schema::source_projection::raw_thread_source: "subagent",
            schema::source_projection::raw_agent_path: "/root/stars_inventory",
            schema::source_projection::raw_agent_name: "Noether the 2nd"
        }])));
        assert_eq!(
            find!(
                receipt: Id,
                pattern!(sub.facts(), [{
                    ?receipt @ schema::source_projection::source_thread: _?thread
                }])
            )
            .count(),
            1,
            "the thread names the leaf only"
        );
        // The root's own header has a thread id and no subagent labels.
        assert!(exists!(pattern!(root.facts(), [{
            _?receipt @ schema::source_projection::source_thread: "thread/thread-1"
        }])));
        for attribute in &labels[1..] {
            assert!(!root.facts().iter().any(|trible| trible.a() == attribute));
        }
    }

    #[test]
    fn append_and_source_move_preserve_every_existing_intrinsic_identity() {
        let (_first_dir, _, first) = project_text(ROLLOUT, "first.jsonl");
        let appended_source = format!(
            "{ROLLOUT}{}\n",
            r#"{"timestamp":"2026-08-16T08:00:02.000Z","type":"event_msg","payload":{"type":"user_message","message":"again"}}"#
        );
        let (_second_dir, _, appended) = project_text(&appended_source, "second.jsonl");
        assert!(ids_with_tag(&first, schema::block::KIND)
            .is_subset(&ids_with_tag(&appended, schema::block::KIND)));
        let first_semantic = ids_with_tag(&first, schema::source_projection::KIND);
        let appended_semantic = ids_with_tag(&appended, schema::source_projection::KIND);
        assert!(first_semantic.is_subset(&appended_semantic));

        let (_moved_dir, _, moved) = project_text(ROLLOUT, "moved.jsonl");
        assert_eq!(
            ids_with_tag(&first, schema::block::KIND),
            ids_with_tag(&moved, schema::block::KIND)
        );
        assert_eq!(
            ids_with_tag(&first, schema::source_projection::KIND),
            ids_with_tag(&moved, schema::source_projection::KIND)
        );
        assert_eq!(first.facts(), moved.facts(), "the path is not kept");

        let spaced_source = ROLLOUT.replace(
            r#"{"timestamp":"2026-08-16T08:00:00.003Z","type":"event_msg""#,
            r#"  {"timestamp":"2026-08-16T08:00:00.003Z","type":"event_msg""#,
        );
        let (_spaced_dir, _, spaced) = project_text(&spaced_source, "spaced.jsonl");
        assert_eq!(
            ids_with_tag(&first, schema::block::KIND),
            ids_with_tag(&spaced, schema::block::KIND),
            "JSON whitespace is not semantic block identity"
        );
        assert_eq!(
            ids_with_tag(&first, schema::source_projection::KIND),
            ids_with_tag(&spaced, schema::source_projection::KIND),
            "nor receipt identity"
        );
    }

    fn chunked_telemetry_rollout(target_len: usize) -> String {
        let mut rollout = concat!(
            r#"{"timestamp":"2026-08-16T08:00:00Z","type":"session_meta","payload":{"id":"chunk-thread"}}"#,
            "\n"
        )
        .to_owned();
        let telemetry = concat!(
            r#"{"timestamp":"2026-08-16T08:00:01Z","type":"response_item","payload":{"type":"reasoning","encrypted_content":"opaque"}}"#,
            "\n"
        );
        for _ in 0..1_024 {
            rollout.push_str(telemetry);
        }
        let padding_prefix = r#"{"type":"response_item","padding":""#;
        let padding_suffix = "\"}\n";
        let padding = target_len
            .checked_sub(rollout.len() + padding_prefix.len() + padding_suffix.len())
            .expect("target leaves room for the final telemetry row");
        rollout.push_str(padding_prefix);
        rollout.extend(std::iter::repeat_n('x', padding));
        rollout.push_str(padding_suffix);
        assert_eq!(rollout.len(), target_len);
        rollout
    }

    #[test]
    fn sealed_only_reasoning_is_kept_as_bytes_in_one_act() {
        let source = chunked_telemetry_rollout(256 * 1024);
        let (_directory, summary, fragment) = project_text(&source, "sealed.jsonl");
        assert_eq!(summary.stats.records_seen, 1_026);
        assert_eq!(summary.stats.skipped_records, 2, "the meta and the padding");
        // One node per record, the same fact each time: the chain tells
        // them apart, and nothing was perceived between them, so one act.
        assert_eq!(summary.stats.source_projections, 1_024);
        assert_eq!(summary.stats.content_parts, 1_024);
        assert_eq!(
            blockdag::turn_of(fragment.facts(), leaf(&fragment)).len(),
            1_024
        );
        use schema::content_fact::{direction, modality};
        // One token, "opaque", which is not canonical base64: kept as its
        // exact text under the `+text` media type, as a THINKING blob.
        assert_eq!(
            content_facts(&fragment, modality::THINKING, direction::OUT).len(),
            1
        );
        assert!(!exists!(pattern!(fragment.facts(), [{
            _?fact @ schema::content_fact::payload: _?text
        }])));
    }

    #[test]
    fn encrypted_reasoning_is_kept_as_bytes_in_the_act_it_belongs_to() {
        use base64::engine::general_purpose::URL_SAFE;
        let token = URL_SAFE.encode([0x80u8; 45]);
        let with = ITEM_ROLLOUT.replace(
            r#""encrypted_content":"opaque""#,
            &format!(r#""encrypted_content":"{token}""#),
        );
        let (_with_dir, with_summary, with) = project_text(&with, "with.jsonl");
        assert_eq!(with_summary.stats.source_projections, 5);
        let mut probe = Fragment::empty();
        let bytes = probe.put::<RawBytes, _>(vec![0x80u8; 45]);
        let media =
            probe.put::<UTF8String, _>(schema::content_fact::sealed::OPENAI_REASONING.to_owned());
        let reply = probe.put::<UTF8String, _>("hi".to_owned());
        // The sealed token, the readable summary and the reply are one act.
        assert!(exists!(pattern!(with.facts(), [
            { _?fact @ schema::content_fact::modality: &schema::content_fact::modality::THINKING,
                schema::content_fact::direction: &schema::content_fact::direction::OUT,
                schema::content_fact::blob: bytes,
                schema::content_fact::media_type: _?media_type },
            { _?media_type @ metadata::name: media },
            { _?sealed @ schema::block::holds: _?fact },
        ])));
        let sealed = find!(
            node: Id,
            pattern!(with.facts(), [
                { ?node @ schema::block::holds: _?fact },
                { _?fact @ schema::content_fact::blob: bytes },
            ])
        )
        .next()
        .unwrap();
        let reply = find!(
            node: Id,
            pattern!(with.facts(), [
                { ?node @ schema::block::holds: _?fact },
                { _?fact @ schema::content_fact::payload: reply },
            ])
        )
        .next()
        .unwrap();
        assert!(blockdag::turn_of(with.facts(), reply).contains(&sealed));
    }

    /// The legacy bare format (2025): a header, then bare response items with
    /// no event stream, so messages and reasoning are the dialogue.
    const LEGACY_ROLLOUT: &str = concat!(
        r#"{"id":"legacy-thread","timestamp":"2025-08-17T01:22:00.411Z","instructions":"be brief"}"#,
        "\n",
        r#"{"record_type":"state"}"#,
        "\n",
        r#"{"type":"message","role":"user","content":[{"type":"input_text","text":"list files"}]}"#,
        "\n",
        r#"{"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"**Listing**"}],"encrypted_content":"sealed"}"#,
        "\n",
        r#"{"type":"function_call","id":"fc_1","name":"shell","arguments":"{\"command\":[\"ls\"]}","call_id":"call_1"}"#,
        "\n",
        r#"{"type":"function_call_output","call_id":"call_1","output":"a.txt\nb.txt"}"#,
        "\n",
        r#"{"type":"message","role":"assistant","content":[{"type":"output_text","text":"two files"}]}"#,
        "\n",
    );

    #[test]
    fn legacy_rollouts_project_messages_reasoning_and_tools() {
        let (_directory, summary, fragment) = project_text(LEGACY_ROLLOUT, "legacy.jsonl");
        assert_eq!(
            summary.stats.source_projections, 6,
            "the prompt; reasoning; sealed reasoning; the call; the output; the answer"
        );
        assert_eq!(summary.stats.skipped_records, 2, "header and state");
        use schema::content_fact::{direction, modality};
        assert_eq!(
            content_facts(&fragment, modality::TOOL_CALL, direction::OUT).len(),
            1
        );
        assert_eq!(
            content_facts(&fragment, modality::TOOL_RESULT, direction::IN).len(),
            1
        );
        assert_eq!(
            content_facts(&fragment, modality::THINKING, direction::OUT).len(),
            2,
            "the summary text and the sealed token"
        );
        // The output answers the call through a semantic edge, not the id.
        let call = find!(
            node: Id,
            pattern!(fragment.facts(), [
                { ?node @ schema::block::holds: _?fact },
                { _?fact @ schema::content_fact::modality: &modality::TOOL_CALL },
            ])
        )
        .next()
        .unwrap();
        // The answer follows the output it saw, which follows the call it
        // answers.
        assert!(exists!(pattern!(fragment.facts(), [
            { _?output @ schema::block::previous: call,
                schema::block::responds_to: call },
            { _?answer @ schema::block::previous: _?output },
        ])));
    }

    #[test]
    fn partial_live_tail_is_archived_but_deferred_and_missing_session_identity_is_rejected() {
        let partial = format!("{ROLLOUT}{{\"type\":\"event_msg\"");
        let (_directory, summary, fragment) = project_text(&partial, "live.jsonl");
        assert!(summary.trailing_bytes_ignored > 0);
        assert_eq!(
            ids_with_tag(&fragment, schema::source_projection::KIND).len(),
            3
        );

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("missing-meta.jsonl");
        fs::write(
            &path,
            concat!(
                r#"{"timestamp":"2026-08-16T08:00:00Z","type":"event_msg","payload":{"type":"user_message","message":"orphan"}}"#,
                "\n"
            ),
        )
        .unwrap();
        let error = project_path(&path, |_| Ok(())).unwrap_err();
        assert!(error.to_string().contains("no stable session_meta"));
    }

    #[test]
    fn scanner_decodes_escaped_fields_and_nested_pointer_objects_without_a_dom() {
        let record = parse_record(
            Bytes::from_source(
                br#" {"type":"event_msg","timestamp":"2026-08-16T08:00:00Z","payload":{"type":"user_message","message":"hello\nworld","images":[{"path":"fallback","url":"chosen\u002epng"},17,"plain.png"],"local_images":"not-an-array"}} "#
                    .to_vec(),
            ),
            Path::new("scanner.jsonl"),
        )
        .unwrap();
        assert_eq!(record.record_type.as_deref(), Some("event_msg"));
        let payload = record.payload.unwrap();
        assert_eq!(payload.message.as_deref(), Some("hello\nworld"));
        assert_eq!(
            payload
                .images
                .iter()
                .map(AsRef::as_ref)
                .collect::<Vec<&str>>(),
            vec!["chosen.png", "plain.png"]
        );
        assert!(payload.local_images.is_empty());
    }

    /// The 2026-09 rollout shape: an `ordinal` on every record, and the
    /// dialogue as `event_msg/item_completed` items. Bookkeeping, tool items,
    /// an empty reasoning item and record kinds the old format never had are
    /// all here to be skipped.
    const ITEM_ROLLOUT: &str = concat!(
        r#"{"timestamp":"2026-09-10T08:00:00.000Z","ordinal":0,"type":"session_meta","payload":{"session_id":"thread-n","id":"thread-n"}}"#,
        "\n",
        r#"{"timestamp":"2026-09-10T08:00:00.001Z","ordinal":1,"type":"turn_context","payload":{"turn_id":"turn-1","model":"gpt-test"}}"#,
        "\n",
        r#"{"timestamp":"2026-09-10T08:00:00.002Z","ordinal":2,"type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1"}}"#,
        "\n",
        r#"{"timestamp":"2026-09-10T08:00:00.003Z","ordinal":3,"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"hello"}]}}"#,
        "\n",
        r#"{"timestamp":"2026-09-10T08:00:00.004Z","ordinal":4,"type":"event_msg","payload":{"type":"item_completed","thread_id":"thread-n","turn_id":"turn-1","item":{"type":"UserMessage","id":"item-1","content":[{"type":"text","text":"hello","text_elements":[]},{"type":"localImage","path":"/moved/reference.png"}]},"started_at_ms":1,"completed_at_ms":1}}"#,
        "\n",
        r#"{"timestamp":"2026-09-10T08:00:00.400Z","ordinal":5,"type":"response_item","payload":{"type":"reasoning","summary":[{"type":"summary_text","text":"**Planning**"}],"encrypted_content":"opaque"}}"#,
        "\n",
        r#"{"timestamp":"2026-09-10T08:00:00.500Z","ordinal":6,"type":"event_msg","payload":{"type":"item_completed","thread_id":"thread-n","turn_id":"turn-1","item":{"type":"Reasoning","id":"rs-1","summary_text":["**Planning**","**Answering directly**"],"raw_content":[]}}}"#,
        "\n",
        r#"{"timestamp":"2026-09-10T08:00:00.600Z","ordinal":7,"type":"event_msg","payload":{"type":"item_completed","thread_id":"thread-n","turn_id":"turn-1","item":{"type":"Reasoning","id":"rs-2","summary_text":[],"raw_content":[]}}}"#,
        "\n",
        r#"{"timestamp":"2026-09-10T08:00:00.700Z","ordinal":8,"type":"event_msg","payload":{"type":"item_completed","thread_id":"thread-n","turn_id":"turn-1","item":{"type":"CommandExecution","id":"exec-1","command":["true"],"stdout":"hi"}}}"#,
        "\n",
        r#"{"timestamp":"2026-09-10T08:00:01.000Z","ordinal":9,"type":"event_msg","payload":{"type":"item_completed","thread_id":"thread-n","turn_id":"turn-1","item":{"type":"AgentMessage","id":"msg-1","content":[{"type":"Text","text":"hi"}],"phase":"final_answer"}}}"#,
        "\n",
        r#"{"timestamp":"2026-09-10T08:00:01.001Z","ordinal":10,"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"hi"}]}}"#,
        "\n",
        r#"{"timestamp":"2026-09-10T08:00:01.002Z","ordinal":11,"type":"event_msg","payload":{"type":"token_count","info":null}}"#,
        "\n",
        r#"{"timestamp":"2026-09-10T08:00:01.003Z","ordinal":12,"type":"token_usage_record","payload":{"total":1}}"#,
        "\n",
        r#"{"timestamp":"2026-09-10T08:00:01.004Z","ordinal":13,"type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1","last_agent_message":"hi"}}"#,
        "\n",
    );

    fn content_facts(fragment: &Fragment, modality: Id, direction: Id) -> BTreeSet<Id> {
        find!(
            fact: Id,
            pattern!(fragment.facts(), [{
                ?fact @
                    schema::content_fact::modality: &modality,
                    schema::content_fact::direction: &direction,
            }])
        )
        .collect()
    }

    /// The one node nothing follows.
    fn leaf(fragment: &Fragment) -> Id {
        let leaves: Vec<Id> = ids_with_tag(fragment, schema::block::KIND)
            .into_iter()
            .filter(|node| {
                let node = *node;
                !exists!(pattern!(fragment.facts(), [{
                    _?next @ schema::block::previous: node
                }]))
            })
            .collect();
        assert_eq!(leaves.len(), 1, "one chain");
        leaves[0]
    }

    fn root_blocks(fragment: &Fragment) -> BTreeSet<Id> {
        ids_with_tag(fragment, schema::block::KIND)
            .into_iter()
            .filter(|block| {
                let block = *block;
                !exists!(pattern!(fragment.facts(), [{
                    block @ schema::block::previous: _?previous
                }]))
            })
            .collect()
    }

    #[test]
    fn item_completed_rollouts_project_into_the_old_vocabulary() {
        let (_directory, summary, fragment) = project_text(ITEM_ROLLOUT, "items.jsonl");
        assert_eq!(summary.stats.records_seen, 14);
        // The prompt the model was given is one node (the UserMessage item
        // only mirrors it); the sealed reasoning, the summary parts and the
        // reply follow it, one node each, and are one act.
        assert_eq!(summary.stats.source_projections, 5);
        // The prompt, two summary parts, one text, and the sealed reasoning
        // token.
        assert_eq!(summary.stats.content_parts, 5);
        assert_eq!(
            summary.stats.skipped_records, 10,
            "bookkeeping, tool items, the empty reasoning item and mirrors"
        );
        assert_eq!(summary.stats.mirrored_prompts, 1);
        assert_eq!(summary.fragments_emitted, 6);
        assert_eq!(
            ids_with_tag(&fragment, schema::source_projection::KIND).len(),
            5
        );
        assert_eq!(ids_with_tag(&fragment, schema::block::KIND).len(), 5);
        assert_eq!(root_blocks(&fragment).len(), 1, "one chain");

        use schema::content_fact::{direction, modality};
        assert_eq!(
            content_facts(&fragment, modality::TEXT, direction::IN).len(),
            1
        );
        assert_eq!(
            content_facts(&fragment, modality::THINKING, direction::OUT).len(),
            3,
            "two summary parts and the sealed token"
        );
        assert_eq!(
            content_facts(&fragment, modality::TEXT, direction::OUT).len(),
            1
        );

        // Both summary parts follow each other along the chain, in their
        // source order, in the act that ends with the reply.
        let mut blobs = fragment.blobs().clone();
        let blob_reader = blobs.snapshot().unwrap();
        let tip = leaf(&fragment);
        let act = blockdag::turn_of(fragment.facts(), tip);
        assert_eq!(
            act.len(),
            4,
            "sealed reasoning, two summary parts, the reply"
        );
        let thinking: Vec<String> = blockdag::thread_to(fragment.facts(), tip)
            .into_iter()
            .flat_map(|node| {
                find!(
                    payload: Inline<Handle<UTF8String>>,
                    pattern!(fragment.facts(), [
                        { node @ schema::block::holds: _?fact },
                        { _?fact @
                            schema::content_fact::modality: &modality::THINKING,
                            schema::content_fact::payload: ?payload,
                        },
                    ])
                )
                .collect::<Vec<_>>()
            })
            .map(|payload| {
                blob_reader
                    .get::<View<str>, UTF8String>(payload)
                    .unwrap()
                    .to_string()
            })
            .collect();
        assert_eq!(thinking, ["**Planning**", "**Answering directly**"]);

        // The same words in the old spelling are the same content facts, and
        // an opening message spelled either way is the same block.
        let (_old_directory, _, old) = project_text(ROLLOUT, "old.jsonl");
        for (spoken, heading) in [
            (modality::TEXT, direction::IN),
            (modality::TEXT, direction::OUT),
        ] {
            assert_eq!(
                content_facts(&fragment, spoken, heading),
                content_facts(&old, spoken, heading)
            );
        }
        assert_eq!(root_blocks(&fragment), root_blocks(&old));
    }

    const PARENT_ROLLOUT: &str = concat!(
        r#"{"timestamp":"2026-08-01T10:00:00.000Z","type":"session_meta","payload":{"id":"parent-thread","session_id":"parent-thread"}}"#,
        "\n",
        r#"{"timestamp":"2026-08-01T10:00:00.001Z","type":"turn_context","payload":{"model":"gpt-test"}}"#,
        "\n",
        r#"{"timestamp":"2026-08-01T10:00:01.000Z","type":"event_msg","payload":{"type":"user_message","message":"first question","images":[],"local_images":[]}}"#,
        "\n",
        r#"{"timestamp":"2026-08-01T10:00:02.000Z","type":"event_msg","payload":{"type":"agent_reasoning","text":"weighing the question"}}"#,
        "\n",
        r#"{"timestamp":"2026-08-01T10:00:03.000Z","type":"event_msg","payload":{"type":"agent_message","message":"first answer"}}"#,
        "\n",
        r#"{"timestamp":"2026-08-01T10:00:03.001Z","type":"event_msg","payload":{"type":"token_count","info":null}}"#,
        "\n",
    );

    /// A fork as Codex writes one: its own session record, then every parent
    /// record again with only the timestamp rewritten, then its own turn.
    fn fork_rollout() -> String {
        let mut fork = String::from(concat!(
            r#"{"timestamp":"2026-08-03T09:00:00.000Z","type":"session_meta","payload":{"id":"fork-thread","session_id":"parent-thread","forked_from_id":"parent-thread"}}"#,
            "\n"
        ));
        for line in PARENT_ROLLOUT.lines() {
            let (_, rest) = line.split_once(r#"","type""#).unwrap();
            fork.push_str(r#"{"timestamp":"2026-08-03T09:00:00.500Z","type""#);
            fork.push_str(rest);
            fork.push('\n');
        }
        fork.push_str(concat!(
            r#"{"timestamp":"2026-08-03T09:00:05.000Z","type":"turn_context","payload":{"model":"gpt-test"}}"#,
            "\n",
            r#"{"timestamp":"2026-08-03T09:00:06.000Z","type":"event_msg","payload":{"type":"user_message","message":"second question","images":[],"local_images":[]}}"#,
            "\n",
            r#"{"timestamp":"2026-08-03T09:00:07.000Z","type":"event_msg","payload":{"type":"agent_message","message":"second answer"}}"#,
            "\n",
        ));
        fork
    }

    /// A 2025 rollout: its header carries only `id`.
    const GRAND_2025: &str = concat!(
        r#"{"timestamp":"2025-11-26T16:56:48.273Z","type":"session_meta","payload":{"id":"grand-2025","timestamp":"2025-11-26T16:56:48.273Z","originator":"codex_cli_rs"}}"#,
        "\n",
        r#"{"timestamp":"2025-11-26T16:56:48.300Z","type":"turn_context","payload":{"model":"gpt-test"}}"#,
        "\n",
        r#"{"timestamp":"2025-11-26T16:56:49.000Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"first question"}]}}"#,
        "\n",
        r#"{"timestamp":"2025-11-26T16:56:49.001Z","type":"event_msg","payload":{"type":"user_message","message":"first question","images":[]}}"#,
        "\n",
        r#"{"timestamp":"2025-11-26T16:56:50.000Z","type":"event_msg","payload":{"type":"agent_reasoning","text":"weigh it"}}"#,
        "\n",
        r#"{"timestamp":"2025-11-26T16:56:51.000Z","type":"event_msg","payload":{"type":"agent_message","message":"first answer"}}"#,
        "\n",
    );

    /// A 2025 resume as Codex wrote it: its own header, then the header of
    /// every ancestor under the ancestor's own id, then the ancestor's
    /// history copied under the resume's creation time, then its own turn.
    /// The ancestor headers keep their own payload; every copied line is
    /// restamped with the resume's creation time.
    fn resume_2025(own: &str, created: &str, history: &str, turn: &str) -> String {
        let mut rollout = format!(
            r#"{{"timestamp":"{created}","type":"session_meta","payload":{{"id":"{own}","timestamp":"{created}","originator":"codex_cli_rs"}}}}"#
        );
        rollout.push('\n');
        for line in history.lines() {
            let (_, rest) = line.split_once(r#"","type""#).unwrap();
            rollout.push_str(&format!(r#"{{"timestamp":"{created}","type""#));
            rollout.push_str(rest);
            rollout.push('\n');
        }
        let later = |seconds: u32| created.replace(":00.000Z", &format!(":{seconds:02}.000Z"));
        for line in [
            format!(
                r#"{{"timestamp":"{}","type":"turn_context","payload":{{"model":"gpt-test"}}}}"#,
                later(10)
            ),
            format!(
                r#"{{"timestamp":"{}","type":"response_item","payload":{{"type":"message","role":"user","content":[{{"type":"input_text","text":"{turn} question"}}]}}}}"#,
                later(11)
            ),
            format!(
                r#"{{"timestamp":"{}","type":"event_msg","payload":{{"type":"user_message","message":"{turn} question","images":[]}}}}"#,
                later(12)
            ),
            format!(
                r#"{{"timestamp":"{}","type":"event_msg","payload":{{"type":"agent_message","message":"{turn} answer"}}}}"#,
                later(13)
            ),
        ] {
            rollout.push_str(&line);
            rollout.push('\n');
        }
        rollout
    }

    #[test]
    fn a_resume_naming_its_ancestors_converges_on_their_rollouts() {
        // As in the 2025 rollouts: a resume carries its ancestors' headers
        // under their own ids and replays their history.
        let parent = resume_2025(
            "parent-2025",
            "2025-12-11T01:58:00.000Z",
            GRAND_2025,
            "second",
        );
        let child = resume_2025("child-2025", "2025-12-11T22:16:00.000Z", &parent, "third");
        assert_eq!(child.matches(r#""type":"session_meta""#).count(), 3);
        let mut threads = Vec::new();
        for (rollout, name) in [
            (GRAND_2025, "grand"),
            (parent.as_str(), "parent"),
            (child.as_str(), "child"),
        ] {
            let (_directory, summary, fragment) = project_text(rollout, &format!("{name}.jsonl"));
            assert_eq!(summary.stats.held_back_records, 0, "{name}");
            assert_eq!(summary.stats.unresolved_tool_results, 0, "{name}");
            let tip = leaf(&fragment);
            let thread = blockdag::thread_to(fragment.facts(), tip);
            assert_eq!(
                ids_with_tag(&fragment, schema::block::KIND),
                thread.iter().copied().collect::<BTreeSet<_>>(),
                "{name} is one chain"
            );
            // The rollout's own session names its leaf.
            let locator = fragment
                .clone()
                .put::<UTF8String, _>(format!("session/{name}-2025"));
            assert!(
                exists!(pattern!(fragment.facts(), [{
                    _?receipt @ schema::source_projection::projects_to: tip,
                        schema::source_projection::source_locator: locator
                }])),
                "{name}"
            );
            threads.push(thread);
        }
        // Each replay is its ancestor's own thread; each continuation follows.
        assert_eq!(threads[0].len(), 3);
        assert_eq!(threads[1][..3], threads[0][..]);
        assert_eq!(threads[1].len(), 3 + 2);
        assert_eq!(threads[2][..5], threads[1][..]);
        assert_eq!(threads[2].len(), 5 + 2);
    }

    #[test]
    fn a_fork_adds_only_its_own_messages_and_occurrence_annotations() {
        let fork_text = fork_rollout();
        let (_parent_directory, parent) = project_fragments(PARENT_ROLLOUT, "parent.jsonl");
        let (_fork_directory, fork) = project_fragments(&fork_text, "fork.jsonl");

        let mut known = TribleSet::new();
        for fragment in &parent {
            known += fragment.facts().clone();
        }
        let novel = |fragment: &Fragment| fragment.facts().iter().any(|fact| !known.contains(fact));

        // Every fork node but its own two projects to a receipt closure the
        // parent already holds, node, fact and receipt alike: the replay's
        // copy times are not kept.
        let closures: Vec<&Fragment> = fork
            .iter()
            .filter(|fragment| has_tag(fragment, schema::block::KIND))
            .collect();
        assert_eq!(closures.len(), 5);
        assert_eq!(
            closures.iter().filter(|fragment| novel(fragment)).count(),
            2
        );

        // The only other fragment is the leaf's session: facts about a
        // receipt and nothing else.
        let mut union = Fragment::empty();
        for fragment in parent.iter().chain(&fork) {
            union += fragment.clone();
        }
        let receipts = ids_with_tag(&union, schema::source_projection::KIND);
        let occurrences: Vec<&Fragment> = fork
            .iter()
            .filter(|fragment| {
                fragment.root().is_some_and(|root| receipts.contains(&root))
                    && !has_tag(fragment, schema::source_projection::KIND)
            })
            .collect();
        assert_eq!(occurrences.len(), 1, "the leaf's session");
        for occurrence in occurrences {
            assert!(occurrence
                .facts()
                .iter()
                .all(|fact| receipts.contains(fact.e())));
        }

        // The shared prefix is projected once: one receipt per node. Each
        // replayed receipt carries its original record's time only.
        assert_eq!(receipts.len(), 5);
        assert_eq!(ids_with_tag(&union, schema::block::KIND).len(), 5);
        let copy_time =
            epoch_interval(parse_iso_timestamp("2026-08-03T09:00:00.500Z").unwrap()).unwrap();
        assert!(
            !exists!(pattern!(union.facts(), [{
                _?receipt @ schema::source_projection::source_timestamp: copy_time
            }])),
            "no receipt carries the time a record was copied"
        );
        let timed = receipts
            .iter()
            .filter(|receipt| {
                let receipt = **receipt;
                exists!(pattern!(union.facts(), [{
                    receipt @ schema::source_projection::source_timestamp: _?timestamp
                }]))
            })
            .count();
        assert_eq!(timed, 5, "the parent's three and the fork's own two");

        // Through a real writer cutting one piece per node: the fork's
        // replayed nodes are the parent's own intrinsic COMMITs, byte for
        // byte, so the fork adds the intrinsic COMMITs of its own two
        // messages and no other.
        let directory = tempfile::tempdir().unwrap();
        let pile = directory.path().join("archive.pile");
        let key = directory.path().join("archive.key");
        File::create(&pile).unwrap();
        crate::storage::initialize_signer(&pile, Some(&key)).unwrap();
        let parent_path = directory.path().join("parent.jsonl");
        let fork_path = directory.path().join("fork.jsonl");
        fs::write(&parent_path, PARENT_ROLLOUT).unwrap();
        fs::write(&fork_path, &fork_text).unwrap();
        let intrinsic_commits = |pile: &Path| -> BTreeSet<[u8; 32]> {
            let mut store = crate::storage::open_pile_strict(pile).unwrap();
            let snapshot = store.snapshot().unwrap();
            let commits = crate::storage::discovered_records(&snapshot)
                .unwrap()
                .commits()
                .iter()
                .map(|commit| commit.data())
                .filter(|data| {
                    let facts: TribleSet = snapshot
                        .get::<TribleSet, triblespace::core::blob::encodings::simplearchive::SimpleArchive>(
                            Handle::from_hash(*data),
                        )
                        .unwrap();
                    exists!(pattern!(&facts, [{
                        _?block @ metadata::tag: &schema::block::KIND
                    }]))
                })
                .map(|data| data.raw)
                .collect();
            drop(snapshot);
            store.close().unwrap();
            commits
        };

        for path in [&parent_path, &fork_path] {
            let mut writer = ArchiveImportWriter::open(&pile, Some(&key)).unwrap();
            writer.set_piece_bits(0);
            project_path(path, |projected| {
                writer.stage(projected.fragment, projected.identity)
            })
            .unwrap();
            assert!(!writer.commit_unit().unwrap().is_empty());
            writer.close(Ok(())).unwrap();
            if path == &parent_path {
                assert_eq!(intrinsic_commits(&pile).len(), 3);
            }
        }
        assert_eq!(intrinsic_commits(&pile).len(), 3 + 2);

        let archive =
            pollster::block_on(crate::archive_collection::ensure_local(&pile, Some(&key))).unwrap();
        let facts = archive.facts().unwrap();
        assert_eq!(
            find!(
                receipt: Id,
                pattern!(&facts, [{
                    ?receipt @ metadata::tag: &schema::source_projection::KIND
                }])
            )
            .count(),
            5
        );
    }

    #[test]
    fn a_prompt_is_perceived_once_as_the_response_item_the_model_was_given() {
        // The response item carries the prompt and its image as the model got
        // them; the user-message event after it is the UI's notice.
        let with_item = concat!(
            r#"{"timestamp":"2026-09-10T08:00:00.000Z","type":"session_meta","payload":{"id":"thread-prompt"}}"#,
            "\n",
            r#"{"timestamp":"2026-09-10T08:00:00.100Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<image name=[Image #1]>"},{"type":"input_image","image_url":"data:image/png;base64,iVBORw=="},{"type":"input_text","text":"</image>"},{"type":"input_text","text":"what is this?\n"}]}}"#,
            "\n",
            r#"{"timestamp":"2026-09-10T08:00:00.200Z","type":"event_msg","payload":{"type":"user_message","message":"what is this?","images":[],"local_images":["/home/ada/shot.png"]}}"#,
            "\n",
            r#"{"timestamp":"2026-09-10T08:00:01.000Z","type":"event_msg","payload":{"type":"agent_message","message":"a picture"}}"#,
            "\n",
        );
        let (_directory, summary, fragment) = project_text(with_item, "prompt.jsonl");
        assert_eq!(summary.stats.mirrored_prompts, 1);
        use schema::content_fact::{direction, modality};
        let prompt = content_facts(&fragment, modality::TEXT, direction::IN);
        assert_eq!(
            prompt.len(),
            3,
            "the item's three texts, and no second copy"
        );
        // The image is the bytes the model was given, not the UI's path.
        assert!(!exists!(pattern!(fragment.facts(), [{
            _?fact @ schema::content_fact::asset_pointer: _?pointer
        }])));
        assert_eq!(
            content_facts(&fragment, modality::IMAGE, direction::IN).len(),
            1
        );

        // Without a response item (an older format) the event is the prompt.
        let event_only = with_item
            .lines()
            .filter(|line| !line.contains(r#""response_item""#))
            .map(|line| format!("{line}\n"))
            .collect::<String>();
        let (_directory, summary, fragment) = project_text(&event_only, "event.jsonl");
        assert_eq!(summary.stats.mirrored_prompts, 0);
        assert_eq!(
            content_facts(&fragment, modality::TEXT, direction::IN).len(),
            1
        );
    }

    /// A prompt's event written before the response item that carries it,
    /// with harness context between them.
    const EVENT_FIRST_ROLLOUT: &str = concat!(
        r#"{"timestamp":"2026-09-20T08:00:00.000Z","type":"session_meta","payload":{"id":"thread-event-first"}}"#,
        "\n",
        r#"{"timestamp":"2026-09-20T08:00:00.001Z","type":"turn_context","payload":{"model":"gpt-test"}}"#,
        "\n",
        r#"{"timestamp":"2026-09-20T08:00:00.002Z","type":"response_item","payload":{"type":"message","role":"developer","content":[{"type":"input_text","text":"be brief"}]}}"#,
        "\n",
        r#"{"timestamp":"2026-09-20T08:00:00.003Z","type":"event_msg","payload":{"type":"user_message","message":"hello","images":[],"local_images":[]}}"#,
        "\n",
        r#"{"timestamp":"2026-09-20T08:00:00.004Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<environment>here</environment>"}]}}"#,
        "\n",
        r#"{"timestamp":"2026-09-20T08:00:00.005Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"hello"}]}}"#,
        "\n",
        r#"{"timestamp":"2026-09-20T08:00:00.500Z","type":"event_msg","payload":{"type":"agent_reasoning","text":"answer it"}}"#,
        "\n",
        r#"{"timestamp":"2026-09-20T08:00:01.000Z","type":"event_msg","payload":{"type":"agent_message","message":"hi"}}"#,
        "\n",
        r#"{"timestamp":"2026-09-20T08:00:01.001Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"hi"}]}}"#,
        "\n",
    );

    #[test]
    fn a_longer_rollout_only_appends_nodes() {
        // Each prefix of a rollout cut at a line end holds exactly a prefix
        // of the whole one's thread, with no dead end: what is not known yet
        // is held back.
        for (rollout, expected_held) in [
            (ROLLOUT, None),
            (ITEM_ROLLOUT, None),
            (LEGACY_ROLLOUT, None),
            (PARENT_ROLLOUT, None),
            // Cut after the event, and after the context behind it: the event
            // may yet be a mirror, so it and what follows wait.
            (EVENT_FIRST_ROLLOUT, Some(vec![0, 0, 0, 1, 2, 0, 0, 0, 0])),
            (GRAND_2025, None),
            (
                &resume_2025(
                    "parent-2025",
                    "2025-12-11T01:58:00.000Z",
                    GRAND_2025,
                    "second",
                ),
                None,
            ),
        ] {
            let (_whole_directory, whole_summary, whole) = project_text(rollout, "grow.jsonl");
            assert_eq!(whole_summary.stats.held_back_records, 0);
            let thread = blockdag::thread_to(whole.facts(), leaf(&whole));
            assert_eq!(
                ids_with_tag(&whole, schema::block::KIND),
                thread.iter().copied().collect::<BTreeSet<_>>()
            );
            let whole_receipts = ids_with_tag(&whole, schema::source_projection::KIND);
            let lines: Vec<&str> = rollout.split_inclusive('\n').collect();
            let mut held = Vec::new();
            for cut in 1..=lines.len() {
                let prefix: String = lines[..cut].concat();
                let (_directory, summary, part) = project_text(&prefix, "grow.jsonl");
                let nodes = ids_with_tag(&part, schema::block::KIND);
                assert_eq!(
                    nodes,
                    thread[..nodes.len()]
                        .iter()
                        .copied()
                        .collect::<BTreeSet<_>>(),
                    "cut after line {cut}: a prefix of the whole thread"
                );
                assert!(
                    ids_with_tag(&part, schema::source_projection::KIND).is_subset(&whole_receipts),
                    "cut after line {cut}"
                );
                held.push(summary.stats.held_back_records);
            }
            if let Some(expected) = expected_held {
                assert_eq!(held, expected);
            }
        }
        // The event is the response item's mirror once both are written.
        let (_directory, summary, _) = project_text(EVENT_FIRST_ROLLOUT, "whole.jsonl");
        assert_eq!(summary.stats.mirrored_prompts, 1);
    }

    #[test]
    fn a_finished_rollout_emits_its_trailing_event() {
        let lines: Vec<&str> = EVENT_FIRST_ROLLOUT.split_inclusive('\n').collect();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("stopped.jsonl");
        fs::write(&path, lines[..4].concat()).unwrap();
        let project = |finished_before| {
            let mut fragment = Fragment::empty();
            let summary = project_path_finished(&path, finished_before, |projected| {
                fragment += projected.fragment;
                Ok(())
            })
            .unwrap();
            (summary, fragment)
        };
        let (held, held_fragment) = project(None);
        assert_eq!(held.stats.held_back_records, 1);
        let cutoff = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
        let (flushed, flushed_fragment) = project(Some(cutoff));
        assert_eq!(flushed.stats.held_back_records, 0);
        assert_eq!(
            ids_with_tag(&flushed_fragment, schema::block::KIND).len(),
            ids_with_tag(&held_fragment, schema::block::KIND).len() + 1,
            "the event is emitted after the context before it"
        );
        use schema::content_fact::{direction, modality};
        // The instruction before it, and now the prompt.
        assert_eq!(
            content_facts(&held_fragment, modality::TEXT, direction::IN).len(),
            1
        );
        assert_eq!(
            content_facts(&flushed_fragment, modality::TEXT, direction::IN).len(),
            2
        );
    }

    #[test]
    fn a_compaction_is_perceived() {
        let rollout = concat!(
            r#"{"timestamp":"2026-09-10T08:00:00.000Z","type":"session_meta","payload":{"id":"thread-compact"}}"#,
            "\n",
            r#"{"timestamp":"2026-09-10T08:00:00.100Z","type":"event_msg","payload":{"type":"agent_message","message":"working"}}"#,
            "\n",
            r#"{"timestamp":"2026-09-10T08:00:00.200Z","type":"compacted","payload":{"message":"summary of the work so far","replacement_history":[{"type":"compaction","encrypted_content":"sealed-history"}]}}"#,
            "\n",
            r#"{"timestamp":"2026-09-10T08:00:00.300Z","type":"event_msg","payload":{"type":"agent_message","message":"continuing"}}"#,
            "\n",
        );
        let (_directory, summary, fragment) = project_text(rollout, "compact.jsonl");
        assert_eq!(
            summary.stats.source_projections, 4,
            "the message; the compaction's summary and sealed history; the message"
        );
        use schema::content_fact::{direction, modality};
        assert_eq!(
            content_facts(&fragment, modality::TEXT, direction::IN).len(),
            1
        );
        assert_eq!(
            content_facts(&fragment, modality::THINKING, direction::IN).len(),
            1
        );
        assert_eq!(
            content_facts(&fragment, modality::TEXT, direction::OUT).len(),
            2
        );
    }

    #[test]
    fn call_ids_and_envelope_times_stay_out_of_every_hashed_text() {
        let rollout = |call: &str, created: &str| {
            format!(
                concat!(
                    r#"{{"timestamp":"2026-09-10T08:00:00.000Z","type":"session_meta","payload":{{"id":"thread-ids"}}}}"#,
                    "\n",
                    r#"{{"timestamp":"2026-09-10T08:00:00.100Z","type":"response_item","payload":{{"type":"message","role":"user","content":[{{"type":"input_text","text":"run it"}}]}}}}"#,
                    "\n",
                    r#"{{"timestamp":"2026-09-10T08:00:00.200Z","type":"response_item","payload":{{"type":"function_call","id":"fc_{call}","call_id":"{call}","name":"shell","arguments":"{{}}","internal_chat_message_metadata_passthrough":{{"create_time":{created}}}}}}}"#,
                    "\n",
                    r#"{{"timestamp":"2026-09-10T08:00:00.300Z","type":"response_item","payload":{{"type":"function_call_output","id":"out_{call}","call_id":"{call}","output":"done"}}}}"#,
                    "\n",
                    r#"{{"timestamp":"2026-09-10T08:00:00.400Z","type":"response_item","payload":{{"type":"agent_message","id":"amsg_{call}","author":"/root/peer","recipient":"/root","content":[{{"type":"input_text","text":"peer says hi"}}],"internal_chat_message_metadata_passthrough":{{"create_time":{created}}},"created_at":"{created}"}}}}"#,
                    "\n",
                ),
                call = call,
                created = created,
            )
        };
        let (_first_directory, first_summary, first) =
            project_text(&rollout("call_1", "1788691762.1"), "first.jsonl");
        let (_second_directory, _, second) =
            project_text(&rollout("call_2", "1799999999.9"), "second.jsonl");
        assert_eq!(first_summary.stats.unresolved_tool_results, 0);
        assert_eq!(
            ids_with_tag(&first, schema::block::KIND),
            ids_with_tag(&second, schema::block::KIND)
        );
        assert_eq!(
            ids_with_tag(&first, schema::content_fact::KIND),
            ids_with_tag(&second, schema::content_fact::KIND)
        );
        assert!(exists!(pattern!(first.facts(), [{
            _?output @ schema::block::responds_to: _?call
        }])));
    }

    /// COMMIT records (data, metadata) of every Archive commit.
    fn commit_records(pile: &Path) -> BTreeSet<([u8; 32], [u8; 32])> {
        let mut store = crate::storage::open_pile_strict(pile).unwrap();
        let snapshot = store.snapshot().unwrap();
        let out = crate::storage::discovered_records(&snapshot)
            .unwrap()
            .commits()
            .iter()
            .map(|commit| (commit.data().raw, commit.metadata().raw))
            .collect();
        drop(snapshot);
        store.close().unwrap();
        out
    }

    #[test]
    fn a_fork_replay_reuses_the_parent_commit_records() {
        let fork_text = fork_rollout();
        let directory = tempfile::tempdir().unwrap();
        let pile = directory.path().join("archive.pile");
        let key = directory.path().join("archive.key");
        File::create(&pile).unwrap();
        crate::storage::initialize_signer(&pile, Some(&key)).unwrap();
        let parent_path = directory.path().join("parent.jsonl");
        let fork_path = directory.path().join("fork.jsonl");
        fs::write(&parent_path, PARENT_ROLLOUT).unwrap();
        fs::write(&fork_path, &fork_text).unwrap();
        let mut after_parent = BTreeSet::new();
        let mut published = Vec::new();
        for path in [&parent_path, &fork_path] {
            let mut writer = ArchiveImportWriter::open(&pile, Some(&key)).unwrap();
            writer.set_piece_bits(0);
            project_path(path, |projected| {
                writer.stage(projected.fragment, projected.identity)
            })
            .unwrap();
            published.push(writer.commit_unit().unwrap());
            writer.close(Ok(())).unwrap();
            if path == &parent_path {
                after_parent = commit_records(&pile);
            }
        }
        let after_fork = commit_records(&pile);
        let parent_data: BTreeSet<[u8; 32]> = after_parent.iter().map(|(data, _)| *data).collect();
        let repeated: Vec<_> = after_fork
            .difference(&after_parent)
            .filter(|(data, _)| parent_data.contains(data))
            .collect();
        assert!(
            repeated.is_empty(),
            "{} fork COMMITs repeat a parent piece's data under another metadata",
            repeated.len()
        );

        // The replayed nodes arrive with other annotations (no copy times):
        // the fork publishes annotation COMMITs that name the parent's nodes,
        // while their identity COMMITs are the parent's. This is a case the
        // two-COMMIT split exists for.
        let mut store = crate::storage::open_pile_strict(&pile).unwrap();
        let snapshot = store.snapshot().unwrap();
        let facts_of = |data: [u8; 32]| -> TribleSet {
            snapshot
                .get::<TribleSet, triblespace::core::blob::encodings::simplearchive::SimpleArchive>(
                    Handle::from_hash(triblespace::core::inline::Inline::new(data)),
                )
                .unwrap()
        };
        let mut parent_nodes = BTreeSet::new();
        for (data, _) in &after_parent {
            parent_nodes.extend(find!(
                node: Id,
                pattern!(&facts_of(*data), [{ ?node @ metadata::tag: &schema::block::KIND }])
            ));
        }
        let mut reannotated = BTreeSet::new();
        for (data, _) in after_fork.difference(&after_parent) {
            for node in find!(
                node: Id,
                pattern!(&facts_of(*data), [{
                    _?receipt @ schema::source_projection::projects_to: ?node
                }])
            ) {
                if parent_nodes.contains(&node) {
                    reannotated.insert(node);
                }
            }
        }
        // The fork publishes the parent's identity COMMITs, byte for byte.
        let parent_identity: Vec<_> = published[0]
            .commits
            .iter()
            .filter(|commit| {
                exists!(pattern!(&facts_of(commit.data().raw), [{
                    _?node @ metadata::tag: &schema::block::KIND
                }]))
            })
            .copied()
            .collect();
        drop(snapshot);
        store.close().unwrap();
        assert_eq!(parent_identity.len(), 3, "one identity COMMIT per node");
        for commit in &parent_identity {
            assert!(
                published[1].commits.contains(commit),
                "the fork did not republish a parent identity COMMIT"
            );
        }
        assert_eq!(parent_nodes.len(), 3);
        assert_eq!(
            reannotated, parent_nodes,
            "every replayed node is annotated anew"
        );
    }

    // -----------------------------------------------------------------
    // Pinned projections. Every record kind the item, header, fork and
    // replay paths read, spelled the ways a dynamic JSON reader and a
    // byte scanner could disagree on (duplicate keys, escapes, floats a
    // lossy decimal reader rounds, nesting depth, out-of-range numbers,
    // non-UTF-8 strings). The digests were taken from the importer as it
    // stood before its record reads moved to the scanner; they pin the
    // emitted facts and the projection summary exactly.
    // -----------------------------------------------------------------

    /// The emitted fragments' facts in order, and the summary.
    fn pinned_digest(name: &str, text: &[u8]) -> std::result::Result<String, String> {
        let mut hasher = blake3::Hasher::new();
        let summary = project_bytes(name, Bytes::from_source(text.to_vec()), |projected| {
            for trible in projected.fragment.facts().iter_ordered() {
                hasher.update(trible.as_raw());
            }
            hasher.update(b"|fragment|");
            Ok(())
        })
        .map_err(|error| format!("{error:#}"))?;
        hasher.update(format!("{summary:?}").as_bytes());
        Ok(hasher.finalize().to_hex()[..32].to_owned())
    }

    fn lines(lines: &[&str]) -> Vec<u8> {
        let mut text = Vec::new();
        for line in lines {
            text.extend_from_slice(line.replace("~u", "\\u").as_bytes());
            text.push(b'\n');
        }
        text
    }

    fn nested(depth: usize) -> String {
        format!("{}0{}", "[".repeat(depth), "]".repeat(depth))
    }

    /// Response items, compactions and world states in a rollout without
    /// events, so every item kind projects.
    fn item_rollout() -> Vec<u8> {
        lines(&[
            r#"{"timestamp":"2026-09-01T10:00:00.000Z","type":"session_meta","payload":{"id":"items-eq","session_id":"items-eq"}}"#,
            r#"{"timestamp":"2026-09-01T10:00:00.010Z","type":"turn_context","payload":{"model":"gpt-eq"}}"#,
            r#"{"timestamp":"2026-09-01T10:00:00.020Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"  first prompt ~u00e9~ud83d~ude00 \"q\"\n"},"bare string item","   ",{"type":"input_image","image_url":"data:image/png;base64,iVBORw0KGgo="},{"type":"input_image","image_url":"data:image/png;base64,***"},{"type":"input_image","image_url":"data:image/png,plain"},{"type":"input_image","url":"https://example.invalid/a.png"},{"type":"input_image","image_url":7,"url":"file:///x.png"},{"type":"mystery","value":0.30000000000000004,"n":123456789012345678901234567890,"neg":-9223372036854775809,"z":-0,"e":1E+2,"small":5e-324,"b":true,"nil":null,"arr":[1,-1,1.5,2.5e-3,18446744073709551615,18446744073709551616],"s":"\u0001\t\u001f\/"},{"text":7,"other":"x"},{"text":"   "},42,null,true]}}"#,
            r#"{"type":"response_item","payload":{"type":"message","role":"developer","content":"developer instructions","timestamp":"2026-09-01T10:00:01.000Z"}}"#,
            r#"{"timestamp":5,"type":"response_item","payload":{"type":"message","role":"user","content":null,"timestamp":"2026-09-01T10:00:01.100Z"}}"#,
            r#"{"timestamp":"2026-09-01T10:00:01.200Z","type":"response_item","payload":{"type":"message","role":"user"}}"#,
            r#"{"timestamp":"not-a-time","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"answer one"}]}}"#,
            r#"{"timestamp":"2026-09-01T10:00:01.300Z","type":"response_item","payload":{"type":"reasoning","summary":[{"type":"summary_text","text":"thinking a"},{"text":""},{"type":"x"},"loose"],"content":[{"type":"reasoning_text","text":"thinking b"}],"encrypted_content":"c2VhbGVkLXRva2Vu"}}"#,
            r#"{"timestamp":"2026-09-01T10:00:01.400Z","type":"response_item","payload":{"type":"reasoning","summary":"not an array","encrypted_content":""}}"#,
            r#"{"timestamp":"2026-09-01T10:00:01.500Z","type":"response_item","payload":{"type":"ghost_snapshot","ghost_commit":{"id":"abc"}}}"#,
            r#"{"timestamp":"2026-09-01T10:00:01.600Z","type":"response_item","payload":{"foo":1}}"#,
            r#"{"timestamp":"2026-09-01T10:00:01.700Z","type":"response_item","payload":{"type":5,"id":"x"}}"#,
            r#"{"timestamp":"2026-09-01T10:00:01.800Z","type":"response_item","payload":[1,2]}"#,
            r#"{"timestamp":"2026-09-01T10:00:02.000Z","type":"response_item","payload":{"type":"function_call","id":"fc_1","call_id":"call_1","status":"completed","name":"shell","arguments":"{\"cmd\":[\"ls\"]}","timestamp":"x","created_at":1.5,"create_time":2,"internal_chat_message_metadata_passthrough":{"a":1},"nested":{"z":1,"a":[0.1,1e21,1.7976931348623157e308,2.2250738585072014e-308,123456789.12345678,1e-7,0.1e1,100e-2,9007199254740993,9007199254740993.0,1.00000000000000011102230246251565404236316680908203125]},"dup":1,"dup":{"b":2,"a":[]}}}"#,
            r#"{"timestamp":"2026-09-01T10:00:02.100Z","type":"response_item","payload":{"type":"function_call_output","call_id":"call_1","output":"done \"quoted\" ~u2028"}}"#,
            r#"{"timestamp":"2026-09-01T10:00:02.200Z","type":"response_item","payload":{"type":"custom_tool_call","call_id":"call_2","name":"apply_patch","input":"*** Begin"}}"#,
            r#"{"timestamp":"2026-09-01T10:00:02.300Z","type":"response_item","payload":{"type":"custom_tool_call_output","call_id":"call_2","output":[{"type":"input_text","text":"line"},{"type":"input_image","image_url":"data:image/jpeg;base64,/9j/4AAQ"},"tail text",{"type":"other","detail":[1.25]}]}}"#,
            r#"{"timestamp":"2026-09-01T10:00:02.400Z","type":"response_item","payload":{"type":"local_shell_call","action":{"type":"exec","command":["ls"],"timeout_ms":10000}}}"#,
            r#"{"timestamp":"2026-09-01T10:00:02.500Z","type":"response_item","payload":{"type":"function_call_output","call_id":"call_missing","output":{"content":"x","success":true,"n":1.0}}}"#,
            r#"{"timestamp":"2026-09-01T10:00:02.600Z","type":"response_item","payload":{"type":"function_call_output","call_id":"call_1","output":""}}"#,
            r#"{"timestamp":"2026-09-01T10:00:02.700Z","type":"response_item","payload":{"type":"tool_search_output","output":null}}"#,
            r#"{"timestamp":"2026-09-01T10:00:02.800Z","type":"response_item","payload":{"type":"tool_search_output","output":3.25,"call_id":7}}"#,
            r#"{"timestamp":"2026-09-01T10:00:02.900Z","type":"response_item","payload":{"type":"web_search_call","status":"completed","action":{"type":"search","query":"q"}}}"#,
            r#"{"timestamp":"2026-09-01T10:00:03.000Z","type":"response_item","payload":{"type":"agent_message","id":"amsg_1","author":"/root/peer","recipient":"/root","content":[{"type":"input_text","text":"peer says hi"}],"created_at":"2026-09-01T10:00:03Z"}}"#,
            r#"{"timestamp":"2026-09-01T10:00:03.100Z","type":"compacted","payload":{"message":"summary text","replacement_history":[{"type":"message","content":[]},{"encrypted_content":"c2VhbGVk"},{"encrypted_content":""},{"encrypted_content":5},"str"]}}"#,
            r#"{"timestamp":"2026-09-01T10:00:03.200Z","type":"compacted","payload":{"message":"   ","replacement_history":{"encrypted_content":"c2VhbGVk"}}}"#,
            r#"{"timestamp":"2026-09-01T10:00:03.300Z","type":"world_state","payload":{"cwd":"/w","files":[{"path":"a","size":10}],"ratio":0.1,"deep":[[[[{"k":"v"}]]]]}}"#,
            r#"{"timestamp":"2026-09-01T10:00:03.400Z","type":"world_state","payload":{}}"#,
            r#"{"timestamp":"2026-09-01T10:00:03.500Z","type":"world_state"}"#,
            r#"{"timestamp":"2026-09-01T10:00:03.600Z","type":"world_state","payload":"just a string"}"#,
            r#"{"timestamp":"2026-09-01T10:00:03.700Z","type":"note","payload":{"text":"response_item"}}"#,
            r#"{"timestamp":"2026-09-01T10:00:03.800Z","type":"telemetry","payload":{}}"#,
            r#"{"timestamp":"2026-09-01T10:00:03.900Z","type":"telemetry","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"lost"}]},"payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"dup wins"}]}}"#,
            "{\"timestamp\":\"2026-09-01T10:00:04.000Z\",\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":[{\"type\":\"input_text\",\"text\":\"crlf line\"}]}} \r",
            r#"  {"timestamp":"2026-09-01T10:00:04.100Z","type":"response_item","payload":{"type":"function_call","name":"f","arguments":"{}","weird":[-0.0,-1e-400,1e-400,0e999999999999,4.9e-324,2.4703282292062328e-324]}}  "#,
        ])
    }

    /// The same kinds where an event stream carries the dialogue.
    const EVENT_ITEMS: &str = concat!(
        r#"{"timestamp":"2026-09-02T10:00:00.000Z","type":"session_meta","payload":{"id":"events-eq"}}"#,
        "\n",
        r#"{"timestamp":"2026-09-02T10:00:00.100Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"question"},{"type":"input_text","text":"context"}]}}"#,
        "\n",
        r#"{"timestamp":"2026-09-02T10:00:00.200Z","type":"event_msg","payload":{"type":"user_message","message":"question","images":[]}}"#,
        "\n",
        r#"{"timestamp":"2026-09-02T10:00:00.300Z","type":"response_item","payload":{"type":"reasoning","summary":[{"type":"summary_text","text":"from events"}],"encrypted_content":"c2VhbGVk"}}"#,
        "\n",
        r#"{"timestamp":"2026-09-02T10:00:00.400Z","type":"event_msg","payload":{"type":"agent_reasoning","text":"from events"}}"#,
        "\n",
        r#"{"timestamp":"2026-09-02T10:00:00.500Z","type":"event_msg","payload":{"type":"agent_message","message":"answer"}}"#,
        "\n",
        r#"{"timestamp":"2026-09-02T10:00:00.600Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"answer"}]}}"#,
        "\n",
        r#"{"timestamp":"2026-09-02T10:00:00.700Z","type":"event_msg","payload":{"type":"user_message","message":"unmirrored follow-up","images":[]}}"#,
        "\n",
    );

    /// The legacy bare format: a header naming the session, then bare items.
    fn legacy_rollout(header: &str) -> Vec<u8> {
        lines(&[
            header,
            r#"{"record_type":"state"}"#,
            r#"{"type":"message","role":"user","content":[{"type":"input_text","text":"legacy prompt"}]}"#,
            r#"{"type":"reasoning","summary":[{"type":"summary_text","text":"legacy thought"}],"encrypted_content":"c2VhbGVk"}"#,
            r#"{"type":"function_call","id":"fc","call_id":"c1","name":"shell","arguments":"{}","timestamp":"2025-04-01T10:00:01.000Z"}"#,
            r#"{"type":"function_call_output","call_id":"c1","output":"ok"}"#,
            r#"{"type":"message","role":"assistant","content":[{"type":"output_text","text":"legacy answer"}],"timestamp":"2025-04-01T10:00:02.000Z"}"#,
        ])
    }

    /// A fork replaying its parent; `turn` is the payload of the event
    /// that may end the replay.
    fn fork_eq(meta_extra: &str, ancestor: bool, context_turn: &str, turn: &str) -> Vec<u8> {
        let meta = format!(
            r#"{{"timestamp":"2026-08-03T09:00:00.000Z","type":"session_meta","payload":{{"id":"fork-eq","session_id":"fork-eq","forked_from_id":"parent-eq"{meta_extra}}}}}"#
        );
        let context = format!(
            r#"{{"timestamp":"2026-08-03T09:00:00.200Z","type":"turn_context","payload":{{"model":"gpt-old","turn_id":"{context_turn}"}}}}"#
        );
        let turn = format!(
            r#"{{"timestamp":"2026-08-03T09:00:00.700Z","type":"event_msg","payload":{{"type":"task_started",{turn}}}}}"#
        );
        let ancestor = if ancestor {
            r#"{"timestamp":"2026-08-03T09:00:00.100Z","type":"session_meta","payload":{"id":"parent-eq","session_id":"parent-eq"}}"#
        } else {
            r#"{"timestamp":"2026-08-03T09:00:00.100Z","type":"event_msg","payload":{"type":"token_count"}}"#
        };
        lines(&[
            &meta,
            ancestor,
            &context,
            r#"{"timestamp":"2026-08-03T09:00:00.300Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"replayed question"}]}}"#,
            r#"{"timestamp":"2026-08-03T09:00:00.300Z","type":"event_msg","payload":{"type":"user_message","message":"replayed question","images":[]}}"#,
            r#"{"timestamp":"2026-08-03T09:00:00.400Z","type":"event_msg","payload":{"type":"task_started","started_at":1785747540,"turn_id":"x"}}"#,
            r#"{"timestamp":"2026-08-03T09:00:00.500Z","type":"event_msg","payload":{"type":"task_started","started_at":1785747601,"huge":1e400}}"#,
            r#"{"timestamp":"2026-08-03T09:00:00.600Z","type":"event_msg","payload":{"type":"agent_message","message":"replayed answer"}}"#,
            &turn,
            r#"{"timestamp":"2026-08-03T09:00:00.800Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"own question"}]}}"#,
            r#"{"timestamp":"2026-08-03T09:00:00.800Z","type":"event_msg","payload":{"type":"user_message","message":"own question","images":[]}}"#,
            r#"{"timestamp":"2026-08-03T09:00:00.900Z","type":"event_msg","payload":{"type":"agent_message","message":"own answer"}}"#,
        ])
    }

    const BEFORE_FORK: &str = "019fc6d9-0820-7000-8000-000000000000";
    const AFTER_FORK: &str = "019fc6d9-f668-7000-8000-000000000001";

    fn pinned_fixtures() -> Vec<(String, Vec<u8>)> {
        let mut fixtures = vec![
            ("items".to_owned(), item_rollout()),
            ("events".to_owned(), EVENT_ITEMS.as_bytes().to_vec()),
            ("rollout".to_owned(), ROLLOUT.as_bytes().to_vec()),
            ("parent".to_owned(), PARENT_ROLLOUT.as_bytes().to_vec()),
            ("fork".to_owned(), fork_rollout().into_bytes()),
            ("grand-2025".to_owned(), GRAND_2025.as_bytes().to_vec()),
            (
                "resume-2025".to_owned(),
                resume_2025("own-2025", "2025-11-27T10:00:00.000Z", GRAND_2025, "own").into_bytes(),
            ),
            (
                "legacy".to_owned(),
                legacy_rollout(
                    r#"{"id":"legacy-eq","timestamp":"2025-04-01T10:00:00.000Z","instructions":null}"#,
                ),
            ),
            (
                "legacy-duplicate-id".to_owned(),
                legacy_rollout(r#"{"id":"legacy-old","id":"legacy-new","timestamp":"2025-04-01"}"#),
            ),
            (
                "legacy-escaped-id".to_owned(),
                legacy_rollout(
                    r#"{"id":"legacy~u002deq ","timestamp":"2025-04-01T10:00:00.000Z"}"#,
                ),
            ),
        ];
        let deep = format!(r#","deep":{}"#, nested(125));
        let too_deep = format!(r#","deep":{}"#, nested(126));
        let ends = |turn: &str| turn.to_owned();
        let cases: Vec<(&str, &str, bool, &str, String)> = vec![
            (
                "fork-float-start-turn-id",
                "",
                true,
                BEFORE_FORK,
                format!(r#""started_at":1785747601.5,"turn_id":"{AFTER_FORK}""#),
            ),
            (
                "fork-int-start",
                "",
                true,
                BEFORE_FORK,
                ends(r#""started_at":1785747601"#),
            ),
            (
                "fork-negative-zero-start",
                "",
                true,
                BEFORE_FORK,
                format!(r#""started_at":-0,"turn_id":"{AFTER_FORK}""#),
            ),
            (
                "fork-negative-start",
                "",
                true,
                BEFORE_FORK,
                format!(r#""started_at":-5,"turn_id":"{AFTER_FORK}""#),
            ),
            (
                "fork-u64-start",
                "",
                true,
                BEFORE_FORK,
                ends(r#""started_at":9223372036854775808"#),
            ),
            (
                "fork-exponent-start",
                "",
                true,
                BEFORE_FORK,
                ends(r#""started_at":1785747601e0"#),
            ),
            (
                "fork-string-start",
                "",
                true,
                BEFORE_FORK,
                ends(r#""started_at":"1785747601""#),
            ),
            (
                "fork-duplicate-start",
                "",
                true,
                BEFORE_FORK,
                ends(r#""started_at":1785747601,"started_at":null"#),
            ),
            (
                "fork-unparsable-turn",
                "",
                true,
                BEFORE_FORK,
                format!(r#""started_at":1785747601,"turn_id":"{AFTER_FORK}","bad":1e400"#),
            ),
            (
                "fork-context-ends-replay",
                "",
                true,
                AFTER_FORK,
                ends(r#""started_at":null"#),
            ),
            (
                "fork-single-meta",
                "",
                false,
                BEFORE_FORK,
                ends(r#""started_at":1785747601"#),
            ),
            (
                "fork-unparsable-meta",
                r#","huge":1e400"#,
                false,
                BEFORE_FORK,
                ends(r#""started_at":1785747601"#),
            ),
            (
                "fork-blank-forked-from",
                r#","forked_from_id":"  ""#,
                false,
                BEFORE_FORK,
                ends(r#""started_at":1785747601"#),
            ),
            (
                "fork-number-forked-from",
                r#","forked_from_id":7"#,
                false,
                BEFORE_FORK,
                ends(r#""started_at":1785747601"#),
            ),
            (
                "fork-deep-meta",
                &deep,
                false,
                BEFORE_FORK,
                ends(r#""started_at":1785747601"#),
            ),
            (
                "fork-too-deep-meta",
                &too_deep,
                false,
                BEFORE_FORK,
                ends(r#""started_at":1785747601"#),
            ),
        ];
        for (name, meta_extra, ancestor, context_turn, turn) in cases {
            fixtures.push((
                name.to_owned(),
                fork_eq(meta_extra, ancestor, context_turn, &turn),
            ));
        }
        fixtures
    }

    const PINNED: &[(&str, &str)] = &[
        ("items", "a5f233b8ab9c6c82b80c228de8ea8c03"),
        ("events", "56fc9c9011408479e935ab6772144717"),
        ("rollout", "7e68d9575176217307d7ad7fadaa9d14"),
        ("parent", "ff03a67b684fc0cf8cf4beeb962140de"),
        ("fork", "3076eb14ec4e0d1e28d040b8d9505577"),
        ("grand-2025", "2b8e563d46ef745d4f5e14005e3265ac"),
        ("resume-2025", "45ac3b0db5d271ce49184fb482f7acc3"),
        ("legacy", "5eb909b2e61ea0f840c9b8d29b80aa02"),
        ("legacy-duplicate-id", "cf5ab2c2062d726558383ec71993778a"),
        ("legacy-escaped-id", "60b98cad2380767e94a51f0ae14b99f4"),
        (
            "fork-float-start-turn-id",
            "3edff521e6c1b04d240092f1ddef86b9",
        ),
        ("fork-int-start", "12b55095bcae1a398b987b9b7f0304a9"),
        (
            "fork-negative-zero-start",
            "ef4b9824776b5f19f648ad5abb1ebe8d",
        ),
        ("fork-negative-start", "9dd675bad5d4b2fcd2a318813dbf2f33"),
        ("fork-u64-start", "012f90efeeb9b7ee275262cbe3206390"),
        ("fork-exponent-start", "bb1b8b79214ee45ff83918699f280869"),
        ("fork-string-start", "73d4bb13b87959c4b2b9b69b028bead1"),
        ("fork-duplicate-start", "f1019f5e381b754314ee76336a708a6b"),
        ("fork-unparsable-turn", "ade2e3293cba0768038017ebce115bc2"),
        (
            "fork-context-ends-replay",
            "1d47f775cde04c2e702521bafae026e5",
        ),
        ("fork-single-meta", "ea44ac49d874b902ee09a6f2f50d9e82"),
        ("fork-unparsable-meta", "2416ca06829f48a76aaf870e370bbc14"),
        ("fork-blank-forked-from", "f1e1d6cb96b0e27725cd04dce97beac9"),
        (
            "fork-number-forked-from",
            "208b03f8f3eeb34188bf4b4abbdcfaf2",
        ),
        ("fork-deep-meta", "22e1cd5dc8cd08a9e35812cb35ef4630"),
        ("fork-too-deep-meta", "5618ef4dffab52e10c1b00fd81bcb992"),
    ];

    #[test]
    fn record_reads_project_exactly_the_pinned_facts() {
        let mut actual = Vec::new();
        for (name, text) in pinned_fixtures() {
            let digest = pinned_digest(&format!("{name}.jsonl"), &text)
                .unwrap_or_else(|error| panic!("{name}: {error}"));
            assert_eq!(
                pinned_digest(&format!("{name}.jsonl"), &text).unwrap(),
                digest,
                "{name}: projection is deterministic"
            );
            actual.push((name, digest));
        }
        let rendered: String = actual
            .iter()
            .map(|(name, digest)| format!("        (\"{name}\", \"{digest}\"),\n"))
            .collect();
        assert_eq!(
            actual.len(),
            PINNED.len(),
            "pinned table is incomplete:\n{rendered}"
        );
        for ((name, digest), (pinned_name, pinned)) in actual.iter().zip(PINNED) {
            assert_eq!(name, pinned_name, "fixture order:\n{rendered}");
            assert_eq!(digest, pinned, "{name}:\n{rendered}");
        }
    }

    /// Records the importer cannot read, and near misses it reads.
    #[test]
    fn unreadable_records_are_left_out_exactly_where_they_were_refused() {
        let base = |extra: &[u8]| {
            let mut text = lines(&[
                r#"{"timestamp":"2026-09-03T10:00:00.000Z","type":"session_meta","payload":{"id":"bad-eq"}}"#,
                r#"{"timestamp":"2026-09-03T10:00:00.100Z","type":"event_msg","payload":{"type":"agent_message","message":"hello"}}"#,
            ]);
            text.extend_from_slice(extra);
            text.push(b'\n');
            text
        };
        let item = |payload: &str| {
            format!(r#"{{"timestamp":"2026-09-03T10:00:01.000Z","type":"world_state","payload":{payload}}}"#)
                .into_bytes()
        };
        let mut invalid_utf8 = item(r#"{"text":"ab"}"#);
        let at = invalid_utf8.len() - 4;
        invalid_utf8[at] = 0xff;
        let mut overlong = item(r#"{"text":"ab"}"#);
        let at = overlong.len() - 5;
        overlong[at] = 0xc0;
        overlong[at + 1] = 0xaf;
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum Outcome {
            Read,
            Warned,
            Refused,
        }
        use Outcome::{Read, Refused, Warned};
        let cases: Vec<(&str, Vec<u8>, Outcome)> = vec![
            ("trailing comma", item(r#"{"a":1,}"#), Warned),
            (
                "trailing garbage",
                [item("{}"), b" x".to_vec()].concat(),
                Warned,
            ),
            ("two values", [item("{}"), b" {}".to_vec()].concat(), Warned),
            (
                "unclosed",
                br#"{"type":"world_state","payload":{"a":1}"#.to_vec(),
                Warned,
            ),
            ("out of range", item(r#"{"n":1e400}"#), Refused),
            ("out of range negative", item(r#"{"n":-1e309}"#), Refused),
            (
                "long out of range",
                item(&format!(r#"{{"n":1{}}}"#, "0".repeat(400))),
                Refused,
            ),
            ("huge exponent", item(r#"{"n":1e99999999999}"#), Refused),
            ("zero huge exponent", item(r#"{"n":0e99999999999}"#), Read),
            ("tiny", item(r#"{"n":1e-99999999999}"#), Read),
            ("leading zero", item(r#"{"n":01}"#), Warned),
            ("bare fraction", item(r#"{"n":1.}"#), Warned),
            ("plus sign", item(r#"{"n":+1}"#), Warned),
            ("bad literal", item(r#"{"n":tru}"#), Warned),
            ("lone low surrogate", item(r#"{"s":"\udc00"}"#), Warned),
            ("lone high surrogate", item(r#"{"s":"\ud800x"}"#), Warned),
            ("bad escape", item(r#"{"s":"\q"}"#), Warned),
            ("raw control", item("{\"s\":\"a\u{1}b\"}"), Warned),
            ("invalid utf-8", invalid_utf8, Warned),
            ("overlong utf-8", overlong, Warned),
            ("depth 127", item(&nested(126)), Read),
            ("depth 128", item(&nested(127)), Refused),
            (
                "nested objects 128",
                item(&format!("{}1{}", r#"{"a":"#.repeat(127), "}".repeat(127))),
                Refused,
            ),
            (
                "nested objects 127",
                item(&format!("{}1{}", r#"{"a":"#.repeat(126), "}".repeat(126))),
                Read,
            ),
            // The grammar check has no depth of its own: deep nesting is
            // read to its last byte, then valid JSON meets the importer.
            ("513 opens, no closers", b"[".repeat(513), Warned),
            ("a hundred thousand opens", b"[".repeat(100_000), Warned),
            (
                "600 object opens, no closers",
                r#"{"a":"#.repeat(600).into_bytes(),
                Warned,
            ),
            ("arrays 600 deep", item(&nested(600)), Refused),
            (
                "objects 600 deep",
                item(&format!("{}1{}", r#"{"a":"#.repeat(600), "}".repeat(600))),
                Refused,
            ),
            (
                "600 deep, a wrong closer last",
                format!("{}{}}}", "[".repeat(600), "]".repeat(599)).into_bytes(),
                Warned,
            ),
            (
                "600 deep, garbage at the bottom",
                format!("{}x{}", "[".repeat(600), "]".repeat(600)).into_bytes(),
                Warned,
            ),
            (
                "600 deep, one closer short",
                item(&format!("{}0{}", "[".repeat(600), "]".repeat(599))),
                Warned,
            ),
            ("form feed", [item("{}"), b"\x0c".to_vec()].concat(), Warned),
            (
                "non-dialogue garbage",
                b"{\"type\":\"telemetry\" garbage".to_vec(),
                // Not JSON, though it was skipped unread before.
                Warned,
            ),
            (
                "bom",
                [b"\xef\xbb\xbf".to_vec(), item("{}")].concat(),
                Warned,
            ),
        ];
        // A record that is not JSON is left out with a warning, and the
        // import goes on: the record after it still lands. A valid record
        // outside the vocabulary is no warning. A JSON record the importer
        // cannot hold (a number out of range, nesting past its depth) is
        // refused as before, now with its line and bytes.
        let mut wrong = Vec::new();
        for (name, extra, read) in cases {
            let mut text = base(&extra);
            let start = text.len() - extra.len() - 1;
            let end = start + extra.len();
            text.extend_from_slice(
                br#"{"timestamp":"2026-09-03T10:00:02.000Z","type":"event_msg","payload":{"type":"agent_message","message":"after"}}"#,
            );
            text.push(b'\n');
            let result = project_bytes("bad.jsonl", Bytes::from_source(text), |_| Ok(()));
            // Every case is classified before anything is asserted, so a
            // failure names all the cases that went wrong, not the first.
            let seen = match result {
                Err(error) => {
                    let error = format!("{error:#}");
                    if !error.contains("line 3")
                        || !error.contains(&format!("bytes {start}..{end}"))
                    {
                        wrong.push(format!("{name}: refused without its place: {error}"));
                        continue;
                    }
                    Refused
                }
                Ok(summary) => {
                    let unreadable: Vec<u64> = summary
                        .damaged_lines
                        .iter()
                        .filter(|damaged| matches!(damaged.damage, Damage::Unreadable { .. }))
                        .map(|damaged| damaged.line)
                        .collect();
                    // hello, the world state when it reads, and after.
                    let shape = (
                        unreadable,
                        summary.damaged_lines.len(),
                        summary.stats.source_projections,
                    );
                    if shape == (vec![], 0, 3) {
                        Read
                    } else if shape == (vec![3], 1, 2) {
                        Warned
                    } else {
                        wrong.push(format!("{name}: neither read nor warned: {shape:?}"));
                        continue;
                    }
                }
            };
            if seen != read {
                wrong.push(format!("{name}: expected {read:?}, was {seen:?}"));
            }
        }
        assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
        // A legacy rollout's header must name the session.
        for (name, header, accepted) in [
            ("legacy", r#"{"id":"legacy-eq"}"#, true),
            ("blank id", r#"{"id":"  "}"#, false),
            ("number id", r#"{"id":7}"#, false),
            (
                "duplicate blanked",
                r#"{"id":"legacy-eq","id":null}"#,
                false,
            ),
            (
                "unparsable header",
                r#"{"id":"legacy-eq","n":1e400}"#,
                false,
            ),
            ("array header", r#"["legacy-eq"]"#, false),
        ] {
            let result = pinned_digest("legacy.jsonl", &legacy_rollout(header));
            assert_eq!(result.is_ok(), accepted, "{name}: {result:?}");
        }
    }

    // -----------------------------------------------------------------
    // Damaged lines. Invented records: a writer interrupted mid-line (a
    // full disk, a crash) and, sometimes, the same record written again
    // on the next line with a later timestamp.
    // -----------------------------------------------------------------

    const TORN_META: &str = r#"{"timestamp":"2026-12-01T08:00:00.000Z","ordinal":0,"type":"session_meta","payload":{"id":"torn-eq","session_id":"torn-eq"}}"#;

    fn said(ordinal: u64, at: &str, text: &str) -> String {
        format!(
            r#"{{"timestamp":"2026-12-01T08:00:{at}Z","ordinal":{ordinal},"type":"event_msg","payload":{{"type":"agent_message","message":"{text}"}}}}"#
        )
    }

    /// A record without an ordinal, as older rollouts write them.
    fn quiet(at: &str, text: &str) -> String {
        format!(
            r#"{{"timestamp":"2026-12-01T08:00:{at}Z","type":"event_msg","payload":{{"type":"agent_message","message":"{text}"}}}}"#
        )
    }

    /// A record whose last `lost` bytes a torn write never wrote.
    fn torn(record: &str, lost: usize) -> String {
        record[..record.len() - lost].to_owned()
    }

    fn rollout(lines: &[String]) -> String {
        lines.iter().map(|line| format!("{line}\n")).collect()
    }

    /// The summary and the nodes a rollout projects to.
    fn nodes(text: &str) -> (ProjectionSummary, BTreeSet<Id>) {
        let (_directory, summary, fragment) = project_text(text, "rollout.jsonl");
        (summary, ids_with_tag(&fragment, schema::block::KIND))
    }

    /// Line `number`'s bytes, counting lines from 1, without the newline.
    fn line_range(text: &str, number: u64) -> (u64, u64) {
        let mut start = 0;
        for (index, line) in text.split_inclusive('\n').enumerate() {
            if index as u64 + 1 == number {
                return (start as u64, (start + line.len() - 1) as u64);
            }
            start += line.len();
        }
        panic!("no line {number}");
    }

    fn unreadable_lines(summary: &ProjectionSummary) -> Vec<u64> {
        summary
            .damaged_lines
            .iter()
            .map(|damaged| {
                assert!(
                    matches!(damaged.damage, Damage::Unreadable { .. }),
                    "line {} is not claimed as recovered: {damaged:?}",
                    damaged.line
                );
                damaged.line
            })
            .collect()
    }

    #[test]
    fn a_torn_write_retried_on_the_next_line_is_recovered_and_the_rest_imports() {
        let middle = said(2, "02.000", "the middle answer");
        let retry = said(2, "07.500", "the middle answer");
        let lines = vec![
            TORN_META.to_owned(),
            said(1, "01.000", "before"),
            torn(&middle, 6),
            retry.clone(),
            said(3, "08.000", "after"),
        ];
        let text = rollout(&lines);
        let (summary, held) = nodes(&text);
        let repaired = rollout(&[lines[0].clone(), lines[1].clone(), retry, lines[4].clone()]);
        let (_, expected) = nodes(&repaired);
        assert_eq!(held.len(), 3);
        assert_eq!(
            held, expected,
            "the nodes of the file without the torn line"
        );
        let (start, end) = line_range(&text, 3);
        let (retry_start, retry_end) = line_range(&text, 4);
        assert_eq!(
            summary.damaged_lines,
            vec![DamagedLine {
                line: 3,
                start,
                end,
                damage: Damage::Retried {
                    ordinal: 2,
                    retry_line: 4,
                    retry_start,
                    retry_end,
                },
            }]
        );
        assert_eq!(summary.source_locator, "session/torn-eq");
    }

    #[test]
    fn a_torn_header_retried_on_the_next_line_still_names_the_session() {
        let retry = TORN_META.replace("08:00:00.000Z", "08:00:00.900Z");
        let text = rollout(&[torn(TORN_META, 9), retry, said(1, "01.000", "first")]);
        let (summary, held) = nodes(&text);
        assert_eq!(summary.source_locator, "session/torn-eq");
        assert_eq!(held.len(), 1);
        assert!(matches!(
            summary.damaged_lines.as_slice(),
            [DamagedLine {
                line: 1,
                damage: Damage::Retried {
                    ordinal: 0,
                    retry_line: 2,
                    ..
                },
                ..
            }]
        ));
    }

    /// Everything that is not exactly a torn write and its retry: the line
    /// is left out as unreadable, never claimed as recovered, and every
    /// readable record after it still lands.
    #[test]
    fn a_broken_line_that_is_not_exactly_a_retried_tear_is_unreadable() {
        let middle = said(2, "02.000", "the middle answer");
        let again = said(2, "05.000", "the middle answer");
        let retry = said(2, "07.500", "the middle answer");
        let before = said(1, "01.000", "before");
        let after = said(3, "08.000", "after");
        let unquiet = quiet("02.000", "the middle answer");
        let cases: Vec<(&str, Vec<String>, Vec<u64>, usize)> = vec![
            ("at the end", vec![torn(&middle, 6)], vec![3], 1),
            (
                "retry torn too",
                vec![torn(&middle, 30), torn(&retry, 6), after.clone()],
                vec![3, 4],
                2,
            ),
            (
                "bytes differ",
                vec![
                    torn(&middle, 6),
                    said(2, "07.500", "the middle reply"),
                    after.clone(),
                ],
                vec![3],
                3,
            ),
            (
                "ordinal differs",
                vec![
                    r#"{"timestamp":"2026-12-01T08:00:02.000Z","ordinal":2"#.to_owned(),
                    said(21, "07.500", "the middle answer"),
                    after.clone(),
                ],
                vec![3],
                3,
            ),
            (
                "no ordinal",
                vec![
                    torn(&unquiet, 6),
                    quiet("07.500", "the middle answer"),
                    after.clone(),
                ],
                vec![3],
                3,
            ),
            (
                "retry ordinal unreadable",
                vec![
                    torn(&middle, 6),
                    format!(r#"{},"ordinal":"two"}}"#, &retry[..retry.len() - 1]),
                    after.clone(),
                ],
                vec![3],
                3,
            ),
            (
                // A reader takes the last of a repeated name: the retry's
                // ordinal is then 5, though its bytes open like the tear's.
                "retry names another ordinal last",
                vec![
                    torn(&middle, 6),
                    format!(r#"{},"ordinal":5}}"#, &retry[..retry.len() - 1]),
                    after.clone(),
                ],
                vec![3],
                3,
            ),
            (
                "two torn attempts",
                vec![
                    torn(&middle, 30),
                    torn(&again, 6),
                    retry.clone(),
                    after.clone(),
                ],
                vec![3, 4],
                3,
            ),
            (
                "a blank line between",
                vec![
                    torn(&middle, 6),
                    String::new(),
                    retry.clone(),
                    after.clone(),
                ],
                vec![3],
                3,
            ),
        ];
        for (name, damaged, unreadable, projected) in cases {
            let mut lines = vec![TORN_META.to_owned(), before.clone()];
            lines.extend(damaged);
            let (summary, held) = nodes(&rollout(&lines));
            assert_eq!(unreadable_lines(&summary), unreadable, "{name}");
            assert_eq!(held.len(), projected, "{name}");
        }
    }

    #[test]
    fn a_line_of_nul_bytes_is_named_and_the_rollout_goes_on() {
        let text = rollout(&[
            TORN_META.to_owned(),
            said(1, "01.000", "before"),
            "\0".repeat(24),
            said(2, "02.000", "after"),
        ]);
        let (summary, held) = nodes(&text);
        assert_eq!(held.len(), 2);
        let (start, end) = line_range(&text, 3);
        assert!(
            matches!(
                summary.damaged_lines.as_slice(),
                [DamagedLine {
                    line: 3,
                    damage: Damage::Unreadable { all_nul: true, .. },
                    ..
                }]
            ),
            "{:?}",
            summary.damaged_lines
        );
        assert_eq!(
            (summary.damaged_lines[0].start, summary.damaged_lines[0].end),
            (start, end)
        );
    }

    #[test]
    fn a_readable_record_the_importer_refuses_names_its_line_and_bytes() {
        let text = rollout(&[
            TORN_META.to_owned(),
            said(1, "01.000", "before"),
            r#"{"timestamp":"2026-12-01T08:00:02.000Z","ordinal":2,"type":"event_msg"}"#.to_owned(),
        ]);
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("refused.jsonl");
        fs::write(&path, &text).unwrap();
        let error = format!("{:#}", project_path(&path, |_| Ok(())).unwrap_err());
        let (start, end) = line_range(&text, 3);
        assert!(error.contains("no object field \"payload\""), "{error}");
        assert!(error.contains("line 3"), "{error}");
        assert!(error.contains(&format!("bytes {start}..{end}")), "{error}");
    }
}
