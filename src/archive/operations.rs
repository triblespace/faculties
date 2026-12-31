//! Direct Archive operations over frozen canonical block-DAG observations.
//! Resident imports never open source names or attachment keys as host paths.

#[derive(Clone, Debug)]
pub struct Archive {
    pub(super) storage: crate::storage::Storage,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ImportSource {
    Agy,
    ChatGpt,
    ChatGptLibrary,
    ClaudeCode,
    ClaudeWeb,
    Codex,
    CodexCloud,
    Copilot,
    Gemini,
    Vibe,
}
#[derive(Clone, Debug)]
pub enum ImportSummary {
    Agy(AgyProjectionSummary),
    ChatGpt(ChatGptProjectionSummary),
    ChatGptLibrary(ChatGptLibraryProjectionSummary),
    ClaudeCode(ClaudeCodeProjectionSummary),
    ClaudeWeb(ClaudeWebProjectionSummary),
    Codex(CodexProjectionSummary),
    CodexCloud(CodexCloudProjectionSummary),
    Copilot(CopilotProjectionSummary),
    Gemini(GeminiProjectionSummary),
    Vibe(crate::archive_vibe::ProjectionSummary),
}
pub struct ImportReceipt {
    pub summary: ImportSummary,
    pub publication: UnitPublication,
}
impl ImportReceipt {
    pub fn write(&self, out: &mut Out<'_>) -> Result<()> {
        self.summary.write(
            &Publication {
                unit: self.publication.clone(),
                appended: None,
            },
            out,
        )
    }
}
/// What one import published: its unit's pieces and COMMITs, and how many
/// bytes the pile file grew by, when the store is a file the caller measured.
pub struct Publication {
    pub unit: UnitPublication,
    pub appended: Option<u64>,
}
impl ImportSummary {
    pub fn write(&self, publication: &Publication, out: &mut Out<'_>) -> Result<()> {
        match self {
            Self::Agy(s) => print_agy_import_summary(s, publication, out),
            Self::ChatGpt(s) => print_chatgpt_import_summary(s, publication, out),
            Self::ChatGptLibrary(s) => print_chatgpt_library_import_summary(s, publication, out),
            Self::ClaudeCode(s) => print_claude_code_import_summary(s, publication, out),
            Self::ClaudeWeb(s) => print_claude_web_import_summary(s, publication, out),
            Self::Codex(s) => print_codex_import_summary(s, publication, out),
            Self::CodexCloud(s) => print_codex_cloud_import_summary(s, publication, out),
            Self::Copilot(s) => print_copilot_import_summary(s, publication, out),
            Self::Gemini(s) => print_gemini_import_summary(s, publication, out),
            Self::Vibe(s) => print_vibe_import_summary(s, publication, out),
        }
    }
}
impl Archive {
    pub fn new(pile: PathBuf, key: Option<PathBuf>) -> Self {
        Self::with_storage(crate::storage::Storage::new(pile, key))
    }
    pub fn with_storage(storage: crate::storage::Storage) -> Self {
        Self { storage }
    }
    fn storage(&self) -> ArchiveStorage<'_> {
        ArchiveStorage {
            storage: &self.storage,
            notes: None,
        }
    }
    /// The reads list, show, thread and search answer over what is here
    /// ([`ArchiveStorage::read_facts`]); an error carries the notes of what
    /// they could not load. Replay advances its cursor past what it emits, so
    /// it reads completely: a turn held only in a foundation that is away
    /// would otherwise be passed over for good.
    fn with_operation<T>(
        &self,
        operation: impl FnOnce(ArchiveStorage<'_>) -> Result<T>,
    ) -> Result<T> {
        let notes = std::cell::RefCell::new(Vec::new());
        let result = self.storage.scope(|storage| {
            operation(ArchiveStorage {
                storage,
                notes: Some(&notes),
            })
        });
        result.map_err(|error| crate::storage::with_unread_notes(error, &notes.borrow()))
    }
    /// Publish one resident source atomically after complete successful scanning.
    /// Attachments are resident export filenames for ChatGPT and exact pointer
    /// keys for Gemini; other formats consume embedded assets and reject a map.
    pub fn import(
        &self,
        source: ImportSource,
        source_name: &str,
        bytes: Bytes,
        attachments: &BTreeMap<String, Bytes>,
    ) -> Result<ImportReceipt> {
        if source == ImportSource::Vibe {
            bail!("Vibe import requires an exact local session directory");
        }
        if source_name.trim().is_empty() || source_name.contains('\0') {
            bail!("resident Archive source name must be nonempty and contain no NUL");
        }
        if !attachments.is_empty()
            && !matches!(source, ImportSource::ChatGpt | ImportSource::Gemini)
        {
            bail!("this Archive format accepts embedded assets, not an external attachment map");
        }
        self.storage.with_authored(|author, runtime| {
            let mut writer = ArchiveImportWriter::selected(
                author,
                runtime.clone(),
                &self.storage,
            )?;
            let projection = match source {
                ImportSource::Vibe => unreachable!("Vibe requires an exact local session directory"),
                ImportSource::Agy => archive_agy::project_bytes(source_name, bytes, |p| {
                    writer.stage(p.fragment, p.identity)
                })
                .map(ImportSummary::Agy),
                ImportSource::ChatGpt => {
                    archive_chatgpt::project_bytes(source_name, bytes, attachments, |p| {
                        writer.stage(p.fragment, p.identity)
                    })
                    .map(ImportSummary::ChatGpt)
                }
                ImportSource::ChatGptLibrary => {
                    bail!("a ChatGPT file library is read from its export directory, not from one resident source")
                }
                ImportSource::ClaudeCode => {
                    archive_claude_code::project_bytes(source_name, bytes, |p| {
                        writer.stage(p.fragment, p.identity)
                    })
                    .map(ImportSummary::ClaudeCode)
                }
                ImportSource::ClaudeWeb => {
                    archive_claude_web::project_bytes(source_name, bytes, |p| {
                        writer.stage(p.fragment, p.identity)
                    })
                    .map(ImportSummary::ClaudeWeb)
                }
                ImportSource::Codex => archive_codex::project_bytes(source_name, bytes, |p| {
                    writer.stage(p.fragment, p.identity)
                })
                .map(ImportSummary::Codex),
                ImportSource::CodexCloud => {
                    archive_codex_cloud::project_bytes(source_name, bytes, |p| {
                        writer.stage(p.fragment, p.identity)
                    })
                    .map(ImportSummary::CodexCloud)
                }
                ImportSource::Copilot => archive_copilot::project_bytes(source_name, bytes, |p| {
                    writer.stage(p.fragment, p.identity)
                })
                .map(ImportSummary::Copilot),
                ImportSource::Gemini => {
                    archive_gemini::project_bytes(source_name, bytes, attachments, |p| {
                        writer.stage(p.fragment, p.identity)
                    })
                    .map(ImportSummary::Gemini)
                }
            };
            let summary = projection?;
            let publication = writer.end()?;
            Ok(ImportReceipt {
                summary,
                publication,
            })
        })
    }

    pub(crate) fn publish_projected_unit(
        &self,
        pieces: Vec<crate::archive_source::ProjectedSource>,
    ) -> Result<UnitPublication> {
        self.storage.with_authored(|author, runtime| {
            let mut writer = ArchiveImportWriter::selected(author, runtime.clone(), &self.storage)?;
            for piece in pieces {
                writer.stage(piece.fragment, piece.identity)?;
            }
            writer.end()
        })
    }

    /// Every read takes a [`Reading`]: whether it is forced, and the
    /// provider the caller declares, which decide what a recorded classifier
    /// stop withholds.
    pub fn list(&self, limit: usize, reading: Reading<'_>, out: &mut Out<'_>) -> Result<()> {
        self.with_operation(|storage| run_list(storage, limit, reading, out))
    }
    /// The files a source's library holds, by conversation and then time.
    pub fn list_library(&self, limit: usize, out: &mut Out<'_>) -> Result<()> {
        self.with_operation(|storage| run_list_library(storage, limit, out))
    }
    pub fn show(&self, prefix: &str, reading: Reading<'_>, out: &mut Out<'_>) -> Result<()> {
        self.with_operation(|storage| run_show(storage, prefix, reading, out))
    }
    pub fn thread(
        &self,
        prefix: &str,
        limit: usize,
        tail: Option<usize>,
        reading: Reading<'_>,
        out: &mut Out<'_>,
    ) -> Result<()> {
        self.with_operation(|storage| run_thread(storage, prefix, limit, tail, reading, out))
    }
    /// The thread's newest records, compact and within `max_bytes`
    /// ([`compact`]).
    pub fn thread_compact(
        &self,
        prefix: &str,
        max_bytes: usize,
        reading: Reading<'_>,
        out: &mut Out<'_>,
    ) -> Result<()> {
        self.with_operation(|storage| {
            compact::run_thread_compact(storage, prefix, max_bytes, reading, out)
        })
    }
    pub fn search(
        &self,
        text: &str,
        limit: usize,
        reading: Reading<'_>,
        out: &mut Out<'_>,
    ) -> Result<()> {
        self.with_operation(|storage| run_search(storage, text, limit, reading, out))
    }
    pub fn index(&self, out: &mut Out<'_>) -> Result<()> {
        self.with_operation(|storage| run_index(storage, out))
    }
    pub fn replay_start(&self, persona: &str, from: Epoch) -> Result<()> {
        validate_persona(persona)?;
        let storage = self.storage();
        let facts = storage.load_comb()?;
        let position = from - hifitime::Duration::from_total_nanoseconds(1);
        if let Some(fragment) =
            plan_cursor_update(&facts, REPLAY_STREAM, persona, Some(position), None)?
        {
            publish_cursor_update(storage, fragment)?;
        }
        Ok(())
    }
    pub fn replay_stop(&self, persona: &str) -> Result<()> {
        validate_persona(persona)?;
        let storage = self.storage();
        let facts = storage.load_comb()?;
        if let Some(fragment) = plan_cursor_update(&facts, REPLAY_STREAM, persona, None, None)? {
            publish_cursor_update(storage, fragment)?;
        }
        Ok(())
    }
    pub fn replay(
        &self,
        persona: &str,
        limit: usize,
        with_tools: bool,
        reading: Reading<'_>,
        out: &mut Out<'_>,
    ) -> Result<()> {
        self.with_operation(|storage| run_replay(storage, limit, with_tools, reading, persona, out))
    }
}
fn validate_persona(persona: &str) -> Result<()> {
    if persona.trim().is_empty() {
        bail!("archive replay requires a nonempty explicit persona");
    }
    Ok(())
}

#[path = "compact.rs"]
pub mod compact;
#[path = "conversation.rs"]
mod conversation;
pub(crate) use conversation::{
    conversation_nodes, order_nodes, timed_ancestry, timed_conversation, utc,
};

#[cfg(test)]
use crate::storage::FactView;
use crate::storage::{AcquiringReader, FacultySnapshot};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
#[cfg(test)]
use std::path::Path;
use std::path::PathBuf;

use crate::archive_agy::{self, ProjectionSummary as AgyProjectionSummary};
use crate::archive_chatgpt::{self, ProjectionSummary as ChatGptProjectionSummary};
use crate::archive_chatgpt_library::ProjectionSummary as ChatGptLibraryProjectionSummary;
use crate::archive_claude_code::{self, ProjectionSummary as ClaudeCodeProjectionSummary};
use crate::archive_claude_web::{self, ProjectionSummary as ClaudeWebProjectionSummary};
use crate::archive_codex::{self, ProjectionSummary as CodexProjectionSummary};
use crate::archive_codex_cloud::{self, ProjectionSummary as CodexCloudProjectionSummary};
use crate::archive_collection::{
    self as archive_collection, ArchiveImportWriter, ArchiveTimelineBlock, ArchiveTimelineCursor,
    UnitPublication,
};
use crate::archive_copilot::{self, ProjectionSummary as CopilotProjectionSummary};
use crate::archive_gemini::{self, ProjectionSummary as GeminiProjectionSummary};
#[cfg(test)]
use crate::collection_names::open_configured;
use crate::comb::{self as comb_model, CursorDraft, CursorResolution, CursorState};
use crate::schemas::blockdag as archive_schema;
use crate::schemas::memory::DEFAULT_COMB_SCOPE_ID;
use crate::storage::FactArchive;
#[cfg(test)]
use crate::storage::{load_signer, open_pile_strict};
use anyhow::{anyhow, bail, Context, Result};
use hifitime::Epoch;
use triblespace::core::collection::CollectionSnapshotExt;
#[cfg(test)]
use triblespace::core::collection::CollectionStoreExt;
use triblespace::core::id::{Id, RawId};
use triblespace::core::inline::encodings::genid::GenId;
use triblespace::core::inline::Encodes;
use triblespace::core::inline::{Inline, RawInline, TryToInline};
use triblespace::core::repo::{BlobStoreGet, SnapshotSource};
use triblespace::core::trible::Fragment;

use anybytes::View;
use triblespace::core::blob::encodings::succinctarchive::Rank9AcceleratedSuccinctArchiveBlob;
use triblespace::core::collection::AttachedSnapshot;
use triblespace::core::metadata;
use triblespace::prelude::blobencodings::{RawBytes, UTF8String};
use triblespace::prelude::inlineencodings::Handle;
use triblespace::prelude::{and, exists, find, pattern};
use triblespace_search::tokens::hash_tokens;

type PileSnapshot = AcquiringReader<FacultySnapshot>;
type TextHandle = Inline<Handle<UTF8String>>;
type RawHandle = Inline<Handle<RawBytes>>;

use crate::out::Out;
use anybytes::Bytes;
#[derive(Clone, Copy)]
struct ArchiveStorage<'a> {
    storage: &'a crate::storage::Storage,
    /// Where a read over what is here leaves the notes of what it could not
    /// load, for an error to carry.
    notes: Option<&'a std::cell::RefCell<Vec<String>>>,
}

struct ReplayView {
    archive: archive_collection::StoredArchive,
    comb_facts: FactArchive,
}

impl ArchiveStorage<'_> {
    /// The facts `observed` holds, its unread foundations named beside the
    /// answer on `out` (and kept for an error to carry).
    fn read_facts(
        &self,
        observed: &archive_collection::StoredArchive,
        out: &mut Out<'_>,
    ) -> Result<FactArchive> {
        let notes = crate::storage::unread_foundations_note("Archive", observed.unread())
            .into_iter()
            .collect();
        self.keep_notes(notes, out)?;
        Ok(observed.facts().clone())
    }

    /// [`Self::read_facts`] over search's own observation, which its bounded
    /// upkeep took. Bytes that are here but form no archive fail the read.
    fn read_search_facts(
        &self,
        observed: &AttachedSnapshot<PileSnapshot, Rank9AcceleratedSuccinctArchiveBlob>,
        out: &mut Out<'_>,
    ) -> Result<FactArchive> {
        let mut notes = Vec::new();
        let facts = crate::storage::acquire_attached_facts_noted(observed, "Archive", &mut notes)?;
        self.keep_notes(notes, out)?;
        Ok(facts)
    }

    /// Name `notes` beside the answer on `out`, and keep them for an error.
    fn keep_notes(&self, notes: Vec<String>, out: &mut Out<'_>) -> Result<()> {
        out.notes(&notes)?;
        if let Some(kept) = self.notes {
            kept.borrow_mut().extend(notes);
        }
        Ok(())
    }

    fn load(&self) -> Result<archive_collection::StoredArchive> {
        archive_collection::stored_with_storage(self.storage)
    }

    /// The Comb's cursors, strictly: a cursor update supersedes the cursor it
    /// read, so a cursor the stored index does not reach refuses the read
    /// rather than forking the track.
    fn load_comb(&self) -> Result<FactArchive> {
        self.storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let store = writer.store();
            let source = self.storage.open_collection_read_as(
                store,
                DEFAULT_COMB_SCOPE_ID,
                &node,
                runtime,
            )?;
            let reader = AcquiringReader::new(store.snapshot()?, runtime.clone());
            crate::storage::stored_facts_complete(&reader, source)
                .context("read the stored Comb index")
        })
    }

    /// The Archive and its separate Comb cursor collection at one watermark,
    /// both through their stored Rank9 indexes. The Archive is only read;
    /// payload reads below keep the same boundary and never advance the
    /// cursor boundary.
    fn load_replay(&self) -> Result<ReplayView> {
        self.storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let store = writer.store();
            let archive_source = self.storage.open_collection_read_as(
                store,
                archive_schema::DEFAULT_SCOPE_ID,
                &node,
                runtime,
            )?;
            let comb_source = self.storage.open_collection_read_as(
                store,
                DEFAULT_COMB_SCOPE_ID,
                &node,
                runtime,
            )?;
            let after = AcquiringReader::new(
                store
                    .snapshot()
                    .context("freeze the Archive replay snapshot")?,
                runtime.clone(),
            );
            let comb_facts = crate::storage::stored_facts_complete(&after, comb_source)
                .context("read the stored Comb index")?;
            let archive = archive_collection::StoredArchive::read(after, archive_source)?;
            Ok(ReplayView {
                archive,
                comb_facts,
            })
        })
    }
}

fn print_agy_import_summary(
    summary: &AgyProjectionSummary,
    publication: &Publication,
    out: &mut Out<'_>,
) -> Result<()> {
    out.line(format!(
        "projected {} Antigravity transcript file(s), emitted {} fragment(s), {} node(s), {} fact(s)",
        summary.files_scanned,
        summary.fragments_emitted,
        summary.stats.projections_emitted,
        summary.stats.content_parts,
    ))?;
    out.line(format!(
        "records={} raw_only={} missing_predecessors={} unresolved_tool_results={}",
        summary.stats.records_seen,
        summary.stats.contentless_records,
        summary.stats.missing_predecessors,
        summary.stats.unresolved_tool_results,
    ))?;
    if summary.trailing_bytes_held != 0 {
        out.line(format!(
            "held back {} trailing Antigravity bytes in an unterminated line",
            summary.trailing_bytes_held,
        ))?;
    }
    print_collection_publication(publication, out)?;
    Ok(())
}

fn print_vibe_import_summary(
    summary: &crate::archive_vibe::ProjectionSummary,
    publication: &Publication,
    out: &mut Out<'_>,
) -> Result<()> {
    out.line(format!(
        "Vibe session={} coverage={} export_outcome={} nodes={} unresolved_tool_results={}",
        summary.session_id,
        summary.coverage(),
        summary.export_outcome.as_deref().unwrap_or("absent"),
        summary.stats.projections_emitted,
        summary.stats.unresolved_tool_results,
    ))?;
    out.line(format!(
        "segments={} journal_records={} completed_calls={} catalog_replacements={} failed_calls={} pending_calls={} streamed_calls={} trailing_bytes_held={} unsupported_parts={} unmatched_assistant_inputs={}",
        summary.segments,
        summary.journal_records,
        summary.completed_calls,
        summary.catalog_replacements,
        summary.failed_calls,
        summary.pending_calls,
        summary.streamed_calls,
        summary.trailing_bytes_held,
        summary.unsupported_parts,
        summary.unmatched_assistant_inputs,
    ))?;
    if let Some(sequence) = summary.missing_sequence {
        out.line(format!(
            "Vibe journal prefix ends before sequence {sequence}"
        ))?;
    }
    print_collection_publication(publication, out)
}

fn print_chatgpt_import_summary(
    summary: &ChatGptProjectionSummary,
    publication: &Publication,
    out: &mut Out<'_>,
) -> Result<()> {
    out.line(format!(
        "projected {} ChatGPT shard(s), {} conversation(s), {} mapping node(s), {} node(s), {} fact(s)",
        summary.files_scanned,
        summary.conversations_seen,
        summary.mapping_nodes_seen,
        summary.stats.projections_emitted,
        summary.stats.content_parts,
    ))?;
    out.line(format!(
        "attachments={} resolved={} raw_only={} missing_predecessors={} unresolved_tool_results={}",
        summary.attachments_seen,
        summary.attachments_resolved,
        summary.stats.contentless_records,
        summary.stats.missing_predecessors,
        summary.stats.unresolved_tool_results,
    ))?;
    print_collection_publication(publication, out)?;
    Ok(())
}

fn print_chatgpt_library_import_summary(
    summary: &ChatGptLibraryProjectionSummary,
    publication: &Publication,
    out: &mut Out<'_>,
) -> Result<()> {
    out.line(format!(
        "projected a ChatGPT file library: {} record(s), {} observed, {} named by a conversation, {} not shipped",
        summary.records_seen,
        summary.observed,
        summary.named_by_conversation,
        summary.not_shipped,
    ))?;
    out.line(format!(
        "observed {} bytes: generations={} located={}",
        summary.bytes, summary.generations, summary.located,
    ))?;
    for (media_type, count) in &summary.media_types {
        out.line(format!("observed: {media_type} {count}"))?;
    }
    for (path, count) in &summary.dropped {
        out.line(format!("left out: {path} held a value {count} time(s)"))?;
    }
    print_collection_publication(publication, out)?;
    Ok(())
}

fn print_claude_code_import_summary(
    summary: &ClaudeCodeProjectionSummary,
    publication: &Publication,
    out: &mut Out<'_>,
) -> Result<()> {
    out.line(format!(
        "projected {} Claude Code file(s), emitted {} fragment(s), {} node(s), {} fact(s)",
        summary.files_scanned,
        summary.fragments_emitted,
        summary.stats.source_projections,
        summary.stats.content_parts,
    ))?;
    out.line(format!(
        "skipped={} missing_identity={} skipped_parents={} unresolved_parents={} unresolved_tool_results={} undecodable_images={} held_back={} record(s)/{} fact(s)",
        summary.stats.skipped_records,
        summary.stats.missing_source_identity,
        summary.stats.skipped_parents,
        summary.stats.unresolved_parents,
        summary.stats.unresolved_tool_results,
        summary.stats.undecodable_images,
        summary.stats.held_back_records,
        summary.stats.held_back_facts,
    ))?;
    print_collection_publication(publication, out)?;
    Ok(())
}

fn print_codex_import_summary(
    summary: &CodexProjectionSummary,
    publication: &Publication,
    out: &mut Out<'_>,
) -> Result<()> {
    out.line(format!(
        "projected {} Codex rollout file(s), emitted {} fragment(s), {} node(s), {} fact(s)",
        summary.files_scanned,
        summary.fragments_emitted,
        summary.stats.source_projections,
        summary.stats.content_parts,
    ))?;
    let recovered = summary
        .damaged_lines
        .iter()
        .filter(|damaged| matches!(damaged.damage, archive_codex::Damage::Retried { .. }))
        .count();
    out.line(format!(
        "records={} skipped={} mirrored_prompts={} held_back={} record(s)/{} fact(s) invalid_timestamps={} undecodable_assets={} frozen_bytes={} trailing_bytes_ignored={} recovered_retries={} unreadable_lines={}",
        summary.stats.records_seen,
        summary.stats.skipped_records,
        summary.stats.mirrored_prompts,
        summary.stats.held_back_records,
        summary.stats.held_back_facts,
        summary.stats.invalid_timestamps,
        summary.stats.undecodable_assets,
        summary.frozen_bytes,
        summary.trailing_bytes_ignored,
        recovered,
        summary.damaged_lines.len() - recovered,
    ))?;
    // Where the source is damaged, by place only: never its content.
    let source = format!(
        "{} ({})",
        summary.source_locator,
        summary.source_path.display()
    );
    for damaged in &summary.damaged_lines {
        let at = format!(
            "line {} (bytes {}..{})",
            damaged.line, damaged.start, damaged.end
        );
        out.line(match &damaged.damage {
            archive_codex::Damage::Retried {
                ordinal,
                retry_line,
                retry_start,
                retry_end,
            } => format!(
                "recovered: {source} {at} is a torn write of ordinal {ordinal}; line {retry_line} (bytes {retry_start}..{retry_end}) is its complete retry and holds every byte it held after its timestamp. The retry was imported; only the torn attempt's timestamp is not kept."
            ),
            archive_codex::Damage::Unreadable { all_nul, reason } => format!(
                "warning: {source} {at} is not readable ({}) and was not imported; what it held is not known.",
                if *all_nul { "all NUL bytes".to_owned() } else { reason.clone() }
            ),
        })?;
    }
    print_collection_publication(publication, out)?;
    Ok(())
}

fn print_codex_cloud_import_summary(
    summary: &CodexCloudProjectionSummary,
    publication: &Publication,
    out: &mut Out<'_>,
) -> Result<()> {
    out.line(format!(
        "projected {} Codex cloud file(s), {} task(s), {} turn(s), {} node(s), {} fact(s)",
        summary.files_scanned,
        summary.tasks_seen,
        summary.turns_seen,
        summary.stats.projections_emitted,
        summary.stats.content_parts,
    ))?;
    out.line(format!(
        "records={} contentless={} empty_texts={} unresolved_files={} missing_predecessors={}",
        summary.stats.records_seen,
        summary.stats.contentless_records,
        summary.empty_texts,
        summary.unresolved_files,
        summary.stats.missing_predecessors,
    ))?;
    for (path, count) in &summary.dropped {
        out.line(format!("left out: {path} held a value {count} time(s)"))?;
    }
    print_collection_publication(publication, out)?;
    Ok(())
}

fn print_claude_web_import_summary(
    summary: &ClaudeWebProjectionSummary,
    publication: &Publication,
    out: &mut Out<'_>,
) -> Result<()> {
    out.line(format!(
        "projected {} Claude Web export file(s), emitted {} fragment(s), {} conversation(s), {} message(s), {} fact(s)",
        summary.files_scanned,
        summary.fragments_emitted,
        summary.stats.conversations,
        summary.stats.messages,
        summary.stats.common.content_parts,
    ))?;
    out.line(format!(
        "attachments={} extracted_contents={} missing_conversation_ids={} missing_message_ids={} invalid_timestamps={} missing_predecessors={}",
        summary.stats.attachments,
        summary.stats.extracted_contents,
        summary.stats.missing_conversation_uuids,
        summary.stats.missing_message_uuids,
        summary.stats.invalid_timestamps,
        summary.stats.common.missing_predecessors,
    ))?;
    print_collection_publication(publication, out)?;
    Ok(())
}

fn print_copilot_import_summary(
    summary: &CopilotProjectionSummary,
    publication: &Publication,
    out: &mut Out<'_>,
) -> Result<()> {
    out.line(format!(
        "projected {} Copilot session file(s), ignored {} unrelated JSON file(s), emitted {} fragment(s), {} node(s), {} fact(s)",
        summary.files_scanned,
        summary.files_ignored,
        summary.fragments_emitted,
        summary.stats.projections_emitted,
        summary.stats.content_parts,
    ))?;
    out.line(format!(
        "records={} raw_only={} missing_predecessors={} unresolved_tool_results={}",
        summary.stats.records_seen,
        summary.stats.contentless_records,
        summary.stats.missing_predecessors,
        summary.stats.unresolved_tool_results,
    ))?;
    print_collection_publication(publication, out)?;
    Ok(())
}

fn print_gemini_import_summary(
    summary: &GeminiProjectionSummary,
    publication: &Publication,
    out: &mut Out<'_>,
) -> Result<()> {
    out.line(format!(
        "projected {} Gemini Takeout file(s), ignored {} unrelated HTML file(s), {} activity card(s), {} node(s), {} fact(s)",
        summary.files_scanned,
        summary.files_ignored,
        summary.cards_seen,
        summary.stats.projections_emitted,
        summary.stats.content_parts,
    ))?;
    out.line(format!(
        "assets={} resolved={} raw_only={} missing_predecessors={} unresolved_tool_results={}",
        summary.assets_seen,
        summary.assets_resolved,
        summary.stats.contentless_records,
        summary.stats.missing_predecessors,
        summary.stats.unresolved_tool_results,
    ))?;
    print_collection_publication(publication, out)?;
    Ok(())
}

fn print_collection_publication(publication: &Publication, out: &mut Out<'_>) -> Result<()> {
    let unit = &publication.unit;
    let mut line = format!(
        "Archive collection: {} piece(s) in {} COMMIT(s)",
        unit.pieces,
        unit.commits.len()
    );
    if let Some(appended) = publication.appended {
        line.push_str(&format!(", {appended} bytes appended to the pile"));
    }
    out.line(line)?;
    Ok(())
}

fn short_id(id: Id) -> String {
    format!("{id:X}").chars().take(8).collect()
}

fn snippet(text: &str, max: usize) -> String {
    let mut out = String::new();
    for (count, ch) in text.chars().enumerate() {
        if count == max {
            out.push_str("...");
            break;
        }
        out.push(if ch == '\n' || ch == '\r' { ' ' } else { ch });
    }
    out
}

fn format_interval(interval: Option<(i128, i128)>) -> String {
    let Some((lower, upper)) = interval else {
        return "<untimed>".to_owned();
    };
    let lower = Epoch::from_tai_duration(hifitime::Duration::from_total_nanoseconds(lower));
    let upper = Epoch::from_tai_duration(hifitime::Duration::from_total_nanoseconds(upper));
    if lower == upper {
        lower.to_string()
    } else {
        format!("{lower}..{upper}")
    }
}

fn read_text(reader: &PileSnapshot, handle: TextHandle) -> Result<String> {
    let value: View<str> = reader.get(handle).context("read Archive text")?;
    Ok(value.to_string())
}

fn entity_label(
    facts: &FactArchive,
    reader: &PileSnapshot,
    id: Id,
    namespace: &str,
) -> Result<String> {
    let names: BTreeSet<_> = find!(
        value: TextHandle,
        pattern!(facts, [{ id @ metadata::name: ?value }])
    )
    .map(|handle| read_text(reader, handle))
    .collect::<Result<_>>()?;
    if names.is_empty() {
        Ok(format!("{namespace}:{id:X}"))
    } else {
        Ok(names.into_iter().collect::<Vec<_>>().join(" / "))
    }
}

fn projection_actor(facts: &FactArchive, reader: &PileSnapshot, projection: Id) -> Result<String> {
    let mut values = Vec::new();
    for attribute in [
        &*archive_schema::source_projection::raw_author,
        &*archive_schema::source_projection::raw_role,
        &*archive_schema::source_projection::raw_model,
    ] {
        let handles: BTreeSet<_> = find!(
            value: TextHandle,
            pattern!(facts, [{ projection @ attribute: ?value }])
        )
        .collect();
        for handle in handles {
            values.push(read_text(reader, handle)?);
        }
    }
    let mut actor = if values.is_empty() {
        "<unattributed>".to_owned()
    } else {
        values.join("/")
    };
    if exists!(pattern!(facts, [{
        projection @ metadata::tag: archive_schema::source_projection::COMPACTION_SUMMARY
    }])) {
        actor.push_str(" [source compaction summary]");
    }
    let outcomes: BTreeSet<TextHandle> = find!(
        outcome: TextHandle,
        pattern!(facts, [{ projection @ archive_schema::source_projection::raw_outcome: ?outcome }])
    )
    .collect();
    for outcome in outcomes {
        write!(actor, " [source outcome {}]", read_text(reader, outcome)?)?;
    }
    Ok(actor)
}

fn block_snippet(
    facts: &FactArchive,
    reader: &PileSnapshot,
    block: Id,
    reading: Reading<'_>,
) -> Result<String> {
    let note = match guard(facts, reader, block, reading)? {
        Guard::Withhold(line) => return Ok(line),
        Guard::Note(line) => format!(" [{line}]"),
        Guard::Clear => String::new(),
    };
    let held: BTreeSet<Id> = find!(
        fact: Id,
        pattern!(facts, [{ block @ archive_schema::block::holds: ?fact }])
    )
    .collect();
    let mut values = Vec::new();
    for fact in held {
        for text in find!(
            text: TextHandle,
            pattern!(facts, [{ fact @ archive_schema::content_fact::payload: ?text }])
        ) {
            values.push(read_text(reader, text)?);
        }
        for blob in find!(
            blob: RawHandle,
            pattern!(facts, [{ fact @ archive_schema::content_fact::blob: ?blob }])
        ) {
            values.push(format!("[resident {}]", hex::encode_upper(blob.raw)));
        }
        for pointer in find!(
            pointer: TextHandle,
            pattern!(facts, [{ fact @ archive_schema::content_fact::asset_pointer: ?pointer }])
        ) {
            values.push(format!("[external {}]", read_text(reader, pointer)?));
        }
    }
    Ok(snippet(&values.join(" "), 120) + &note)
}

fn render_projection_summary(
    facts: &FactArchive,
    reader: &PileSnapshot,
    projection: Id,
    reading: Reading<'_>,
) -> Result<String> {
    let timestamp = find!(
        value: (i128, i128),
        pattern!(facts, [{
            projection @ archive_schema::source_projection::source_timestamp: ?value
        }])
    )
    .min()
    .or_else(|| {
        find!(
            value: (i128, i128),
            pattern!(facts, [
                { projection @ archive_schema::source_projection::projects_to: _?block },
                { _?block @ archive_schema::block::timestamp: ?value },
            ])
        )
        .min()
    });
    let blocks: BTreeSet<_> = find!(
        block: Id,
        pattern!(facts, [{
            projection @ archive_schema::source_projection::projects_to: ?block
        }])
    )
    .collect();
    let snippets = blocks
        .into_iter()
        .map(|block| block_snippet(facts, reader, block, reading))
        .collect::<Result<Vec<_>>>()?;
    Ok(format!(
        "{} {} {} {}",
        short_id(projection),
        format_interval(timestamp),
        projection_actor(facts, reader, projection)?,
        snippets.join(" / "),
    ))
}

/// The texts a harness records, as a user message of its own, right after
/// a safety classifier stopped a model's response, each with the provider
/// whose model it stopped. Both wordings sessions hold are Claude Code's, so
/// both are stops of Anthropic models. A node holding exactly one of them is
/// a stop. A message quoting one inside longer text holds another text, and
/// is no stop.
const CLASSIFIER_STOPS: [(&str, &str); 2] = [
    ("anthropic", "Your response above was stopped by a safety classifier \u{2014} this is not a tool or API error. The rest of it was withheld, and tool calls in it that had not finished did not run. Do not produce that content again, even reworded."),
    ("anthropic", "Your response above was stopped by a safety classifier \u{2014} this is not a tool or API error. The rest of it was withheld, and tool calls in it that had not finished did not run. Do not produce that content again, even reworded. Exception: a tool call whose result reads \"Interrupted\" was already running when the response was stopped; it may have partially or fully completed."),
];

/// Who a read is for, as far as a recorded classifier stop goes. `force`
/// prints everything. Otherwise a stop withholds what it followed from a
/// reader of the stopped provider and from one that names none, and prints
/// it, with a note, for a reader declaring another of [`PROVIDERS`]; any
/// other declaration, a typo or a blank one, is refused like none. The
/// provider is the caller's own declaration, advisory and unauthenticated:
/// no recorded stop of a provider is no evidence that its models take the
/// content.
#[derive(Clone, Copy, Debug, Default)]
pub struct Reading<'a> {
    pub force: bool,
    pub provider: Option<&'a str>,
}

/// The providers a reader may declare.
pub const PROVIDERS: [&str; 3] = ["anthropic", "google", "openai"];

/// What a read does with a node a recorded classifier stop followed.
enum Guard {
    Clear,
    /// Prints the content after this line.
    Note(String),
    /// Prints this line in the content's place.
    Withhold(String),
}

fn guard(
    facts: &FactArchive,
    reader: &PileSnapshot,
    node: Id,
    reading: Reading<'_>,
) -> Result<Guard> {
    if reading.force {
        return Ok(Guard::Clear);
    }
    let Some((provider, stopped)) = classifier_stop(facts, reader, node)? else {
        return Ok(Guard::Clear);
    };
    let known = |declared: &str| PROVIDERS.iter().any(|p| declared.eq_ignore_ascii_case(p));
    Ok(match reading.provider {
        Some(declared) if known(declared) && !declared.eq_ignore_ascii_case(provider) => {
            Guard::Note(format!(
                "note {node:X}: {stopped}; printed for a reader declaring {declared}"
            ))
        }
        Some(declared) if !known(declared) => Guard::Withhold(format!(
            "withheld {node:X}: {stopped}; the reader's provider {declared:?} is none of {}, \
             so it is read as undeclared; use --force to print it",
            PROVIDERS.join(", ")
        )),
        _ => Guard::Withhold(format!(
            "withheld {node:X}: {stopped}; use --force to print it"
        )),
    })
}

/// Why a read withholds `node`, if a recorded classifier stop followed it:
/// a stop reached from it forward through nodes that bring no new input,
/// which are the stopped response, the results of its tool calls, and the
/// notices around the stop. So the input a stopped model was answering is
/// withheld, and the whole turn with it; the next input ends the search.
/// Reading such content back into a model of that provider tends to stop
/// the reader too, which ends its turn with no visible cause.
///
/// Decided from the facts at every read and never stored: nothing about the
/// content is judged, only what happened right after it. The first stop
/// reached answers; while every recorded wording is one provider's, that is
/// the stop that matters, and stops of several providers would need the
/// walk to go on to one of the reader's. The model named is
/// the stopped response's, where the session recorded one.
fn classifier_stop(
    facts: &FactArchive,
    reader: &PileSnapshot,
    node: Id,
) -> Result<Option<(&'static str, String)>> {
    let mut came_from = BTreeMap::from([(node, node)]);
    let mut pending = vec![node];
    while let Some(cursor) = pending.pop() {
        for next in find!(
            next: Id,
            pattern!(facts, [{ ?next @ archive_schema::block::previous: cursor }])
        ) {
            if let Some((provider, _)) = CLASSIFIER_STOPS.iter().find(|(_, stop)| {
                exists!(pattern!(facts, [
                    { next @ archive_schema::block::holds: _?fact },
                    { _?fact @ archive_schema::content_fact::payload: *stop },
                ]))
            }) {
                let mut models = BTreeSet::new();
                let mut step = cursor;
                loop {
                    // A tool result names no model; the call it answers
                    // does, and that call opened this turn's walk behind it.
                    for model in find!(
                        model: TextHandle,
                        pattern!(facts, [{
                            _?receipt @ archive_schema::source_projection::projects_to: step,
                            archive_schema::source_projection::raw_model: ?model
                        }])
                    )
                    .chain(find!(
                        model: TextHandle,
                        pattern!(facts, [
                            { step @ archive_schema::block::responds_to: _?call },
                            { _?receipt @ archive_schema::source_projection::projects_to: _?call,
                              archive_schema::source_projection::raw_model: ?model },
                        ])
                    )) {
                        models.insert(read_text(reader, model)?);
                    }
                    if step == node {
                        break;
                    }
                    step = came_from[&step];
                }
                models.remove("<synthetic>");
                let turn = if models.is_empty() {
                    "an Anthropic model's turn".to_owned()
                } else {
                    format!(
                        "a {} turn",
                        models.into_iter().collect::<Vec<_>>().join("/")
                    )
                };
                let at = find!(
                    value: (i128, i128),
                    pattern!(facts, [{ next @ archive_schema::block::timestamp: ?value }])
                )
                .min();
                return Ok(Some((
                    provider,
                    format!(
                        "a safety classifier stopped {turn} right after this content at {} \
                         (stop {next:X})",
                        format_interval(at)
                    ),
                )));
            }
            if !brings_input(facts, next) && !came_from.contains_key(&next) {
                came_from.insert(next, cursor);
                pending.push(next);
            }
        }
    }
    Ok(None)
}

/// Whether `node` brings a stopped turn new input, which ends it: input that
/// is no event. A tool's result, every part of it, answers a call the turn
/// made, so the turn goes on through it.
fn brings_input(facts: &FactArchive, node: Id) -> bool {
    !exists!(pattern!(facts, [{
        node @ archive_schema::block::responds_to: _?call
    }])) && find!(
        modality: Id,
        pattern!(facts, [
            { node @ archive_schema::block::holds: _?fact },
            { _?fact @ archive_schema::content_fact::direction:
                archive_schema::content_fact::direction::IN,
              archive_schema::content_fact::modality: ?modality },
        ])
    )
    .any(|modality| {
        modality != archive_schema::content_fact::modality::EVENT
            && modality != archive_schema::content_fact::modality::TOOL_RESULT
    })
}

/// Every node a recorded classifier stop followed: the nodes
/// [`classifier_stop`] finds one at a time, found backwards from each stop,
/// for a reader that shows many nodes at once. A stop's predecessors are
/// stopped, and so are theirs while the node between brings no input.
/// Withholds from every reader; no provider is declared here.
pub(crate) fn classifier_stopped(facts: &FactArchive) -> BTreeSet<Id> {
    let mut stopped = BTreeSet::new();
    for (_, stop) in CLASSIFIER_STOPS {
        let mut pending: Vec<Id> = find!(
            node: Id,
            pattern!(facts, [
                { ?node @ archive_schema::block::holds: _?fact },
                { _?fact @ archive_schema::content_fact::payload: stop },
            ])
        )
        .collect();
        while let Some(cursor) = pending.pop() {
            for before in find!(
                before: Id,
                pattern!(facts, [{ cursor @ archive_schema::block::previous: ?before }])
            ) {
                if stopped.insert(before) && !brings_input(facts, before) {
                    pending.push(before);
                }
            }
        }
    }
    stopped
}

/// The facts a node holds (a set: one, or several at the same moment) and
/// the call node it answers.
fn render_parts(
    out: &mut String,
    facts: &FactArchive,
    reader: &PileSnapshot,
    block: Id,
    include_all: bool,
) -> Result<()> {
    for target in find!(
        target: Id,
        pattern!(facts, [{ block @ archive_schema::block::responds_to: ?target }])
    ) {
        writeln!(out, "responds_to: {target:X}")?;
    }
    let held: BTreeSet<_> = find!(
        (fact: Id, modality: Id, direction: Id),
        pattern!(facts, [
            { block @ archive_schema::block::holds: ?fact },
            { ?fact @ archive_schema::content_fact::modality: ?modality,
                archive_schema::content_fact::direction: ?direction },
        ])
    )
    .collect();
    for (fact, modality, direction) in held {
        if !include_all && modality != archive_schema::content_fact::modality::TEXT {
            continue;
        }
        writeln!(
            out,
            "fact: {} {} id={fact:X}",
            entity_label(facts, reader, modality, "modality")?,
            entity_label(facts, reader, direction, "direction")?,
        )?;
        for text in find!(
            text: TextHandle,
            pattern!(facts, [{ fact @ archive_schema::content_fact::payload: ?text }])
        ) {
            writeln!(out, "  text:")?;
            for line in read_text(reader, text)?.lines() {
                writeln!(out, "    {line}")?;
            }
        }
        for blob in find!(
            blob: RawHandle,
            pattern!(facts, [{ fact @ archive_schema::content_fact::blob: ?blob }])
        ) {
            writeln!(out, "  resident_blob: {}", hex::encode_upper(blob.raw))?;
        }
        for pointer in find!(
            pointer: TextHandle,
            pattern!(facts, [{ fact @ archive_schema::content_fact::asset_pointer: ?pointer }])
        ) {
            writeln!(out, "  external_pointer: {}", read_text(reader, pointer)?)?;
        }
        for (label, attribute) in [
            ("media_type", &*archive_schema::content_fact::media_type),
            (
                "asset_namespace",
                &*archive_schema::content_fact::asset_namespace,
            ),
        ] {
            for value in find!(value: Id, pattern!(facts, [{ fact @ attribute: ?value }])) {
                writeln!(out, "  {label}: {value:X}")?;
            }
        }
        for size in find!(
            size: u128,
            pattern!(facts, [{ fact @ archive_schema::content_fact::asset_size: ?size }])
        ) {
            writeln!(out, "  size: {size}")?;
        }
        for resolution in find!(
            resolution: RawHandle,
            pattern!(facts, [{ fact @ archive_schema::content_fact::resolved_to: ?resolution }])
        ) {
            writeln!(out, "  resolution: {}", hex::encode_upper(resolution.raw))?;
        }
        for sanitized in find!(
            sanitized: RawHandle,
            pattern!(facts, [{ fact @ archive_schema::content_fact::sanitized_to: ?sanitized }])
        ) {
            writeln!(
                out,
                "  sanitized_resolution: {}",
                hex::encode_upper(sanitized.raw)
            )?;
        }
        let resolutions = find!(
            resolution: RawHandle,
            pattern!(facts, [{ fact @ archive_schema::content_fact::resolved_to: ?resolution }])
        )
        .count();
        if resolutions > 1 {
            if let Some(preferred) = crate::blockdag::preferred_resolution(facts, fact, |handle| {
                reader.get::<anybytes::Bytes, _>(handle).ok()
            }) {
                writeln!(
                    out,
                    "  preferred_resolution: {}",
                    hex::encode_upper(preferred.raw)
                )?;
            }
        }
        for document in find!(
            document: TextHandle,
            pattern!(facts, [{ fact @ archive_schema::content_fact::page_of: ?document }])
        ) {
            writeln!(out, "  page_of: {}", read_text(reader, document)?)?;
        }
        for page in find!(
            page: u128,
            pattern!(facts, [{ fact @ archive_schema::content_fact::page: ?page }])
        ) {
            writeln!(out, "  page: {page}")?;
        }
    }
    Ok(())
}

/// A node's parts, or the line saying why they are withheld, as `reading`
/// decides.
fn render_or_withhold(
    out: &mut String,
    facts: &FactArchive,
    reader: &PileSnapshot,
    block: Id,
    include_all: bool,
    reading: Reading<'_>,
) -> Result<()> {
    match guard(facts, reader, block, reading)? {
        Guard::Withhold(line) => return Ok(writeln!(out, "{line}")?),
        Guard::Note(line) => writeln!(out, "{line}")?,
        Guard::Clear => {}
    }
    render_parts(out, facts, reader, block, include_all)
}

fn render_projection(
    facts: &FactArchive,
    reader: &PileSnapshot,
    projection: Id,
    reading: Reading<'_>,
) -> Result<String> {
    let mut out = String::new();
    writeln!(out, "projection: {projection:X}")?;
    if exists!(pattern!(facts, [{
        projection @ metadata::tag: archive_schema::source_projection::COMPACTION_SUMMARY
    }])) {
        writeln!(out, "source_summary: compaction")?;
    }
    for (label, attribute) in [
        (
            "source_namespace",
            &*archive_schema::source_projection::source_namespace,
        ),
        (
            "semantic_predecessor_support",
            &*archive_schema::source_projection::semantic_predecessor_support,
        ),
        ("author", &*archive_schema::source_projection::author),
        (
            "experiencer",
            &*archive_schema::source_projection::experiencer,
        ),
    ] {
        for value in find!(value: Id, pattern!(facts, [{ projection @ attribute: ?value }])) {
            writeln!(out, "{label}: {value:X}")?;
        }
    }
    for (label, attribute) in [
        (
            "source_locator",
            &*archive_schema::source_projection::source_locator,
        ),
        (
            "raw_author",
            &*archive_schema::source_projection::raw_author,
        ),
        ("raw_role", &*archive_schema::source_projection::raw_role),
        ("raw_model", &*archive_schema::source_projection::raw_model),
        (
            "raw_outcome",
            &*archive_schema::source_projection::raw_outcome,
        ),
    ] {
        for value in find!(
            value: TextHandle,
            pattern!(facts, [{ projection @ attribute: ?value }])
        ) {
            writeln!(out, "{label}: {}", read_text(reader, value)?)?;
        }
    }
    for model in find!(
        model: Id,
        pattern!(facts, [{ projection @ archive_schema::source_projection::generated_by: ?model }])
    ) {
        let mut names = Vec::new();
        for name in find!(name: TextHandle, pattern!(facts, [{ model @ metadata::name: ?name }])) {
            names.push(read_text(reader, name)?);
        }
        writeln!(out, "generated_by: {model:X} {}", names.join(", "))?;
    }
    for raw in find!(
        raw: RawHandle,
        pattern!(facts, [{ projection @ archive_schema::source_projection::raw_record: ?raw }])
    ) {
        writeln!(out, "raw_record: {}", hex::encode_upper(raw.raw))?;
    }
    for resolution in find!(
        resolution: RawHandle,
        pattern!(facts, [{ projection @ archive_schema::source_projection::resolution: ?resolution }])
    ) {
        writeln!(
            out,
            "selected_resolution: {}",
            hex::encode_upper(resolution.raw)
        )?;
    }
    for timestamp in find!(
        timestamp: (i128, i128),
        pattern!(facts, [{
            projection @ archive_schema::source_projection::source_timestamp: ?timestamp
        }])
    ) {
        writeln!(
            out,
            "source_timestamp: {}",
            format_interval(Some(timestamp))
        )?;
    }
    let blocks: BTreeSet<_> = find!(
        block: Id,
        pattern!(facts, [{ projection @ archive_schema::source_projection::projects_to: ?block }])
    )
    .collect();
    for block in blocks {
        writeln!(out, "block: {block:X}")?;
        for timestamp in find!(
            timestamp: (i128, i128),
            pattern!(facts, [{ block @ archive_schema::block::timestamp: ?timestamp }])
        ) {
            writeln!(out, "block_timestamp: {}", format_interval(Some(timestamp)))?;
        }
        for previous in find!(
            previous: Id,
            pattern!(facts, [{ block @ archive_schema::block::previous: ?previous }])
        ) {
            writeln!(out, "block_previous: {previous:X}")?;
        }
        render_or_withhold(&mut out, facts, reader, block, true, reading)?;
    }
    Ok(out)
}

fn normalize_prefix(prefix: &str) -> Result<String> {
    let prefix = prefix.trim();
    if prefix.is_empty() || prefix.len() > 32 || !prefix.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("Archive projection prefix must contain 1..=32 hexadecimal digits");
    }
    Ok(prefix.to_ascii_uppercase())
}

/// The inclusive id range a hexadecimal prefix names: the prefix padded
/// with `0` digits, and with `F` digits. A digit is a nibble, so an odd
/// count needs no case of its own. The low end of an all-zero prefix is
/// nil, which no id is, and which is still a valid range bound.
fn prefix_range(prefix: &str) -> (RawId, RawId) {
    let pad = |filled: String| {
        u128::from_str_radix(&filled, 16)
            .expect("a normalized prefix is hexadecimal")
            .to_be_bytes()
    };
    (pad(format!("{prefix:0<32}")), pad(format!("{prefix:F<32}")))
}

/// What a prefix given to `show` or `thread` names: a source projection (a
/// receipt), or a node, which is the id a search hit leads with.
#[derive(Debug, PartialEq)]
enum Named {
    Projection(Id),
    Block(Id),
}

/// Resolve a `show` or `thread` prefix against projections first, then
/// nodes. One matching projection is taken without looking at any node:
/// what it names already reaches its nodes. Only a prefix no projection
/// matches is resolved against `blocks`. A prefix matching more than one id
/// of the kind it is resolved against is refused with the count; it is
/// never narrowed to one.
///
/// `projections` and `blocks` are handed the prefix as an inclusive id
/// range ([`prefix_range`]) and yield the ids of their kind inside it, so
/// a lookup costs the ids near the prefix, never every node: enumerating
/// and comparing every node took 126 s on the live archive, and a stdio
/// MCP server dispatches sequentially, so every call queued behind such a
/// `show` waited for it too. A whole id (32 hexadecimal digits) can match
/// at most itself and is handed to `exact`.
fn resolve_archive_prefix<P: IntoIterator<Item = Id>, B: IntoIterator<Item = Id>>(
    exact: impl FnOnce(Id) -> Option<Named>,
    projections: impl FnOnce(RawId, RawId) -> P,
    blocks: impl FnOnce(RawId, RawId) -> B,
    prefix: &str,
) -> Result<Named> {
    let prefix = normalize_prefix(prefix)?;
    if prefix.len() == 32 {
        return Id::from_hex(&prefix)
            .and_then(exact)
            .ok_or_else(|| anyhow!("no Archive source projection or block matches {prefix}"));
    }
    let (min, max) = prefix_range(&prefix);
    let projections: BTreeSet<Id> = projections(min, max).into_iter().collect();
    match projections.len() {
        0 => {}
        1 => return Ok(Named::Projection(*projections.first().expect("one match"))),
        many => {
            bail!("Archive prefix {prefix} is ambiguous: it matches {many} source projection(s)")
        }
    }
    let blocks: BTreeSet<Id> = blocks(min, max).into_iter().collect();
    match blocks.len() {
        0 => bail!("no Archive source projection or block matches {prefix}"),
        1 => Ok(Named::Block(*blocks.first().expect("one match"))),
        many => bail!("Archive prefix {prefix} is ambiguous: it matches {many} block(s)"),
    }
}

fn run_list(
    storage: ArchiveStorage<'_>,
    limit: usize,
    reading: Reading<'_>,
    out: &mut Out<'_>,
) -> Result<()> {
    let observed = storage.load()?;
    let facts = storage.read_facts(&observed, out)?;
    let (projections, truncated) = newest_projections(&facts, limit);
    let shown = projections.len();
    for projection in projections {
        out.line(format!(
            "{}",
            render_projection_summary(&facts, observed.snapshot(), projection, reading)?
        ))?;
    }
    if truncated {
        out.line(format!(
            "(showing newest {shown} archive projection(s); more exist — pass a larger limit or limit=0 for all)"
        ))?;
    }
    Ok(())
}

/// Every text `entity` has under `attribute`, in handle order.
fn texts(
    facts: &FactArchive,
    reader: &PileSnapshot,
    entity: Id,
    attribute: &triblespace::core::attribute::Attribute<Handle<UTF8String>>,
) -> Result<Vec<String>> {
    let handles: BTreeSet<TextHandle> = find!(
        text: TextHandle,
        pattern!(facts, [{ entity @ attribute: ?text }])
    )
    .collect();
    handles
        .into_iter()
        .map(|text| read_text(reader, text))
        .collect()
}

/// The library file a whole id names. A prefix names none: files are listed
/// by their whole id, and a prefix of one may also be a node's.
fn library_file(facts: &FactArchive, id: &str) -> Option<Id> {
    Id::from_hex(id.trim()).filter(|id| {
        exists!(pattern!(facts, [{
            id @ metadata::tag: &archive_schema::library_file::KIND
        }]))
    })
}

/// When a library recorded the file: the earliest time it states.
fn library_file_time(facts: &FactArchive, file: Id) -> Option<(i128, i128)> {
    find!(
        time: (i128, i128),
        pattern!(facts, [{ file @ archive_schema::source_projection::source_timestamp: ?time }])
    )
    .min()
}

fn library_media_types(
    facts: &FactArchive,
    reader: &PileSnapshot,
    file: Id,
) -> Result<Vec<String>> {
    let media_types: BTreeSet<Id> = find!(
        media_type: Id,
        pattern!(facts, [{ file @ archive_schema::content_fact::media_type: ?media_type }])
    )
    .collect();
    media_types
        .into_iter()
        .map(|media_type| entity_label(facts, reader, media_type, "media-type"))
        .collect()
}

fn run_list_library(storage: ArchiveStorage<'_>, limit: usize, out: &mut Out<'_>) -> Result<()> {
    let observed = storage.load()?;
    let facts = storage.read_facts(&observed, out)?;
    let reader = observed.snapshot();
    let held: BTreeSet<Id> = find!(
        file: Id,
        pattern!(&facts, [{ ?file @ metadata::tag: &archive_schema::library_file::KIND }])
    )
    .collect();
    let mut files = Vec::new();
    for file in held {
        let conversation = texts(
            &facts,
            reader,
            file,
            &archive_schema::source_projection::source_locator,
        )?;
        files.push((conversation, library_file_time(&facts, file), file));
    }
    files.sort();
    let total = files.len();
    let take_count = if limit == 0 {
        total
    } else {
        limit.min(total)
    };
    for (conversation, time, file) in files.into_iter().take(take_count) {
        out.line(format!(
            "{file:X} {} {} {} {}",
            match conversation.is_empty() {
                true => "<no conversation>".to_owned(),
                false => conversation.join(" / "),
            },
            format_interval(time),
            library_media_types(&facts, reader, file)?.join(" / "),
            texts(&facts, reader, file, &metadata::name)?.join(" / "),
        ))?;
    }
    if take_count < total {
        out.line(format!(
            "(showing {take_count} of {total} library files; pass a larger limit or limit=0 for all)"
        ))?;
    }
    Ok(())
}

/// What a source's library states of one file, and the blob that is it.
fn render_library_file(facts: &FactArchive, reader: &PileSnapshot, file: Id) -> Result<String> {
    let mut out = String::new();
    writeln!(out, "library_file: {file:X}")?;
    for namespace in find!(
        namespace: Id,
        pattern!(facts, [{ file @ archive_schema::source_projection::source_namespace: ?namespace }])
    ) {
        writeln!(out, "source_namespace: {namespace:X}")?;
    }
    for (label, attribute) in [
        ("name", &*metadata::name),
        (
            "source_locator",
            &*archive_schema::source_projection::source_locator,
        ),
        (
            "origin_message",
            &*archive_schema::library_file::origin_message,
        ),
        ("generation", &*archive_schema::library_file::generation),
        (
            "asset_pointer",
            &*archive_schema::content_fact::asset_pointer,
        ),
    ] {
        for text in texts(facts, reader, file, attribute)? {
            writeln!(out, "{label}: {text}")?;
        }
    }
    for time in find!(
        time: (i128, i128),
        pattern!(facts, [{ file @ archive_schema::source_projection::source_timestamp: ?time }])
    ) {
        writeln!(out, "source_timestamp: {}", format_interval(Some(time)))?;
    }
    for media_type in library_media_types(facts, reader, file)? {
        writeln!(out, "media_type: {media_type}")?;
    }
    for bytes in find!(
        bytes: RawHandle,
        pattern!(facts, [{ file @ archive_schema::content_fact::blob: ?bytes }])
    ) {
        writeln!(out, "bytes: blake3:{}", hex::encode_upper(bytes.raw))?;
        let nodes: BTreeSet<Id> = find!(
            node: Id,
            pattern!(facts, [
                { ?node @ archive_schema::block::holds: _?fact },
                { _?fact @ archive_schema::content_fact::resolved_to: bytes },
            ])
        )
        .chain(find!(
            node: Id,
            pattern!(facts, [
                { ?node @ archive_schema::block::holds: _?fact },
                { _?fact @ archive_schema::content_fact::blob: bytes },
            ])
        ))
        .collect();
        for node in nodes {
            writeln!(out, "held_by_node: {node:X}")?;
        }
    }
    Ok(out)
}

/// A source projection's time: its earliest source timestamp, falling back
/// to the earliest timestamp of a block it projects to.
fn projection_time(facts: &FactArchive, projection: Id) -> Option<i128> {
    find!(
        timestamp: (i128, i128),
        pattern!(facts, [{
            projection @ archive_schema::source_projection::source_timestamp: ?timestamp
        }])
    )
    .map(|(lower, _)| lower)
    .min()
    .or_else(|| {
        find!(
            timestamp: (i128, i128),
            pattern!(facts, [
                { projection @ archive_schema::source_projection::projects_to: _?block },
                { _?block @ archive_schema::block::timestamp: ?timestamp },
            ])
        )
        .map(|(lower, _)| lower)
        .min()
    })
}

/// The `limit` newest source projections (`limit == 0` means unlimited):
/// descending by time, then by id, untimed ones last, together with whether
/// at least one further projection exists past `limit`.
///
/// Times are read newest first from the receipt and block timestamp
/// attributes, bounding admitted output at `limit + 1` (a time tie still
/// builds its full candidate set). When timed projections exceed `limit`,
/// untimed projections are skipped; when timed projections equal `limit`,
/// untimed projections are probed only until the first match without sorting.
fn newest_projections(facts: &FactArchive, limit: usize) -> (Vec<Id>, bool) {
    let target = if limit == 0 {
        usize::MAX
    } else {
        limit.saturating_add(1)
    };
    let mut receipts = facts
        .iter_attribute_value_entities_rev(
            &archive_schema::source_projection::source_timestamp.id(),
        )
        .peekable();
    let mut blocks = facts
        .iter_attribute_value_entities_rev(&archive_schema::block::timestamp.id())
        .peekable();
    let is_projection = |projection: Id| {
        exists!(pattern!(facts, [{
            projection @ metadata::tag: &archive_schema::source_projection::KIND
        }]))
    };
    let mut listed = Vec::new();
    while listed.len() < target {
        let Some(raw) = [receipts.peek(), blocks.peek()]
            .into_iter()
            .flatten()
            .map(|(value, _)| *value)
            .max()
        else {
            break;
        };
        let Some(lower) = archive_collection::interval_lower(&raw) else {
            // An undecodable interval names no time, as in a typed query.
            for stream in [&mut receipts, &mut blocks] {
                if stream.peek().is_some_and(|(value, _)| *value == raw) {
                    stream.next();
                }
            }
            continue;
        };
        let at =
            |value: &(RawInline, Id)| archive_collection::interval_lower(&value.0) == Some(lower);
        let mut candidates = BTreeSet::new();
        while let Some((_, projection)) = receipts.next_if(at) {
            candidates.insert(projection);
        }
        while let Some((_, block)) = blocks.next_if(at) {
            candidates.extend(find!(
                projection: Id,
                pattern!(facts, [{
                    ?projection @ archive_schema::source_projection::projects_to: block
                }])
            ));
        }
        listed.extend(
            candidates
                .into_iter()
                .rev()
                .filter(|projection| {
                    is_projection(*projection) && projection_time(facts, *projection) == Some(lower)
                })
                .take(target - listed.len()),
        );
    }
    let mut truncated = limit > 0 && listed.len() > limit;
    if limit > 0 && listed.len() == limit {
        truncated = find!(
            projection: Id,
            pattern!(facts, [{
                ?projection @ metadata::tag: &archive_schema::source_projection::KIND
            }])
        )
        .any(|projection| projection_time(facts, projection).is_none());
    } else if listed.len() < target {
        let mut untimed: Vec<Id> = find!(
            projection: Id,
            pattern!(facts, [{
                ?projection @ metadata::tag: &archive_schema::source_projection::KIND
            }])
        )
        .filter(|projection| projection_time(facts, *projection).is_none())
        .collect();
        untimed.sort_unstable_by(|left, right| right.cmp(left));
        untimed.dedup();
        listed.extend(untimed.into_iter().take(target - listed.len()));
        truncated = limit > 0 && listed.len() > limit;
    }
    if truncated {
        listed.truncate(limit);
    }
    (listed, truncated)
}

/// [`resolve_archive_prefix`] over the archive's projections and nodes.
fn resolve_in(facts: &FactArchive, prefix: &str) -> Result<Named> {
    resolve_archive_prefix(
        |id| {
            if exists!(pattern!(facts, [{
                id @ metadata::tag: &archive_schema::source_projection::KIND
            }])) {
                Some(Named::Projection(id))
            } else if exists!(pattern!(facts, [{ id @ archive_schema::block::holds: _?fact }])) {
                Some(Named::Block(id))
            } else {
                None
            }
        },
        |min, max| {
            find!(
                projection: Id,
                and!(
                    pattern!(facts, [{
                        ?projection @ metadata::tag: &archive_schema::source_projection::KIND
                    }]),
                    facts.domain_in_range(projection, GenId::encode(min), GenId::encode(max)),
                )
            )
        },
        // Nodes as search finds them: whatever holds a content fact.
        |min, max| {
            find!(
                block: Id,
                and!(
                    pattern!(facts, [{ ?block @ archive_schema::block::holds: _?fact }]),
                    facts.domain_in_range(block, GenId::encode(min), GenId::encode(max)),
                )
            )
        },
        prefix,
    )
}

fn run_show(
    storage: ArchiveStorage<'_>,
    prefix: &str,
    reading: Reading<'_>,
    out: &mut Out<'_>,
) -> Result<()> {
    let observed = storage.load()?;
    let facts = storage.read_facts(&observed, out)?;
    if let Some(file) = library_file(&facts, prefix) {
        return out.text(render_library_file(&facts, observed.snapshot(), file)?);
    }
    out.text(match resolve_in(&facts, prefix)? {
        Named::Projection(projection) => {
            render_projection(&facts, observed.snapshot(), projection, reading)?
        }
        // The node as `thread` prints it: its parts once, and a line for
        // every receipt that projects to it, so no receipt is picked.
        Named::Block(block) => render_block(&facts, observed.snapshot(), block, true, reading)?,
    })?;
    Ok(())
}

/// The canonical ancestor DAG of the nodes `prefix` names, roots first. A
/// projection names the nodes it projects to; a node names itself, so a
/// node's thread is its own ancestry and needs no receipt picked among the
/// several that may project to it.
fn load_thread(facts: &FactArchive, prefix: &str, limit: usize) -> Result<Vec<Id>> {
    if limit == 0 {
        bail!("thread limit must be at least 1");
    }
    let mut pending = thread_starts(facts, prefix)?;
    let mut parents = BTreeMap::<Id, BTreeSet<Id>>::new();
    while let Some(block) = pending.pop_first() {
        if parents.contains_key(&block) {
            continue;
        }
        if parents.len() == limit {
            bail!("thread ancestry exceeds {limit} canonical blocks; increase --limit so no fork is hidden");
        }
        let previous: BTreeSet<_> = find!(
            previous: Id,
            pattern!(facts, [{ block @ archive_schema::block::previous: ?previous }])
        )
        .collect();
        pending.extend(previous.iter().copied());
        parents.insert(block, previous);
    }
    reading_order(&parents)
}

/// The nodes a thread starts from: those a projection projects to, or the
/// node itself.
fn thread_starts(facts: &FactArchive, prefix: &str) -> Result<BTreeSet<Id>> {
    Ok(match resolve_in(facts, prefix)? {
        Named::Projection(leaf) => find!(
            block: Id,
            pattern!(facts, [{ leaf @ archive_schema::source_projection::projects_to: ?block }])
        )
        .collect(),
        Named::Block(block) => BTreeSet::from([block]),
    })
}

/// Roots first: every node after all of its parents that are in `parents`,
/// ties by id. A parent outside the map (beyond a tail) is not waited for.
fn reading_order(parents: &BTreeMap<Id, BTreeSet<Id>>) -> Result<Vec<Id>> {
    let mut indegree: BTreeMap<Id, usize> = parents
        .iter()
        .map(|(block, previous)| {
            let present = previous
                .iter()
                .filter(|parent| parents.contains_key(*parent))
                .count();
            (*block, present)
        })
        .collect();
    let mut children = BTreeMap::<Id, BTreeSet<Id>>::new();
    for (block, previous) in parents {
        for parent in previous
            .iter()
            .filter(|parent| parents.contains_key(*parent))
        {
            children.entry(*parent).or_default().insert(*block);
        }
    }
    let mut ready: BTreeSet<Id> = indegree
        .iter()
        .filter_map(|(block, count)| (*count == 0).then_some(*block))
        .collect();
    let mut ordered = Vec::with_capacity(parents.len());
    while let Some(block) = ready.pop_first() {
        ordered.push(block);
        for child in children.get(&block).into_iter().flatten() {
            let count = indegree
                .get_mut(child)
                .expect("every child has an indegree");
            *count -= 1;
            if *count == 0 {
                ready.insert(*child);
            }
        }
    }
    if ordered.len() != parents.len() {
        bail!("Archive thread contains a block cycle");
    }
    Ok(ordered)
}

/// The newest nodes of a thread, as `thread --tail` shows them.
#[derive(Debug)]
struct Tail {
    /// Reading order, roots first.
    blocks: Vec<Id>,
    /// Ancestors known to exist: those taken, and those reached but left out.
    at_least: usize,
    /// Whether the tail is the whole ancestry.
    complete: bool,
}

/// The `tail` nodes of a thread the fewest steps back from its start.
///
/// The walk is breadth-first along `previous`, one step at a time, ids in
/// order within a step, and it stops once `tail` nodes are taken: it reads
/// the parents of at most `tail` nodes, never the whole ancestry. On a
/// single chain that is exactly the full thread's last `tail` nodes. Across
/// a fork it is a definition: an old node reached in few steps along a short
/// branch is taken before newer nodes many steps back along a long one. The
/// last `tail` nodes of the full reading order could not be known without
/// walking every ancestor, since a node reads only after all of its
/// descendants in the thread.
fn thread_tail(facts: &FactArchive, starts: BTreeSet<Id>, tail: usize) -> Result<Tail> {
    if tail == 0 {
        bail!("thread tail must be at least 1");
    }
    let mut parents = BTreeMap::<Id, BTreeSet<Id>>::new();
    let mut step = starts.clone();
    'walk: while !step.is_empty() {
        let mut next = BTreeSet::new();
        for block in step {
            if parents.contains_key(&block) {
                continue;
            }
            if parents.len() == tail {
                break 'walk;
            }
            let previous: BTreeSet<_> = find!(
                previous: Id,
                pattern!(facts, [{ block @ archive_schema::block::previous: ?previous }])
            )
            .collect();
            next.extend(previous.iter().copied());
            parents.insert(block, previous);
        }
        step = next;
    }
    // Nodes reached but not taken: parents of taken nodes, and starts.
    let left_out: BTreeSet<Id> = parents
        .values()
        .flatten()
        .chain(starts.iter())
        .filter(|block| !parents.contains_key(*block))
        .copied()
        .collect();
    Ok(Tail {
        blocks: reading_order(&parents)?,
        at_least: parents.len() + left_out.len(),
        complete: left_out.is_empty(),
    })
}

fn render_block(
    facts: &FactArchive,
    reader: &PileSnapshot,
    block: Id,
    include_all_parts: bool,
    reading: Reading<'_>,
) -> Result<String> {
    let mut out = String::new();
    writeln!(out, "block: {block:X}")?;
    let timestamp = find!(
        value: (i128, i128),
        pattern!(facts, [{ block @ archive_schema::block::timestamp: ?value }])
    )
    .min()
    .or_else(|| {
        find!(
            value: (i128, i128),
            pattern!(facts, [{
                _?receipt @ archive_schema::source_projection::projects_to: block,
                archive_schema::source_projection::source_timestamp: ?value
            }])
        )
        .min()
    })
    .or_else(|| {
        conversation::occurrence_times(facts, block)
            .into_iter()
            .min()
    });
    writeln!(out, "timestamp: {}", format_interval(timestamp))?;
    for previous in find!(
        previous: Id,
        pattern!(facts, [{ block @ archive_schema::block::previous: ?previous }])
    ) {
        writeln!(out, "previous: {previous:X}")?;
    }
    // The act or perception this node belongs to: the derived run of one
    // direction around it.
    let turn = crate::blockdag::turn_of(facts, block);
    if let (Some(first), Some(last)) = (turn.first(), turn.last()) {
        writeln!(out, "turn: {first:X}..{last:X} ({} node(s))", turn.len())?;
    }
    // A receipt names its conversation only on a leaf, so the locator is
    // optional here.
    let receipts: BTreeSet<_> = find!(
        receipt: Id,
        pattern!(facts, [{ ?receipt @ archive_schema::source_projection::projects_to: block }])
    )
    .collect();
    for receipt in receipts {
        let locators: BTreeSet<TextHandle> = find!(
            locator: TextHandle,
            pattern!(facts, [{
                receipt @ archive_schema::source_projection::source_locator: ?locator
            }])
        )
        .collect();
        let mut names = Vec::with_capacity(locators.len());
        for locator in locators {
            names.push(read_text(reader, locator)?);
        }
        writeln!(
            out,
            "receipt: {receipt:X} {} {}",
            names.join(" "),
            projection_actor(facts, reader, receipt)?,
        )?;
    }
    render_or_withhold(&mut out, facts, reader, block, include_all_parts, reading)?;
    Ok(out)
}

fn run_thread(
    storage: ArchiveStorage<'_>,
    prefix: &str,
    limit: usize,
    tail: Option<usize>,
    reading: Reading<'_>,
    out: &mut Out<'_>,
) -> Result<()> {
    let observed = storage.load()?;
    let facts = storage.read_facts(&observed, out)?;
    // A `session/<id>` or `thread/<id>` names that conversation's newest
    // held leaf, and `zooid/<name>` where that zooid's history ends, said in
    // one line before the thread.
    let leaf;
    let prefix = match conversation::Locator::parse(prefix) {
        Some(locator) => {
            let (node, line) = conversation::conversation_leaf(&facts, &locator)?;
            out.line(line)?;
            leaf = format!("{node:X}");
            leaf.as_str()
        }
        None => prefix,
    };
    let blocks = match tail {
        None => load_thread(&facts, prefix, limit)?,
        Some(tail) => {
            let tail = thread_tail(&facts, thread_starts(&facts, prefix)?, tail)?;
            out.line(if tail.complete {
                format!("thread: all {} ancestor block(s)", tail.blocks.len())
            } else {
                format!(
                    "thread: the last {} of at least {} ancestor block(s); older ancestors exist",
                    tail.blocks.len(),
                    tail.at_least
                )
            })?;
            out.line("---")?;
            tail.blocks
        }
    };
    for (index, block) in blocks.into_iter().enumerate() {
        if index != 0 {
            out.line(format!("---"))?;
        }
        out.text(format!(
            "{}",
            render_block(&facts, observed.snapshot(), block, true, reading)?
        ))?;
    }
    Ok(())
}

fn run_search(
    storage: ArchiveStorage<'_>,
    text: &str,
    limit: usize,
    reading: Reading<'_>,
    out: &mut Out<'_>,
) -> Result<()> {
    let (observed, index, lag) = archive_collection::search_views_with_storage(storage.storage)?;
    if !lag.is_current() {
        out.note(format!(
            "searching what is present; facts: {}; index: {} source commit(s) not yet \
             indexed (search publishes up to {} MiB of successful source input per \
             Succinct, Rank9 and BM25 pass, allowing one initial oversized success each; \
             `archive index` maintains the rest)",
            lag.facts,
            lag.index,
            archive_collection::SEARCH_BUILD_BUDGET >> 20,
        ))?;
    }
    let facts = storage.read_search_facts(&observed, out)?;
    let query = index.query().context("prepare Archive BM25 query")?;
    // The documents are texts. Walk them best first and join each to the
    // nodes holding it; a node holding several hits is shown once, at its
    // best text's score.
    let mut shown = BTreeSet::new();
    let hits = query
        .query_multi(&hash_tokens(&text))
        .context("score Archive BM25 query")?
        .into_iter()
        .flat_map(|(payload, score)| {
            find!(
                block: Id,
                pattern!(&facts, [
                    { ?block @ archive_schema::block::holds: _?fact },
                    { _?fact @ archive_schema::content_fact::payload: payload },
                ])
            )
            .collect::<BTreeSet<_>>()
            .into_iter()
            .map(move |block| (block, score))
        })
        .filter(|(block, _)| shown.insert(*block));
    let mut emitted = 0usize;
    let mut truncated = false;
    for (block, score) in hits {
        if limit > 0 && emitted >= limit {
            truncated = true;
            break;
        }
        let receipts: BTreeSet<_> = find!(
            receipt: Id,
            pattern!(&facts, [{
                ?receipt @ archive_schema::source_projection::projects_to: block
            }])
        )
        .collect();
        // The hit is a node; its act or perception is the derived run of one
        // direction around it along its thread.
        let turn = crate::blockdag::turn_of(&facts, block);
        let turn = match (turn.first(), turn.last()) {
            (Some(first), Some(last)) if turn.len() > 1 => format!(
                " turn {}..{} ({} node(s))",
                short_id(*first),
                short_id(*last),
                turn.len()
            ),
            _ => String::new(),
        };
        // `show` and `thread` take the node's id or a receipt's.
        let mut receipt_ids: Vec<String> =
            receipts.iter().take(3).map(|id| short_id(*id)).collect();
        if receipts.len() > 3 {
            receipt_ids.push(format!("+{}", receipts.len() - 3));
        }
        if receipt_ids.is_empty() {
            receipt_ids.push("-".to_owned());
        }
        // The whole node id, so `show` and `thread` look it up directly.
        out.line(format!(
            "{score:.4} {block:X} receipt {}{turn} {}",
            receipt_ids.join(","),
            block_snippet(&facts, observed.snapshot(), block, reading)?,
        ))?;
        emitted += 1;
    }
    if truncated {
        out.line(format!(
            "(showing top {emitted} matching archive node(s); more exist — pass a larger limit or limit=0 for all)"
        ))?;
    }
    Ok(())
}

fn run_index(storage: ArchiveStorage<'_>, out: &mut Out<'_>) -> Result<()> {
    let facts = archive_collection::ensure_succinct_index_with_storage(storage.storage)?;
    let bm25 = archive_collection::ensure_bm25_index_with_storage(storage.storage)?;
    if facts.unread > 0 {
        out.note(format!(
            "{} foundation(s) of Archive could not be loaded here; the index covers the rest",
            facts.unread
        ))?;
    }
    out.line(format!(
        "Archive: {} distinct source element(s); accelerated-Succinct lag: {}",
        facts.source_elements, facts.lag,
    ))?;
    // The lag counts every admitted source commit, its payload here or not,
    // so it is reported beside the resident count rather than taken from it.
    out.line(format!(
        "Archive BM25: {} distinct source element(s) here, {} source commit(s) not yet derived, \
         {} resident cover segment(s)",
        bm25.source_elements, bm25.lagging, bm25.cover_segments,
    ))?;
    Ok(())
}

pub fn parse_tai_timestamp(value: &str) -> Result<Epoch> {
    let (date, time) = value
        .split_once('T')
        .ok_or_else(|| anyhow!("invalid timestamp (expected YYYY-MM-DDTHH:MM:SS): {value}"))?;
    let date = date.split('-').collect::<Vec<_>>();
    let time = time.split(':').collect::<Vec<_>>();
    if date.len() != 3 || time.len() != 3 {
        bail!("invalid timestamp (expected YYYY-MM-DDTHH:MM:SS): {value}");
    }
    Epoch::maybe_from_gregorian_tai(
        date[0].parse().context("year")?,
        date[1].parse().context("month")?,
        date[2].parse().context("day")?,
        time[0].parse().context("hour")?,
        time[1].parse().context("minute")?,
        time[2].parse().context("second")?,
        0,
    )
    .context("invalid Gregorian TAI timestamp")
}

fn cursor_state(position: Option<Epoch>, anchor: Option<Id>) -> CursorState {
    CursorState {
        position: position.map(|epoch| (epoch, epoch).try_to_inline().unwrap()),
        anchor,
        grain: None,
    }
}

fn plan_cursor_update(
    facts: &FactArchive,
    stream: &str,
    persona: &str,
    position: Option<Epoch>,
    anchor: Option<Id>,
) -> Result<Option<Fragment>> {
    let state = cursor_state(position, anchor);
    let predecessors = match comb_model::resolution(facts, stream, persona)? {
        None => BTreeSet::new(),
        // A forked cursor has no settled state to continue from, but a new
        // state superseding every head is exactly how the fork is merged.
        Some(CursorResolution::Unique(ref row)) if row.state == state => return Ok(None),
        Some(ref resolution) => resolution.head_ids().into_iter().collect(),
    };
    let (fragment, _) = comb_model::cursor_fragment(CursorDraft {
        stream: stream.to_owned(),
        persona: persona.to_owned(),
        position: state.position,
        anchor: state.anchor,
        grain: None,
        predecessors,
        observed_at: BTreeSet::new(),
    })?;
    Ok(Some(fragment))
}

fn active_archive_cursor(
    facts: &FactArchive,
    stream: &str,
    persona: &str,
) -> Result<ArchiveTimelineCursor> {
    let resolution = comb_model::resolution(facts, stream, persona)?.ok_or_else(|| {
        anyhow!("no active replay for persona {persona}: use `archive replay start <from>`")
    })?;
    let state = resolution.settled_state()?;
    let position = state.position.ok_or_else(|| {
        anyhow!("no active replay for persona {persona}: use `archive replay start <from>`")
    })?;
    let (lower, upper): (i128, i128) = position
        .try_from_inline()
        .map_err(|error| anyhow!("decode archive replay cursor: {error:?}"))?;
    if lower != upper {
        bail!("archive replay cursor is not a point interval");
    }
    Ok(state.anchor.map_or(
        ArchiveTimelineCursor::AfterTime(lower),
        ArchiveTimelineCursor::AfterBlock,
    ))
}

fn publish_cursor_update(storage: ArchiveStorage<'_>, fragment: Fragment) -> Result<()> {
    storage.storage.with_authored(|writer, runtime| {
        let node = writer.key().id();
        let collection = storage.storage.open_collection_write_as(
            writer.store(),
            DEFAULT_COMB_SCOPE_ID,
            &node,
            runtime,
        )?;
        writer
            .commit(collection, fragment)
            .context("publish archive replay cursor")?;
        runtime
            .block_on(writer.ensure_downstream_report(collection))
            .context("Archive replay cursor was committed, but ensuring its derived views failed")
            .map(drop)
    })
}

const REPLAY_STREAM: &str = "archive-replay";

/// The first `limit` blocks of a lazy timeline, and whether more follow.
/// It reads one block past the batch and no further.
fn split_replay_batch(
    timeline: impl IntoIterator<Item = Result<ArchiveTimelineBlock>>,
    limit: usize,
) -> Result<(Vec<ArchiveTimelineBlock>, bool)> {
    let mut selected = Vec::new();
    for item in timeline {
        let item = item?;
        if selected.len() == limit {
            return Ok((selected, true));
        }
        selected.push(item);
    }
    Ok((selected, false))
}

fn run_replay(
    storage: ArchiveStorage<'_>,
    limit: usize,
    with_tools: bool,
    reading: Reading<'_>,
    persona: &str,
    out: &mut Out<'_>,
) -> Result<()> {
    if limit == 0 {
        bail!("replay limit must be at least 1");
    }
    validate_persona(persona)?;
    let replay = storage.load_replay()?;
    let cursor = active_archive_cursor(&replay.comb_facts, REPLAY_STREAM, persona)?;
    let facts = replay.archive.complete_facts()?.clone();
    let timeline = archive_collection::timeline(&facts, cursor)?.filter(|item| {
        with_tools
            || item.as_ref().map_or(true, |item| {
                exists!(pattern!(&facts, [
                    { item.block @ archive_schema::block::holds: _?fact },
                    { _?fact @ archive_schema::content_fact::modality:
                        &archive_schema::content_fact::modality::TEXT },
                ]))
            })
    });
    let (selected, more) = split_replay_batch(timeline, limit)?;
    if selected.is_empty() {
        out.line(format!(
            "replay complete: nothing after the cursor. The past is read."
        ))?;
        return Ok(());
    }

    for block in &selected {
        out.text(format!(
            "{}",
            render_block(
                &facts,
                replay.archive.snapshot(),
                block.block,
                with_tools,
                reading,
            )?
        ))?;
        out.line(format!("---"))?;
    }
    let last = selected.last().expect("selected is nonempty");
    let last_epoch =
        Epoch::from_tai_duration(hifitime::Duration::from_total_nanoseconds(last.position));
    let fragment = plan_cursor_update(
        &replay.comb_facts,
        REPLAY_STREAM,
        persona,
        Some(last_epoch),
        Some(last.block),
    )?
    .ok_or_else(|| anyhow!("replay emitted blocks without advancing its cursor"))?;
    publish_cursor_update(storage, fragment)?;
    out.line(format!(
        "batch: {} block(s); cursor -> {}; {}",
        selected.len(),
        last_epoch,
        if more {
            "more remain"
        } else {
            "nothing remains"
        },
    ))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::cli::{Cli, CliImportSource, Command};
    use super::*;
    use crate::storage::initialize_signer;
    use clap::{CommandFactory, Parser};
    use std::fs;

    const FORCED: Reading<'static> = Reading {
        force: true,
        provider: None,
    };

    struct Fixture {
        _directory: tempfile::TempDir,
        pile: PathBuf,
        key: PathBuf,
        storage: crate::storage::Storage,
    }

    fn fixture() -> Fixture {
        let directory = tempfile::tempdir().unwrap();
        let pile = directory.path().join("archive.pile");
        fs::File::create(&pile).unwrap();
        let key = directory.path().join("archive.key");
        initialize_signer(&pile, Some(&key)).unwrap();
        Fixture {
            _directory: directory,
            storage: crate::storage::Storage::new(pile.clone(), Some(key.clone())),
            pile,
            key,
        }
    }

    fn storage(fixture: &Fixture) -> ArchiveStorage<'_> {
        ArchiveStorage {
            storage: &fixture.storage,
            notes: None,
        }
    }

    fn run_import(storage: ArchiveStorage<'_>, path: &Path, source: CliImportSource) -> Result<()> {
        super::super::cli::import_paths(
            storage.storage.path(),
            storage.storage.key_path(),
            &[path.to_path_buf()],
            source,
            None,
            &mut Out::new(&mut |_| Ok(())),
        )
    }

    /// How many root payloads the archive stands on: one per imported
    /// source, none more for a repeated or refused import.
    fn archive_root_payloads(fixture: &Fixture) -> usize {
        archive_collection::ensure_succinct_index_with_storage(&fixture.storage)
            .unwrap()
            .source_elements
    }

    /// The resident maintainer's pass over the Archive: carries its source
    /// into the stored fact pair, as `maintain-all` does on the hosts.
    fn maintainer_pass(fixture: &Fixture) {
        fixture
            .storage
            .with_store(|store, signer, runtime| {
                let source = crate::collection_names::open_configured(
                    store,
                    archive_schema::DEFAULT_SCOPE_ID,
                    signer.verifying_key(),
                )?;
                runtime
                    .block_on(crate::storage::maintain_downstream(store, source, signer))
                    .map(drop)
            })
            .unwrap();
    }

    /// Reads do no upkeep. The importer attaches its own unit, so a read
    /// sees it at once; a commit that arrived with no upkeep, as one synced
    /// from another host does, is the read's named lag, and no read writes a
    /// byte. After the maintainer's pass the read reaches it.
    #[test]
    fn archive_reads_write_nothing_name_their_lag_and_recover_after_upkeep() {
        let fixture = fixture();
        let archive = Archive::with_storage(fixture.storage.clone());
        archive
            .import(
                ImportSource::ChatGpt,
                "conversations.json",
                br#"[{"id":"stored-read","mapping":{"node":{"id":"node","parent":null,"message":{"id":"message","author":{"role":"user"},"content":{"content_type":"text","parts":["indexed by its importer"]}}}}}]"#.to_vec().into(),
                &BTreeMap::new(),
            )
            .unwrap();
        let observed = storage(&fixture).load().unwrap();
        assert_eq!(observed.unread().len(), 0, "the importer attached its unit");
        assert!(!projection_ids(&observed.facts().clone()).is_empty());
        drop(observed);

        let marker = triblespace::core::id::ufoid();
        fixture
            .storage
            .with_pile(|pile, signer| {
                let source = crate::collection_names::open_configured(
                    pile,
                    archive_schema::DEFAULT_SCOPE_ID,
                    signer.verifying_key(),
                )?;
                pile.commit(
                    source,
                    signer,
                    triblespace::prelude::entity! { &marker @ metadata::tag: &marker },
                )?;
                Ok(())
            })
            .unwrap();
        let tagged = |facts: &FactArchive| {
            find!(id: Id, pattern!(facts, [{ ?id @ metadata::tag: &marker }])).count()
        };
        let bytes = || fs::metadata(&fixture.pile).unwrap().len();
        let before = bytes();
        let observed = storage(&fixture).load().unwrap();
        assert_eq!(
            observed.unread().len(),
            1,
            "the unattached commit is the lag"
        );
        let mut printed = Vec::new();
        let facts = storage(&fixture)
            .read_facts(
                &observed,
                &mut Out::new(&mut |part| {
                    printed.push(format!("{part:?}"));
                    Ok(())
                }),
            )
            .unwrap();
        assert_eq!(tagged(&facts), 0);
        assert!(
            printed
                .iter()
                .any(|part| part.contains("could not be loaded")),
            "{printed:?}"
        );
        drop((facts, observed));
        run_list(
            storage(&fixture),
            10,
            Reading::default(),
            &mut Out::new(&mut |_| Ok(())),
        )
        .unwrap();
        assert_eq!(storage(&fixture).load().unwrap().unread().len(), 1);
        assert_eq!(bytes(), before, "a read wrote to the pile");

        maintainer_pass(&fixture);
        let observed = storage(&fixture).load().unwrap();
        assert_eq!(observed.unread().len(), 0);
        assert_eq!(tagged(&observed.facts().clone()), 1);
    }

    fn projection_ids(facts: &FactArchive) -> Vec<Id> {
        find!(
            projection: Id,
            pattern!(facts, [{
                ?projection @ metadata::tag: &archive_schema::source_projection::KIND
            }])
        )
        .collect()
    }

    #[test]
    fn cli_surface_has_no_branch_or_sidecar_controls() {
        let commands: BTreeSet<_> = Cli::command()
            .get_subcommands()
            .map(|command| command.get_name().to_owned())
            .collect();
        assert_eq!(
            commands,
            [
                "import",
                "index",
                "ingest-sessions",
                "list",
                "replay",
                "search",
                "show",
                "thread",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect()
        );
        assert!(Cli::try_parse_from([
            "archive",
            "--pile",
            "archive.pile",
            "--branch",
            "archive",
            "list"
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "archive",
            "--pile",
            "archive.pile",
            "--branch-id",
            "11111111111111111111111111111111",
            "show",
            "1111"
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "archive",
            "--pile",
            "archive.pile",
            "index",
            "--prepare-in-flight",
            "4"
        ])
        .is_err());
        let default_source = Cli::try_parse_from([
            "archive",
            "--pile",
            "archive.pile",
            "import",
            "rollout.jsonl",
        ])
        .unwrap();
        assert!(matches!(
            default_source.command,
            Some(Command::Import {
                source: CliImportSource::ClaudeCode,
                ..
            })
        ));
        for (spelling, expected) in [
            ("agy", CliImportSource::Agy),
            ("chatgpt", CliImportSource::ChatGpt),
            ("claude-code", CliImportSource::ClaudeCode),
            ("claude-web", CliImportSource::ClaudeWeb),
            ("codex", CliImportSource::Codex),
            ("codex-cloud", CliImportSource::CodexCloud),
            ("copilot", CliImportSource::Copilot),
            ("gemini", CliImportSource::Gemini),
        ] {
            let parsed = Cli::try_parse_from([
                "archive",
                "--pile",
                "archive.pile",
                "import",
                "source",
                "--source",
                spelling,
            ])
            .unwrap();
            assert!(matches!(
                parsed.command,
                Some(Command::Import { source, .. }) if source == expected
            ));
        }
    }

    #[test]
    fn finished_after_parses_a_human_duration_and_defaults_to_holding_back() {
        let parsed = Cli::try_parse_from([
            "archive",
            "--pile",
            "archive.pile",
            "import",
            "session.jsonl",
            "--finished-after",
            "1h",
        ])
        .unwrap();
        assert!(matches!(
            parsed.command,
            Some(Command::Import { finished_after: Some(age), .. })
                if age == std::time::Duration::from_secs(3600)
        ));
        let parsed = Cli::try_parse_from([
            "archive",
            "--pile",
            "archive.pile",
            "import",
            "session.jsonl",
        ])
        .unwrap();
        assert!(matches!(
            parsed.command,
            Some(Command::Import {
                finished_after: None,
                ..
            })
        ));
        assert!(Cli::try_parse_from([
            "archive",
            "--pile",
            "archive.pile",
            "import",
            "session.jsonl",
            "--finished-after",
            "soon",
        ])
        .is_err());
    }

    #[test]
    fn native_import_borrows_shared_owner_without_closing_or_reopening_it() {
        let fixture = fixture();
        let owner =
            crate::storage::Storage::shared(fixture.pile.clone(), Some(fixture.key.clone()));
        let archive = Archive::with_storage(owner.clone());
        let first: Bytes = br#"[{"id":"shared-chatgpt","mapping":{"node":{"id":"node","parent":null,"message":{"id":"message","author":{"role":"user"},"content":{"content_type":"text","parts":["first"]}}}}}]"#
            .to_vec().into();
        let receipt = archive
            .import(
                ImportSource::ChatGpt,
                "conversations.json",
                first.clone(),
                &BTreeMap::new(),
            )
            .unwrap();
        assert_eq!(receipt.publication.pieces, 1);
        let before = archive.storage().load().unwrap();
        assert_eq!(
            before.support().len(),
            3,
            "the vocabulary and the unit's annotation and identity COMMITs"
        );

        // A later operation cannot reopen this pathname, but it can borrow the
        // retained owner. Its explicit key remains at the configured location.
        let renamed = fixture._directory.path().join("still-open.pile");
        fs::rename(&fixture.pile, &renamed).unwrap();
        let retry = archive
            .clone()
            .import(
                ImportSource::ChatGpt,
                "conversations.json",
                first,
                &BTreeMap::new(),
            )
            .unwrap();
        assert_eq!(retry.publication, receipt.publication);
        assert!(archive
            .import(
                ImportSource::ChatGpt,
                "invalid.json",
                b"not JSON".to_vec().into(),
                &BTreeMap::new(),
            )
            .is_err());
        assert_eq!(archive.storage().load().unwrap().support().len(), 3);

        let second = archive.import(
            ImportSource::ClaudeWeb,
            "claude.json",
            br#"[{"uuid":"shared-claude","chat_messages":[{"uuid":"message","sender":"human","text":"second"}]}]"#.to_vec().into(),
            &BTreeMap::new(),
        ).unwrap();
        assert_eq!(
            second.publication.commits.len(),
            3,
            "a new writer's vocabulary and the unit's two"
        );
        assert_eq!(archive.storage().load().unwrap().support().len(), 5);
        assert_eq!(
            before.support().len(),
            3,
            "the earlier observation stays frozen"
        );
        assert!(!fixture.pile.exists());
        owner.close().unwrap();
        assert!(renamed.exists());
    }

    #[test]
    fn new_source_importers_each_add_one_root_payload() {
        let fixture = fixture();

        let chatgpt = fixture._directory.path().join("conversations.json");
        fs::write(
            &chatgpt,
            r#"[{"id":"chatgpt-cli","mapping":{"node":{"id":"node","parent":null,"message":{"id":"message","author":{"role":"user"},"content":{"content_type":"text","parts":["chatgpt"]}}}}}]"#,
        )
        .unwrap();
        run_import(storage(&fixture), &chatgpt, CliImportSource::ChatGpt).unwrap();
        assert_eq!(archive_root_payloads(&fixture), 3);

        let claude_web = fixture._directory.path().join("claude-web.json");
        fs::write(
            &claude_web,
            r#"[{"uuid":"claude-cli","chat_messages":[{"uuid":"message","sender":"human","text":"claude"}]}]"#,
        )
        .unwrap();
        run_import(storage(&fixture), &claude_web, CliImportSource::ClaudeWeb).unwrap();
        assert_eq!(archive_root_payloads(&fixture), 5);

        let copilot = fixture._directory.path().join("copilot.json");
        fs::write(
            &copilot,
            r#"{"sessionId":"copilot-cli","requests":[{"requestId":"request","message":{"text":"copilot"},"response":[{"value":"answer"}]}]}"#,
        )
        .unwrap();
        run_import(storage(&fixture), &copilot, CliImportSource::Copilot).unwrap();
        assert_eq!(archive_root_payloads(&fixture), 7);

        let agy = fixture._directory.path().join("transcript_full.jsonl");
        fs::write(
            &agy,
            concat!(
                r#"{"source":"USER_INPUT","content":"agy","step_index":1}"#,
                "\n",
            ),
        )
        .unwrap();
        run_import(storage(&fixture), &agy, CliImportSource::Agy).unwrap();
        assert_eq!(archive_root_payloads(&fixture), 9);

        let gemini = fixture._directory.path().join("My Activity.html");
        fs::write(
            &gemini,
            concat!(
                "<html><body><div class=\"outer-cell mdl-cell mdl-cell--12-col mdl-shadow--2dp\"><div>",
                "<div class=\"header-cell\"><p>Gemini Apps<br></p></div>",
                "<div class=\"content-cell mdl-cell mdl-cell--6-col mdl-typography--body-1\">",
                "Prompted&nbsp;gemini<br>18 Sept 2025, 12:02:52 CET<br><p>answer</p>",
                "</div><div class=\"content-cell mdl-cell mdl-cell--6-col mdl-typography--body-1 mdl-typography--text-right\"></div>",
                "</div></div></body></html>",
            ),
        )
        .unwrap();
        run_import(storage(&fixture), &gemini, CliImportSource::Gemini).unwrap();
        assert_eq!(archive_root_payloads(&fixture), 11);

        assert_eq!(
            projection_ids(&storage(&fixture).load().unwrap().facts().clone()).len(),
            7,
            "one receipt per message; envelopes store nothing"
        );
    }

    #[test]
    fn compaction_reimport_enriches_existing_receipts_without_replacing_nodes() {
        let fixture = fixture();
        let source = fixture._directory.path().join("summary.jsonl");
        let body = |flag: &str| {
            format!(
                r#"{{"type":"user","sessionId":"s","uuid":"u","isCompactSummary":{flag},"message":{{"role":"user","content":"work so far"}}}}"#
            )
        };
        fs::write(&source, body("false")).unwrap();
        run_import(storage(&fixture), &source, CliImportSource::ClaudeCode).unwrap();
        archive_root_payloads(&fixture);
        let before = storage(&fixture).load().unwrap();
        let before_facts = before.facts().clone();
        let receipts = projection_ids(&before_facts);
        assert_eq!(receipts.len(), 1);
        let receipt = receipts[0];
        let block = find!(block: Id, pattern!(&before_facts, [{
            receipt @ archive_schema::source_projection::projects_to: ?block
        }]))
        .next()
        .unwrap();
        assert!(!render_projection(
            &before_facts,
            before.snapshot(),
            receipt,
            Reading::default()
        )
        .unwrap()
        .contains("source_summary: compaction"));
        drop(before_facts);
        drop(before);

        fs::write(&source, body("true")).unwrap();
        run_import(storage(&fixture), &source, CliImportSource::ClaudeCode).unwrap();
        let enriched_payloads = archive_root_payloads(&fixture);
        let observed = storage(&fixture).load().unwrap();
        let facts = observed.facts().clone();
        assert_eq!(projection_ids(&facts), receipts);
        assert!(exists!(pattern!(&facts, [{
            receipt @ archive_schema::source_projection::projects_to: block,
                metadata::tag: archive_schema::source_projection::COMPACTION_SUMMARY
        }])));
        drop(facts);
        drop(observed);
        let shown = printed(|out| {
            run_show(
                storage(&fixture),
                &format!("{receipt:X}"),
                Reading::default(),
                out,
            )
        })
        .unwrap();
        assert!(shown.contains("source_summary: compaction"));
        assert!(shown.contains("raw_role: user"));
        let shown = printed(|out| {
            run_show(
                storage(&fixture),
                &format!("{block:X}"),
                Reading::default(),
                out,
            )
        })
        .unwrap();
        assert!(shown.contains("[source compaction summary]"));
        let thread = printed(|out| {
            run_thread(
                storage(&fixture),
                &format!("{block:X}"),
                10,
                None,
                Reading::default(),
                out,
            )
        })
        .unwrap();
        assert!(thread.contains("[source compaction summary]"));
        run_import(storage(&fixture), &source, CliImportSource::ClaudeCode).unwrap();
        assert_eq!(
            archive_root_payloads(&fixture),
            enriched_payloads,
            "replaying the enriched source is still idempotent"
        );
    }

    #[test]
    fn cli_import_publishes_one_signed_visibility_edge() {
        let fixture = fixture();
        let source = fixture._directory.path().join("claude-code");
        fs::create_dir(&source).unwrap();
        fs::write(
            source.join("parent.jsonl"),
            r#"{"type":"user","sessionId":"atomic","uuid":"root","timestamp":"2026-03-01T15:34:01Z","message":{"role":"user","content":"parent"}}"#,
        )
        .unwrap();
        fs::write(
            source.join("child.jsonl"),
            r#"{"type":"assistant","sessionId":"atomic","uuid":"child","parentUuid":"root","timestamp":"2026-03-01T15:34:02Z","message":{"role":"assistant","content":"child"}}"#,
        )
        .unwrap();

        run_import(storage(&fixture), &source, CliImportSource::ClaudeCode).unwrap();
        assert_eq!(archive_root_payloads(&fixture), 3);
        let archive = storage(&fixture).load().unwrap();
        assert_eq!(projection_ids(&archive.facts().clone()).len(), 2);
        drop(archive);
        let after_first = fs::metadata(&fixture.pile).unwrap().len();

        run_import(storage(&fixture), &source, CliImportSource::ClaudeCode).unwrap();
        assert_eq!(archive_root_payloads(&fixture), 3);
        assert_eq!(fs::metadata(&fixture.pile).unwrap().len(), after_first);
    }

    #[test]
    fn codex_import_uses_receipt_time_and_replays_one_semantic_block_once() {
        let fixture = fixture();
        let first = fixture._directory.path().join("first-rollout.jsonl");
        let second = fixture._directory.path().join("second-rollout.jsonl");
        fs::write(
            &first,
            concat!(
                r#"{"timestamp":"2026-08-16T08:00:00Z","type":"session_meta","payload":{"id":"first-session","session_id":"first-session"}}"#,
                "\n",
                r#"{"timestamp":"2026-08-16T08:01:00Z","type":"event_msg","payload":{"type":"user_message","message":"same semantic message"}}"#,
                "\n",
            ),
        )
        .unwrap();
        fs::write(
            &second,
            concat!(
                r#"{"timestamp":"2026-08-16T08:00:00Z","type":"session_meta","payload":{"id":"second-session","session_id":"second-session"}}"#,
                "\n",
                r#"{"timestamp":"2026-08-16T08:02:00Z","type":"event_msg","payload":{"type":"user_message","message":"same semantic message"}}"#,
                "\n",
            ),
        )
        .unwrap();

        run_import(storage(&fixture), &first, CliImportSource::Codex).unwrap();
        run_import(storage(&fixture), &second, CliImportSource::Codex).unwrap();

        let archive = storage(&fixture).load().unwrap();
        let facts = archive.facts().clone();
        let ids = projection_ids(&facts);
        // A Codex receipt is keyed by its block, so both occurrences annotate
        // one receipt: two locators and two timestamps.
        assert_eq!(ids.len(), 1);
        assert_eq!(
            find!(
                timestamp: (i128, i128),
                pattern!(&facts, [{
                    _?projection @ archive_schema::source_projection::source_timestamp: ?timestamp
                }])
            )
            .count(),
            2
        );
        let blocks: BTreeSet<_> = find!(
            block: Id,
            pattern!(&facts, [{
                _?projection @ archive_schema::source_projection::projects_to: ?block
            }])
        )
        .collect();
        assert_eq!(blocks.len(), 1);
        let block = *blocks.first().unwrap();
        assert!(!exists!(pattern!(&facts, [{
            block @ archive_schema::block::timestamp: _?timestamp
        }])));
        for projection in ids {
            assert!(!render_projection_summary(
                &facts,
                archive.snapshot(),
                projection,
                Reading::default()
            )
            .unwrap()
            .contains("<untimed>"));
        }
        let earliest_receipt_key = find!(
            timestamp: (i128, i128),
            pattern!(&facts, [{
                _?projection @ archive_schema::source_projection::source_timestamp: ?timestamp
            }])
        )
        .map(|(lower, _)| lower)
        .min()
        .unwrap();
        assert!(
            !render_block(&facts, archive.snapshot(), block, false, Reading::default())
                .unwrap()
                .contains("<untimed>")
        );
        let timeline =
            archive_collection::timeline_after(&facts, ArchiveTimelineCursor::AfterTime(i128::MIN))
                .unwrap();
        assert_eq!(timeline.len(), 1);
        assert_eq!(timeline[0].position, earliest_receipt_key);
    }

    #[test]
    fn failed_cli_import_leaves_no_signed_archive_root() {
        let fixture = fixture();
        let source = fixture._directory.path().join("conflict");
        fs::create_dir(&source).unwrap();
        fs::write(
            source.join("origin.jsonl"),
            r#"{"type":"user","sessionId":"shared","uuid":"message","message":{"role":"user","content":"origin"}}"#,
        )
        .unwrap();
        fs::write(
            source.join("fork.jsonl"),
            r#"{"type":"user","sessionId":"shared","uuid":"message","message":{"role":"user","content":"different"}}"#,
        )
        .unwrap();

        let error =
            run_import(storage(&fixture), &source, CliImportSource::ClaudeCode).unwrap_err();
        assert!(format!("{error:#}").contains("conflicting semantic payloads"));
        assert_eq!(archive_root_payloads(&fixture), 0);
    }

    /// The bytes one reported import appended to the pile.
    fn appended(outcome: &str) -> u64 {
        outcome
            .strip_suffix(" bytes appended to the pile")
            .and_then(|head| head.rsplit(", ").next())
            .and_then(|bytes| bytes.parse().ok())
            .unwrap_or_else(|| panic!("no appended bytes in {outcome:?}"))
    }

    fn appended_all(outcomes: &[String]) -> Vec<bool> {
        outcomes
            .iter()
            .map(|outcome| appended(outcome) > 0)
            .collect()
    }

    /// One synthetic two-record Claude Code session in its own file.
    fn claude_code_session(directory: &Path, name: &str) -> PathBuf {
        let path = directory.join(format!("{name}.jsonl"));
        let question = serde_json::json!({
            "type": "user", "sessionId": name, "uuid": format!("{name}-question"),
            "timestamp": "2026-03-01T15:34:01Z",
            "message": {"role": "user", "content": format!("question {name}")},
        });
        let answer = serde_json::json!({
            "type": "assistant", "sessionId": name, "uuid": format!("{name}-answer"),
            "parentUuid": format!("{name}-question"), "timestamp": "2026-03-01T15:34:02Z",
            "message": {"role": "assistant", "content": format!("answer {name}")},
        });
        fs::write(&path, format!("{question}\n{answer}\n")).unwrap();
        path
    }

    /// One `archive import` command over PATHS, with each path's reported
    /// publication outcome in order. The command opens the pile once,
    /// however many PATHS it has and wherever it stops.
    fn import_outcomes(fixture: &Fixture, paths: &[PathBuf]) -> (Result<()>, Vec<String>) {
        let opens = || archive_collection::OPENS.with(std::cell::Cell::get);
        let opened_before = opens();
        let mut outcomes = Vec::new();
        let result = super::super::cli::import_paths(
            &fixture.pile,
            Some(&fixture.key),
            paths,
            CliImportSource::ClaudeCode,
            None,
            &mut Out::new(&mut |part| {
                if let crate::out::Part::Text { text } = part {
                    if let Some(outcome) = text.strip_prefix("Archive collection: ") {
                        outcomes.push(outcome.trim_end().to_owned());
                    }
                }
                Ok(())
            }),
        );
        assert_eq!(
            opens() - opened_before,
            1,
            "one command over {} paths opens the pile once",
            paths.len()
        );
        (result, outcomes)
    }

    #[test]
    fn multi_path_import_reports_each_path_and_republishes_nothing() {
        let fixture = fixture();
        let directory = fixture._directory.path();
        let sessions: Vec<PathBuf> = ["alpha", "beta", "gamma"]
            .into_iter()
            .map(|name| claude_code_session(directory, name))
            .collect();

        let (result, outcomes) = import_outcomes(&fixture, &sessions);
        result.unwrap();
        assert_eq!(appended_all(&outcomes), [true; 3]);
        assert!(outcomes[0].starts_with("1 piece(s) in 3 COMMIT(s), "));
        assert!(outcomes[1].starts_with("1 piece(s) in 2 COMMIT(s), "));
        assert_eq!(
            archive_root_payloads(&fixture),
            7,
            "two COMMITs per path and the vocabulary's"
        );
        let archive = storage(&fixture).load().unwrap();
        assert_eq!(projection_ids(&archive.facts().clone()).len(), 6);
        drop(archive);
        let after_first = fs::metadata(&fixture.pile).unwrap().len();

        let (result, outcomes) = import_outcomes(&fixture, &sessions);
        result.unwrap();
        assert_eq!(appended_all(&outcomes), [false; 3]);
        assert_eq!(archive_root_payloads(&fixture), 7);
        assert_eq!(fs::metadata(&fixture.pile).unwrap().len(), after_first);

        // A path repeated within one command appends nothing the second time.
        let delta = claude_code_session(directory, "delta");
        let (result, outcomes) =
            import_outcomes(&fixture, &[sessions[0].clone(), delta.clone(), delta]);
        result.unwrap();
        assert_eq!(appended_all(&outcomes), [false, true, false]);
        assert_eq!(archive_root_payloads(&fixture), 9);
    }

    /// One `archive import --source chatgpt` over PATH, with its outcome.
    fn chatgpt_outcome(fixture: &Fixture, path: &Path) -> String {
        let mut outcomes = Vec::new();
        super::super::cli::import_paths(
            &fixture.pile,
            Some(&fixture.key),
            &[path.to_path_buf()],
            CliImportSource::ChatGpt,
            None,
            &mut Out::new(&mut |part| {
                if let crate::out::Part::Text { text } = part {
                    if let Some(outcome) = text.strip_prefix("Archive collection: ") {
                        outcomes.push(outcome.trim_end().to_owned());
                    }
                }
                Ok(())
            }),
        )
        .unwrap();
        outcomes.pop().unwrap()
    }

    #[test]
    fn a_chatgpt_re_export_under_new_ids_adds_only_its_conversation_id() {
        let fixture = fixture();
        let directory = fixture._directory.path();
        let export = |conversation: &str, user: &str, answer: &str| {
            serde_json::json!([{
                "id": conversation,
                "title": "Weather",
                "mapping": {
                    "root": {"parent": null, "message": null},
                    user: {"parent": "root", "message": {"id": user,
                        "author": {"role": "user"}, "create_time": 1772382841.5,
                        "content": {"content_type": "text", "parts": ["weather?"]}}},
                    answer: {"parent": user, "message": {"id": answer,
                        "author": {"role": "assistant"}, "create_time": 1772382850.0,
                        "content": {"content_type": "text", "parts": ["rain"]}}},
                },
            }])
            .to_string()
        };
        let old_dir = directory.join("old");
        let new_dir = directory.join("new");
        fs::create_dir_all(&old_dir).unwrap();
        fs::create_dir_all(&new_dir).unwrap();
        let old = old_dir.join("conversations.json");
        let new = new_dir.join("conversations.json");
        fs::write(&old, export("6800-0000-8002-old", "u-old", "a-old")).unwrap();
        fs::write(&new, export("69aa-0000-83ab-new", "u-new", "a-new")).unwrap();

        assert!(appended(&chatgpt_outcome(&fixture, &old)) > 0);
        let facts = storage(&fixture).load().unwrap().facts().clone();
        let blocks_before: BTreeSet<Id> = find!(
            block: Id,
            pattern!(&facts, [{ ?block @ metadata::tag: &archive_schema::block::KIND }])
        )
        .collect();
        let tribles_before = facts.iter().count();
        drop(facts);
        let size_before = fs::metadata(&fixture.pile).unwrap().len();
        assert_eq!(appended(&chatgpt_outcome(&fixture, &old)), 0);
        assert_eq!(fs::metadata(&fixture.pile).unwrap().len(), size_before);

        // The new ids and path land on the same blocks and receipts: the
        // re-export's commit holds its conversation id and path on the leaf.
        assert!(appended(&chatgpt_outcome(&fixture, &new)) > 0);
        let facts = storage(&fixture).load().unwrap().facts().clone();
        let blocks_after: BTreeSet<Id> = find!(
            block: Id,
            pattern!(&facts, [{ ?block @ metadata::tag: &archive_schema::block::KIND }])
        )
        .collect();
        assert_eq!(blocks_before, blocks_after);
        assert_eq!(facts.iter().count(), tribles_before + 1);
    }

    #[test]
    fn multi_path_import_failure_keeps_earlier_commits_and_stops() {
        let fixture = fixture();
        let directory = fixture._directory.path();
        let first = claude_code_session(directory, "first");
        let conflict = directory.join("conflict");
        fs::create_dir(&conflict).unwrap();
        fs::write(
            conflict.join("origin.jsonl"),
            r#"{"type":"user","sessionId":"shared","uuid":"message","message":{"role":"user","content":"origin"}}"#,
        )
        .unwrap();
        fs::write(
            conflict.join("fork.jsonl"),
            r#"{"type":"user","sessionId":"shared","uuid":"message","message":{"role":"user","content":"different"}}"#,
        )
        .unwrap();
        let later = claude_code_session(directory, "later");

        let (result, outcomes) =
            import_outcomes(&fixture, &[first.clone(), conflict.clone(), later.clone()]);
        let error = format!("{:#}", result.unwrap_err());
        assert!(
            error.contains(&format!("import {}", conflict.display())),
            "{error}"
        );
        assert!(error.contains("conflicting semantic payloads"), "{error}");
        assert_eq!(
            appended_all(&outcomes),
            [true],
            "the failure stops the command"
        );
        assert_eq!(
            archive_root_payloads(&fixture),
            3,
            "the earlier COMMITs stay"
        );
        let archive = storage(&fixture).load().unwrap();
        assert_eq!(projection_ids(&archive.facts().clone()).len(), 2);
        drop(archive);

        let (result, outcomes) = import_outcomes(&fixture, &[first, later]);
        result.unwrap();
        assert_eq!(appended_all(&outcomes), [false, true]);
        assert_eq!(archive_root_payloads(&fixture), 5);
    }

    #[test]
    fn declined_archive_index_stays_partial_across_reopen_and_direct_reads_work() -> Result<()> {
        use crate::mcp::Faculty as _;
        use crate::storage::{NodeKey, Storage};
        use triblespace::core::{
            collection::{descriptor, selection},
            signing::SCHEME_ML_DSA_44,
            signing_key_file,
        };
        let f = fixture();
        fs::rename(
            &f.key,
            f.key.with_file_name(signing_key_file::switch::RETIRED_NAME),
        )?;
        signing_key_file::init_typed(&f.key, SCHEME_ML_DSA_44)?;
        Archive::with_storage(f.storage.clone()).import(
            ImportSource::ClaudeCode,
            "one.jsonl",
            Bytes::from(r#"{"type":"user","sessionId":"one","uuid":"one","timestamp":"2026-03-01T15:34:01Z","message":{"role":"user","content":"quasar needle"}}"#.to_owned()),
            &BTreeMap::new(),
        )?;
        let id = holder(&f, "quasar needle");
        let (_, _, lag) = archive_collection::search_views_within(&f.storage, 0)?;
        assert_eq!(lag.index, 2, "one of three foundations indexed");

        let select = |enabled| {
            f.storage.with_authored(|writer, runtime| {
                let NodeKey::Keyed(key) = writer.key() else {
                    unreachable!()
                };
                let node = writer.key().id();
                let source = f.storage.open_collection_read_as(
                    writer.store(),
                    archive_schema::DEFAULT_SCOPE_ID,
                    &node,
                    runtime,
                )?;
                let config = Storage::register_keyed_private_named(
                    writer.store(),
                    crate::config::COLLECTION_NAME,
                    key.public_key(),
                )?;
                let target = descriptor::attachment_handle_to_read(
                    source.handle(),
                    &crate::archive_bm25::ArchiveTextBm25Mapping,
                );
                selection::write_keyed_maintenance_selection(
                    writer.store(),
                    config,
                    key.signer(),
                    target,
                    enabled,
                )?;
                Ok(())
            })
        };
        select(false)?;
        let size = fs::metadata(&f.pile)?.len();
        let faculty = super::super::mcp::Archive::with_storage(Storage::new(
            f.pile.clone(),
            Some(f.key.clone()),
        ));
        let call = |tool: &str, args: serde_json::Value| {
            printed(|out| faculty.call(tool, Bytes::from(args.to_string()), out))
        };
        for (tool, args) in [
            ("archive_search", serde_json::json!({"text":"quasar"})),
            ("archive_index", serde_json::json!({})),
        ] {
            let err = call(tool, args).unwrap_err();
            assert!(
                format!("{err:#}").contains("unavailable on this node"),
                "{err:#}"
            );
        }
        assert!(archive_collection::ensure_search_local_with_storage(&f.storage).is_err());
        for tool in ["archive_show", "archive_thread"] {
            let view = call(tool, serde_json::json!({"id":id}))?;
            assert!(view.contains("quasar needle"), "{view}");
        }
        assert_eq!(fs::metadata(&f.pile)?.len(), size, "no index writes");
        select(true)?;
        let hits = call("archive_search", serde_json::json!({"text":"quasar"}))?;
        assert!(hits.contains("quasar needle"), "{hits}");
        Ok(())
    }

    /// The first search on a store whose BM25 index reaches nothing builds
    /// the index's images and keeps them: the store's records then name the
    /// index (a host-signed ATTACH), and the next search reads it with no
    /// residual and builds nothing.
    #[test]
    fn the_first_search_keeps_its_index_and_the_next_reads_it() {
        use triblespace::core::collection::CollectionRead;
        let fixture = fixture();
        let source = fixture._directory.path().join("one.jsonl");
        fs::write(
            &source,
            r#"{"type":"user","sessionId":"read","uuid":"one","timestamp":"2026-03-01T15:34:01Z","message":{"role":"user","content":"quasar needle"}}"#,
        )
        .unwrap();
        run_import(storage(&fixture), &source, CliImportSource::ClaudeCode).unwrap();
        let search = |text: &str| {
            let (mut printed, mut notes) = (String::new(), Vec::new());
            run_search(
                storage(&fixture),
                text,
                10,
                Reading::default(),
                &mut Out::new(&mut |part| {
                    match part {
                        crate::out::Part::Text { text } => printed.push_str(&text),
                        crate::out::Part::Note { text } => notes.push(text),
                        other => panic!("expected search text or a note, got {other:?}"),
                    }
                    Ok(())
                }),
            )
            .unwrap();
            (printed, notes)
        };
        // What the records name, and what the index's selection leaves out,
        // in a fresh observation.
        let observe = || {
            storage(&fixture)
                .storage
                .with_store(|store, signer, runtime| {
                    let source = storage(&fixture).storage.open_collection_read(
                        store,
                        archive_schema::DEFAULT_SCOPE_ID,
                        signer.verifying_key(),
                        runtime,
                    )?;
                    let target =
                        store.attach(source, crate::archive_bm25::ArchiveTextBm25Mapping)?;
                    let snapshot = store.snapshot()?;
                    let named = snapshot.collections()?.contains(&target.handle());
                    let attached = snapshot.attached(target)?;
                    Ok((named, attached.cover().len(), attached.residual().len()))
                })
                .unwrap()
        };

        let (named, cover, residual) = observe();
        assert!(!named, "no record names the index before a search");
        assert_eq!(
            (cover, residual),
            (0, 3),
            "the vocabulary and the unit's two"
        );

        // Foreground upkeep now publishes the fact pair as well: a raw-only
        // import must be usable for the hit-to-block join on this first search.
        let index_current = |notes: &[String]| {
            notes
                .iter()
                .all(|note| note.contains("; index: 0 source commit"))
        };
        let (first, notes) = search("quasar");
        assert!(
            index_current(&notes),
            "the first search indexed it all: {notes:?}"
        );
        assert!(first.contains("quasar needle"), "{first}");
        // Kept: three ATTACHes, nothing left. Two of the three commits may map to
        // one image (no text is the empty index), and a cover is a set.
        let (named, cover, residual) = observe();
        assert!(
            named && cover > 0 && residual == 0,
            "{named} {cover} {residual}"
        );

        let size = fs::metadata(&fixture.pile).unwrap().len();
        let (_, index, lag) =
            archive_collection::search_views_with_storage(storage(&fixture).storage).unwrap();
        assert_eq!(lag.index, 0);
        assert_eq!(
            index
                .query()
                .unwrap()
                .query_multi(&hash_tokens("quasar"))
                .unwrap()
                .len(),
            1
        );
        drop(index);
        let (second, notes) = search("quasar");
        assert!(index_current(&notes), "{notes:?}");
        assert_eq!(second, first);
        assert_eq!(
            fs::metadata(&fixture.pile).unwrap().len(),
            size,
            "a search with nothing to build writes nothing"
        );
    }

    /// `Upkeep::alone` leaves faculties' attached mappings to another owner:
    /// a declared BM25 index with work stays as it is, and the pass logs
    /// nothing.
    #[test]
    fn a_pass_alone_leaves_the_attached_index_to_its_owner() {
        let fixture = fixture();
        let source = fixture._directory.path().join("one.jsonl");
        fs::write(
            &source,
            r#"{"type":"user","sessionId":"read","uuid":"one","timestamp":"2026-03-01T15:34:01Z","message":{"role":"user","content":"quasar needle"}}"#,
        )
        .unwrap();
        run_import(storage(&fixture), &source, CliImportSource::ClaudeCode).unwrap();
        let lagging = || {
            storage(&fixture)
                .storage
                .with_store(|store, signer, runtime| {
                    let source = storage(&fixture).storage.open_collection_read(
                        store,
                        archive_schema::DEFAULT_SCOPE_ID,
                        signer.verifying_key(),
                        runtime,
                    )?;
                    let target =
                        store.attach(source, crate::archive_bm25::ArchiveTextBm25Mapping)?;
                    Ok(store.snapshot()?.attached(target)?.residual().len())
                })
                .unwrap()
        };
        // budget 0: one commit indexed and kept, which declares the index.
        archive_collection::search_views_within(storage(&fixture).storage, 0).unwrap();
        assert_eq!(lagging(), 2);

        let collected = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sink = {
            let collected = collected.clone();
            std::sync::Arc::new(move |line: &str| collected.lock().unwrap().push(line.to_owned()))
        };
        let mut upkeep = crate::maintenance::Upkeep::alone((), sink);
        upkeep.pass(storage(&fixture).storage).unwrap();
        assert!(
            collected.lock().unwrap().is_empty(),
            "{:?}",
            collected.lock().unwrap()
        );
        assert_eq!(lagging(), 2, "the attached index is left to its owner");
    }

    /// The daemon's attached pass finds the BM25 index once a search's ATTACH
    /// names it, and after new commits maintains it until a search has
    /// nothing left to build; with nothing new it does nothing.
    #[test]
    fn the_daemon_pass_maintains_the_index_a_search_declared() {
        use triblespace::core::collection::CollectionRead;
        let fixture = fixture();
        let import = |name: &str, line: &str| {
            let source = fixture._directory.path().join(name);
            fs::write(&source, line).unwrap();
            run_import(storage(&fixture), &source, CliImportSource::ClaudeCode).unwrap();
        };
        let observe = || {
            storage(&fixture)
                .storage
                .with_store(|store, signer, runtime| {
                    let source = storage(&fixture).storage.open_collection_read(
                        store,
                        archive_schema::DEFAULT_SCOPE_ID,
                        signer.verifying_key(),
                        runtime,
                    )?;
                    let target =
                        store.attach(source, crate::archive_bm25::ArchiveTextBm25Mapping)?;
                    let snapshot = store.snapshot()?;
                    let named = snapshot.collections()?.contains(&target.handle());
                    Ok((named, snapshot.attached(target)?.residual().len()))
                })
                .unwrap()
        };
        import(
            "one.jsonl",
            r#"{"type":"user","sessionId":"read","uuid":"one","timestamp":"2026-03-01T15:34:01Z","message":{"role":"user","content":"quasar needle"}}"#,
        );
        let collected = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sink = {
            let collected = collected.clone();
            std::sync::Arc::new(move |line: &str| collected.lock().unwrap().push(line.to_owned()))
        };
        let mut upkeep = crate::maintenance::Upkeep::new((), sink);
        // A pass, and the lines it logged.
        let pass = |upkeep: &mut crate::maintenance::Upkeep| {
            upkeep.pass(storage(&fixture).storage).unwrap();
            std::mem::take(&mut *collected.lock().unwrap())
        };
        assert!(pass(&mut upkeep).is_empty());
        assert_eq!(observe(), (false, 3), "nothing names the index yet");

        // budget 0: one commit indexed and kept, which declares the index.
        let (_, _, lag) =
            archive_collection::search_views_within(storage(&fixture).storage, 0).unwrap();
        assert_eq!(lag.index, 2);
        assert_eq!(observe(), (true, 2));

        let lines = pass(&mut upkeep);
        assert!(
            lines.iter().any(|line| line.contains("attached in")),
            "{lines:?}"
        );
        assert_eq!(observe(), (true, 0));

        import(
            "two.jsonl",
            r#"{"type":"user","sessionId":"later","uuid":"two","timestamp":"2026-03-02T15:34:01Z","message":{"role":"user","content":"pulsar thread"}}"#,
        );
        let (named, lagging) = observe();
        assert!(named && lagging > 0, "{lagging}");
        let lines = pass(&mut upkeep);
        assert!(
            lines.iter().any(|line| line.contains("attached in")),
            "{lines:?}"
        );
        assert_eq!(observe(), (true, 0));
        let (_, index, lag) =
            archive_collection::search_views_within(storage(&fixture).storage, 0).unwrap();
        assert_eq!(lag.index, 0);
        assert_eq!(
            index
                .query()
                .unwrap()
                .query_multi(&hash_tokens("pulsar"))
                .unwrap()
                .len(),
            1
        );
        drop(index);
        // Nothing new: the pass maintains nothing.
        assert!(pass(&mut upkeep).is_empty());
    }

    /// A search maps at most its budget of the commits the index does not
    /// reach, at least one, keeps them, and names the
    /// rest as lag; each later search goes on from there.
    #[test]
    fn a_search_builds_within_its_budget_and_names_the_rest() {
        let fixture = fixture();
        let source = fixture._directory.path().join("one.jsonl");
        fs::write(
            &source,
            r#"{"type":"user","sessionId":"read","uuid":"one","timestamp":"2026-03-01T15:34:01Z","message":{"role":"user","content":"quasar needle"}}"#,
        )
        .unwrap();
        run_import(storage(&fixture), &source, CliImportSource::ClaudeCode).unwrap();
        let lags: Vec<usize> = (0..4)
            .map(|_| {
                archive_collection::search_views_within(storage(&fixture).storage, 0)
                    .unwrap()
                    .2
                    .index
            })
            .collect();
        assert_eq!(lags, [2, 1, 0, 0]);
    }

    #[test]
    fn raw_succinct_and_bm25_derives_are_idempotent_and_search_works() {
        let fixture = fixture();
        let source = fixture._directory.path().join("one.jsonl");
        fs::write(
            &source,
            r#"{"type":"user","sessionId":"read","uuid":"one","timestamp":"2026-03-01T15:34:01Z","message":{"role":"user","content":"quasar needle"}}"#,
        )
        .unwrap();
        run_import(storage(&fixture), &source, CliImportSource::ClaudeCode).unwrap();
        let first =
            archive_collection::ensure_succinct_index(&fixture.pile, Some(&fixture.key)).unwrap();

        assert_eq!(
            first.source_elements, 3,
            "the vocabulary and the unit's two"
        );
        assert_ne!(first.source_collection, first.target_collection);
        let before = fs::metadata(&fixture.pile).unwrap().len();

        let archive = storage(&fixture).load().unwrap();
        let facts = archive.facts().clone();
        let id = projection_ids(&facts)[0];
        assert!(
            render_projection(&facts, archive.snapshot(), id, Reading::default())
                .unwrap()
                .contains("quasar needle")
        );
        assert_eq!(
            load_thread(&facts, &format!("{id:X}"), 10).unwrap().len(),
            1
        );
        drop(archive);
        let repeated =
            archive_collection::ensure_succinct_index(&fixture.pile, Some(&fixture.key)).unwrap();
        assert_eq!(repeated, first);

        assert_eq!(fs::metadata(&fixture.pile).unwrap().len(), before);

        let first_bm25 =
            archive_collection::ensure_bm25_index(&fixture.pile, Some(&fixture.key)).unwrap();

        assert_eq!(first_bm25.source_elements, 3);
        assert_eq!(first_bm25.cover_segments, 2);
        let after_bm25 = fs::metadata(&fixture.pile).unwrap().len();
        assert_eq!(
            archive_collection::ensure_bm25_index(&fixture.pile, Some(&fixture.key),).unwrap(),
            first_bm25
        );
        assert_eq!(fs::metadata(&fixture.pile).unwrap().len(), after_bm25);

        let search = pollster::block_on(archive_collection::ensure_search_local(
            &fixture.pile,
            Some(&fixture.key),
        ))
        .unwrap();
        let hits = search
            .1
            .query()
            .unwrap()
            .query_multi(&hash_tokens("quasar"))
            .unwrap();
        assert_eq!(hits.len(), 1);
        let payload = hits[0].0;
        let found: Vec<_> = find!(
            projection: Id,
            pattern!(&facts, [
                { _?block @ archive_schema::block::holds: _?fact },
                { _?fact @ archive_schema::content_fact::payload: payload },
                { ?projection @ archive_schema::source_projection::projects_to: _?block },
            ])
        )
        .collect();
        assert_eq!(found, [id]);
        drop(search);
        run_search(
            storage(&fixture),
            "quasar",
            10,
            Reading::default(),
            &mut Out::new(&mut |_| Ok(())),
        )
        .unwrap();
    }

    /// Two different nodes (each after a different first message) hold the
    /// same text. The index holds that text once, and a search joins it back
    /// to both nodes; the limit counts nodes, not texts.
    #[test]
    fn search_returns_every_node_holding_one_indexed_text() {
        let fixture = fixture();
        let source = fixture._directory.path().join("two.jsonl");
        fs::write(
            &source,
            concat!(
                r#"{"type":"user","sessionId":"two-a","uuid":"a1","timestamp":"2026-03-01T15:34:01Z","message":{"role":"user","content":"alpha"}}"#,
                "\n",
                r#"{"type":"user","sessionId":"two-a","uuid":"a2","parentUuid":"a1","timestamp":"2026-03-01T15:34:02Z","message":{"role":"user","content":"quasar needle"}}"#,
                "\n",
                r#"{"type":"user","sessionId":"two-b","uuid":"b1","timestamp":"2026-03-01T15:35:01Z","message":{"role":"user","content":"beta"}}"#,
                "\n",
                r#"{"type":"user","sessionId":"two-b","uuid":"b2","parentUuid":"b1","timestamp":"2026-03-01T15:35:02Z","message":{"role":"user","content":"quasar needle"}}"#,
                "\n",
            ),
        )
        .unwrap();
        run_import(storage(&fixture), &source, CliImportSource::ClaudeCode).unwrap();
        archive_collection::ensure_bm25_index(&fixture.pile, Some(&fixture.key)).unwrap();

        let (_, index, lag) = pollster::block_on(archive_collection::ensure_search_local(
            &fixture.pile,
            Some(&fixture.key),
        ))
        .unwrap();
        assert!(lag.is_current(), "{lag:?}");
        let hits = index
            .query()
            .unwrap()
            .query_multi(&hash_tokens("quasar"))
            .unwrap();
        assert_eq!(hits.len(), 1, "one text, indexed once");
        let payload = hits[0].0;
        drop(index);

        let archive = storage(&fixture).load().unwrap();
        let facts = archive.facts().clone();
        let holders: BTreeSet<Id> = find!(
            block: Id,
            pattern!(&facts, [
                { ?block @ archive_schema::block::holds: _?fact },
                { _?fact @ archive_schema::content_fact::payload: payload },
            ])
        )
        .collect();
        assert_eq!(holders.len(), 2, "two different nodes hold the text");
        drop(facts);
        drop(archive);

        let search = |limit: usize| {
            let mut printed = String::new();
            run_search(
                storage(&fixture),
                "quasar",
                limit,
                Reading::default(),
                &mut Out::new(&mut |part| {
                    if let crate::out::Part::Text { text } = part {
                        printed.push_str(&text);
                    }
                    Ok(())
                }),
            )
            .unwrap();
            printed
        };
        let all = search(10);
        for block in &holders {
            assert!(all.contains(&short_id(*block)), "{all}");
        }
        assert_eq!(all.matches("quasar needle").count(), 2, "{all}");
        let one = search(1);
        assert_eq!(one.matches("quasar needle").count(), 1, "{one}");
    }

    #[test]
    fn a_show_prefix_names_one_projection_or_one_block_and_never_picks() {
        let id = |byte: u8| Id::new([byte; 16]).unwrap();
        let (projection, block, twin) = (id(0xA1), id(0xB1), id(0xB2));
        let resolve = |prefix: &str| {
            resolve_archive_prefix(
                |_| None,
                within([projection]),
                within([block, twin]),
                prefix,
            )
        };
        assert_eq!(resolve("a1").unwrap(), Named::Projection(projection));
        assert_eq!(resolve("B1").unwrap(), Named::Block(block));
        let error = resolve("B").unwrap_err().to_string();
        assert!(
            error.contains("ambiguous") && error.contains("2 block(s)"),
            "{error}"
        );
        // One receipt wins over a block sharing its prefix: its projection
        // already prints its blocks.
        assert_eq!(
            resolve_archive_prefix(|_| None, within([id(0xC1)]), within([id(0xC2)]), "C").unwrap(),
            Named::Projection(id(0xC1))
        );
        // Several receipts are refused before any block is looked at.
        let receipts = resolve_archive_prefix(
            |_| None,
            within([id(0xE1), id(0xE2)]),
            |_, _| -> [Id; 0] { panic!("blocks enumerated") },
            "E",
        )
        .unwrap_err();
        assert!(
            receipts.to_string().contains("2 source projection(s)"),
            "{receipts}"
        );
        // A single receipt match never enumerates the blocks.
        let untouched = std::iter::from_fn(|| -> Option<Id> { panic!("blocks enumerated") });
        assert_eq!(
            resolve_archive_prefix(|_| None, within([projection]), |_, _| untouched, "A1").unwrap(),
            Named::Projection(projection)
        );
        let none = resolve("D").unwrap_err().to_string();
        assert_eq!(none, "no Archive source projection or block matches D");
    }

    /// A lookup that yields the given ids inside the range it is handed.
    fn within<const N: usize>(ids: [Id; N]) -> impl FnOnce(RawId, RawId) -> Vec<Id> {
        move |min, max| {
            ids.into_iter()
                .filter(|id| (min..=max).contains(&**id))
                .collect()
        }
    }

    /// A short prefix reaches its lookups as the id range it names, never
    /// as an enumeration to filter: the node scan took 126 s per `show` on
    /// the live archive. A digit is a nibble, so an odd count is padded
    /// like any other, and an all-zero prefix starts at nil.
    #[test]
    fn a_short_prefix_is_looked_up_as_the_id_range_it_names() {
        let mut ranges = Vec::new();
        for (prefix, min, max) in [
            (
                "b1",
                "B1000000000000000000000000000000",
                "B1FFFFFFFFFFFFFFFFFFFFFFFFFFFFFF",
            ),
            (
                "ABC",
                "ABC00000000000000000000000000000",
                "ABCFFFFFFFFFFFFFFFFFFFFFFFFFFFFF",
            ),
            (
                "0",
                "00000000000000000000000000000000",
                "0FFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF",
            ),
            (
                "ffffffff",
                "FFFFFFFF000000000000000000000000",
                "FFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF",
            ),
        ] {
            let hex = |raw: RawId| {
                raw.iter()
                    .map(|byte| format!("{byte:02X}"))
                    .collect::<String>()
            };
            let error = resolve_archive_prefix(
                |_| panic!("a short prefix is not a whole id"),
                |low, high| {
                    ranges.push((hex(low), hex(high)));
                    []
                },
                |low, high| {
                    assert_eq!((hex(low), hex(high)), (min.to_owned(), max.to_owned()));
                    []
                },
                prefix,
            )
            .unwrap_err();
            assert!(error.to_string().starts_with("no Archive"), "{error}");
        }
        assert_eq!(ranges.len(), 4);
        assert_eq!(ranges[1].0, "ABC00000000000000000000000000000");
    }

    /// The prefix lookups against an archive: the range proposes every id
    /// near the prefix, whatever its position, and the patterns keep the
    /// tagged projections and the nodes that hold a fact.
    #[test]
    fn a_prefix_resolves_against_the_archive_by_kind_and_position() {
        use triblespace::core::blob::encodings::succinctarchive::{
            OrderedUniverse, SuccinctArchive, UnionArchive,
        };
        use triblespace::core::trible::{Trible, TribleSet};
        let id = |first: u8, rest: u8| {
            let mut raw = [rest; 16];
            raw[0] = first;
            Id::new(raw).unwrap()
        };
        let projection = id(0xA1, 0x22);
        let (block, twin) = (id(0xB1, 0x11), id(0xB1, 0x22));
        // Its id begins with three zero digits, so its prefix starts at nil.
        let low = Id::new([0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]).unwrap();
        // Held, so in the domain near its prefix, but not a node.
        let held = id(0xC3, 0x33);
        let mut set = TribleSet::new();
        set.insert(&Trible::force(
            &projection,
            &metadata::tag.id(),
            &GenId::encode(archive_schema::source_projection::KIND),
        ));
        for node in [block, twin, low] {
            set.insert(&Trible::force(
                &node,
                &archive_schema::block::holds.id(),
                &GenId::encode(held),
            ));
        }
        let facts = UnionArchive::new(vec![SuccinctArchive::<OrderedUniverse>::from(&set)]);

        assert_eq!(
            resolve_in(&facts, "a1").unwrap(),
            Named::Projection(projection)
        );
        assert_eq!(resolve_in(&facts, "b11").unwrap(), Named::Block(block));
        assert_eq!(resolve_in(&facts, "B122").unwrap(), Named::Block(twin));
        assert_eq!(resolve_in(&facts, "000").unwrap(), Named::Block(low));
        let error = resolve_in(&facts, "B1").unwrap_err().to_string();
        assert_eq!(
            error,
            "Archive prefix B1 is ambiguous: it matches 2 block(s)"
        );
        let none = resolve_in(&facts, "C3").unwrap_err().to_string();
        assert_eq!(none, "no Archive source projection or block matches C3");
        assert_eq!(
            resolve_in(&facts, &format!("{twin:x}")).unwrap(),
            Named::Block(twin)
        );
    }

    /// A whole id is looked up, never matched against an enumeration: on the
    /// live archive the node scan alone took 126 s per `show`, and the stdio
    /// MCP server is sequential, so every call queued behind it waited too.
    #[test]
    fn a_whole_id_is_looked_up_without_enumerating_anything() {
        let block = Id::new([0xB1; 16]).unwrap();
        let whole = format!("{block:x}");
        let enumerated = |_, _| -> std::iter::Empty<Id> { panic!("ids enumerated") };
        assert_eq!(
            resolve_archive_prefix(
                |id| (id == block).then_some(Named::Block(id)),
                enumerated,
                enumerated,
                &whole,
            )
            .unwrap(),
            Named::Block(block)
        );
        let missing = resolve_archive_prefix(|_| None, enumerated, enumerated, &whole)
            .unwrap_err()
            .to_string();
        assert_eq!(
            missing,
            format!(
                "no Archive source projection or block matches {}",
                whole.to_uppercase()
            )
        );
    }

    /// Everything one command printed as text.
    fn printed(run: impl FnOnce(&mut Out<'_>) -> Result<()>) -> Result<String> {
        let mut printed = String::new();
        run(&mut Out::new(&mut |part| {
            if let crate::out::Part::Text { text } = part {
                printed.push_str(&text);
            }
            Ok(())
        }))?;
        Ok(printed)
    }

    /// A search hit leads with its node's id; `show` must open it, and the
    /// node it shows names every receipt the hit listed.
    #[test]
    fn show_opens_the_block_a_search_hit_leads_with() {
        let fixture = fixture();
        let source = fixture._directory.path().join("hit.jsonl");
        fs::write(
            &source,
            concat!(
                r#"{"type":"user","sessionId":"hit","uuid":"h1","timestamp":"2026-03-01T15:34:01Z","message":{"role":"user","content":"alpha"}}"#,
                "\n",
                r#"{"type":"user","sessionId":"hit","uuid":"h2","parentUuid":"h1","timestamp":"2026-03-01T15:34:02Z","message":{"role":"user","content":"quasar needle"}}"#,
                "\n",
            ),
        )
        .unwrap();
        run_import(storage(&fixture), &source, CliImportSource::ClaudeCode).unwrap();
        archive_collection::ensure_bm25_index(&fixture.pile, Some(&fixture.key)).unwrap();

        let search =
            printed(|out| run_search(storage(&fixture), "quasar", 10, Reading::default(), out))
                .unwrap();
        let hit = search
            .lines()
            .find(|line| line.contains("quasar needle"))
            .unwrap_or_else(|| panic!("a hit: {search}"));
        let words: Vec<&str> = hit.split_whitespace().collect();
        let (block, receipts) = (words[1], words[3]);
        assert_eq!(words[2], "receipt", "{hit}");
        // The hit leads with the whole node id, which `show` looks up
        // directly instead of matching it against every node.
        assert_eq!(block.len(), 32, "{hit}");

        let shown =
            printed(|out| run_show(storage(&fixture), block, Reading::default(), out)).unwrap();
        assert!(shown.starts_with(&format!("block: {block}")), "{shown}");
        assert!(shown.contains("quasar needle"), "{shown}");
        for receipt in receipts.split(',').filter(|receipt| *receipt != "-") {
            assert!(
                shown.contains(&format!("receipt: {receipt}")),
                "{receipt}: {shown}"
            );
            // A receipt id still opens its source projection.
            let projection =
                printed(|out| run_show(storage(&fixture), receipt, Reading::default(), out))
                    .unwrap();
            assert!(
                projection.starts_with(&format!("projection: {receipt}")),
                "{projection}"
            );
        }
    }

    /// A search hit's leading node id opens its thread: the node's ancestor
    /// DAG, which is the thread of the receipt projecting to that node.
    #[test]
    fn thread_opens_the_block_a_search_hit_leads_with() {
        let fixture = fixture();
        let source = fixture._directory.path().join("thread-hit.jsonl");
        fs::write(
            &source,
            concat!(
                r#"{"type":"user","sessionId":"thread-hit","uuid":"t1","timestamp":"2026-03-01T15:34:01Z","message":{"role":"user","content":"alpha"}}"#,
                "\n",
                r#"{"type":"user","sessionId":"thread-hit","uuid":"t2","parentUuid":"t1","timestamp":"2026-03-01T15:34:02Z","message":{"role":"user","content":"quasar needle"}}"#,
                "\n",
            ),
        )
        .unwrap();
        run_import(storage(&fixture), &source, CliImportSource::ClaudeCode).unwrap();
        archive_collection::ensure_bm25_index(&fixture.pile, Some(&fixture.key)).unwrap();

        let search =
            printed(|out| run_search(storage(&fixture), "quasar", 10, Reading::default(), out))
                .unwrap();
        let hit = search
            .lines()
            .find(|line| line.contains("quasar needle"))
            .unwrap_or_else(|| panic!("a hit: {search}"));
        let words: Vec<&str> = hit.split_whitespace().collect();
        let (block, receipts) = (words[1], words[3]);
        assert_eq!(words[2], "receipt", "{hit}");

        let thread =
            printed(|out| run_thread(storage(&fixture), block, 10, None, Reading::default(), out))
                .unwrap();
        assert_eq!(thread.matches("block: ").count(), 2, "{thread}");
        assert!(
            thread.contains("alpha"),
            "the parent is in the thread: {thread}"
        );
        assert!(thread.contains(&format!("block: {block}")), "{thread}");
        // The parent comes first, the hit last.
        assert!(
            thread.find("alpha").unwrap() < thread.find("quasar needle").unwrap(),
            "{thread}"
        );
        let receipts: Vec<&str> = receipts.split(',').collect();
        assert_eq!(receipts.len(), 1, "{hit}");
        let by_receipt = printed(|out| {
            run_thread(
                storage(&fixture),
                receipts[0],
                10,
                None,
                Reading::default(),
                out,
            )
        })
        .unwrap();
        assert_eq!(thread, by_receipt, "a node's thread is its receipt's");
    }

    /// A Claude Code session `name` named `agent` (an `agent-name` record,
    /// as `claude --name` writes it) whose records are `records`, chained,
    /// one second apart from `start` (`YYYY-MM-DDTHH:MM`).
    fn named_session(
        directory: &Path,
        name: &str,
        agent: Option<&str>,
        start: &str,
        records: &[serde_json::Value],
    ) -> PathBuf {
        let path = directory.join(format!("{name}.jsonl"));
        let mut text = String::new();
        if let Some(agent) = agent {
            text.push_str(
                &serde_json::json!({"type": "agent-name", "agentName": agent, "sessionId": name})
                    .to_string(),
            );
            text.push('\n');
        }
        let mut parent = None::<String>;
        for (index, record) in records.iter().enumerate() {
            let mut record = record.clone();
            let uuid = format!("{name}-{index}");
            let object = record.as_object_mut().unwrap();
            object.insert("sessionId".into(), name.into());
            object.insert("uuid".into(), uuid.clone().into());
            object.insert(
                "timestamp".into(),
                format!("{start}:{:02}Z", index % 60).into(),
            );
            if let Some(parent) = &parent {
                object.insert("parentUuid".into(), parent.clone().into());
            }
            parent = Some(uuid);
            text.push_str(&record.to_string());
            text.push('\n');
        }
        fs::write(&path, text).unwrap();
        path
    }

    fn user(text: &str) -> serde_json::Value {
        serde_json::json!({"type": "user", "message": {"role": "user", "content": text}})
    }

    fn assistant(content: serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "type": "assistant",
            "message": {"role": "assistant", "model": "claude-test-9", "content": content},
        })
    }

    fn thread_of(fixture: &Fixture, id: &str, tail: Option<usize>) -> Result<String> {
        printed(|out| run_thread(storage(fixture), id, 100, tail, Reading::default(), out))
    }

    /// `session/<id>` in place of a node id threads that session's newest
    /// held leaf, after one line naming the leaf and its time; other sessions
    /// are not in it, and a locator nothing carries is refused.
    #[test]
    fn a_session_locator_threads_its_newest_leaf() {
        let fixture = fixture();
        let directory = fixture._directory.path();
        let sessions = [
            named_session(
                directory,
                "s-old",
                Some("agent-cc"),
                "2026-11-16T10:00",
                &[
                    user("an older window's words"),
                    assistant(serde_json::json!("old reply")),
                ],
            ),
            named_session(
                directory,
                "s-new",
                Some("agent-cc"),
                "2026-11-17T00:12",
                &[
                    user("the newest window's question"),
                    assistant(serde_json::json!("a first answer")),
                    user("one more question"),
                    assistant(serde_json::json!("good night, the last words")),
                ],
            ),
        ];
        for session in &sessions {
            run_import(storage(&fixture), session, CliImportSource::ClaudeCode).unwrap();
        }

        let new = thread_of(&fixture, "session/s-new", None).unwrap();
        let first = new.lines().next().unwrap();
        assert!(
            first.starts_with("conversation: session/s-new, newest held leaf "),
            "{new}"
        );
        assert!(first.ends_with(" at 2026-11-17T00:12:03Z"), "{new}");
        assert!(new.contains("the newest window's question"), "{new}");
        assert!(new.contains("good night, the last words"), "{new}");
        assert!(!new.contains("an older window"), "{new}");

        let tail = thread_of(&fixture, "session/s-new", Some(2)).unwrap();
        assert!(tail.contains("thread: the last 2 of "), "{tail}");
        assert!(tail.contains("good night, the last words"), "{tail}");
        assert!(!tail.contains("the newest window's question"), "{tail}");

        let old = thread_of(&fixture, "session/s-old", None).unwrap();
        assert!(old.contains("an older window's words"), "{old}");
        assert!(!old.contains("good night"), "{old}");

        let never = thread_of(&fixture, "session/never-imported", None).unwrap_err();
        assert!(
            never
                .to_string()
                .contains("no Archive receipt carries session/never-imported"),
            "{never}"
        );
    }

    /// A Codex subagent shares its root's session, so a session locator
    /// leaves subagent threads out; a thread locator names exactly one.
    #[test]
    fn a_session_locator_leaves_out_subagent_threads() {
        let fixture = fixture();
        let directory = fixture._directory.path();
        let rollout = |name: &str, header: &str, said: &str, at: &str| {
            let path = directory.join(format!("{name}-rollout.jsonl"));
            fs::write(
                &path,
                format!(
                    "{header}\n{}\n{}\n",
                    serde_json::json!({"timestamp": format!("2026-11-17T{at}:01Z"), "type": "event_msg", "payload": {"type": "user_message", "message": format!("{said} asked")}}),
                    serde_json::json!({"timestamp": format!("2026-11-17T{at}:02Z"), "type": "event_msg", "payload": {"type": "agent_message", "message": format!("{said} answered")}}),
                ),
            )
            .unwrap();
            path
        };
        let root = rollout(
            "root",
            r#"{"timestamp":"2026-11-17T01:00:00Z","type":"session_meta","payload":{"id":"thread-root","session_id":"thread-root","thread_source":"user"}}"#,
            "the root",
            "01:00",
        );
        let sub = rollout(
            "sub",
            r#"{"timestamp":"2026-11-17T02:00:00Z","type":"session_meta","payload":{"id":"thread-sub","session_id":"thread-root","thread_source":"subagent","agent_path":"/root/inventory","agent_nickname":"Noether"}}"#,
            "the worker",
            "02:00",
        );
        for path in [&root, &sub] {
            run_import(storage(&fixture), path, CliImportSource::Codex).unwrap();
        }

        let session = thread_of(&fixture, "session/thread-root", None).unwrap();
        assert!(session.contains("the root answered"), "{session}");
        assert!(!session.contains("the worker"), "{session}");

        let exact = thread_of(&fixture, "thread/thread-sub", None).unwrap();
        assert!(
            exact.starts_with("conversation: thread/thread-sub, newest held leaf "),
            "{exact}"
        );
        assert!(exact.contains("the worker answered"), "{exact}");
        assert!(!exact.contains("the root"), "{exact}");
    }

    /// Native nodes as Drive writes them: each held in a context, its
    /// occurrence claiming a time, committed into the fixture's Archive.
    #[derive(Default)]
    struct Native {
        fragment: Fragment,
        moments: u32,
    }

    impl Native {
        fn context(&mut self, zooid: &str) -> Id {
            use triblespace::prelude::{entity, fucid};
            let context = *fucid();
            let name = self.fragment.put::<UTF8String, _>(zooid.to_owned());
            self.fragment += entity! { triblespace::core::id::ExclusiveId::force_ref(&context) @
                crate::schemas::archive_v3::context::zooid: name,
            };
            context
        }

        /// `len` nodes in a row after `previous`, a minute apart, in `context`;
        /// the last one.
        fn chain(&mut self, previous: Option<Id>, context: Id, len: usize) -> Id {
            use triblespace::prelude::entity;
            const NATIVE: Id = triblespace::macros::id_hex!("5A1E0C7D9B3F4E21A8C6D0B2E4F61397");
            let mut tail = previous;
            for _ in 0..len {
                self.moments += 1;
                let node = crate::archive_v3::node(
                    tail,
                    crate::archive_v3::sense(&format!("native moment {}", self.moments)),
                )
                .unwrap();
                let node_id = node.root().unwrap();
                let witness = crate::archive_v3::witness(NATIVE, node_id).unwrap();
                let witness_id = witness.root().unwrap();
                let at = hifitime::Epoch::from_unix_seconds(
                    1_795_000_000.0 + 60.0 * f64::from(self.moments),
                );
                let occurrence = crate::archive_v3::occurrence(
                    witness_id,
                    crate::archive_v3::WitnessAnnotations {
                        timestamp: vec![(at, at).try_to_inline().unwrap()],
                        ..Default::default()
                    },
                )
                .unwrap();
                let occurrence_id = occurrence.root().unwrap();
                self.fragment += node;
                self.fragment += witness;
                self.fragment += occurrence;
                self.fragment += entity! {
                    triblespace::core::id::ExclusiveId::force_ref(&occurrence_id) @
                    crate::schemas::archive_v3::context::in_context: context,
                };
                tail = Some(node_id);
            }
            tail.unwrap()
        }

        fn continues(&mut self, context: Id, tail: Id) {
            use triblespace::prelude::entity;
            self.fragment += entity! { triblespace::core::id::ExclusiveId::force_ref(&context) @
                crate::schemas::archive_v3::context::continues: tail,
            };
        }

        fn commit(self, fixture: &Fixture) {
            let signer = load_signer(&fixture.pile, Some(&fixture.key)).unwrap();
            let mut pile = open_pile_strict(&fixture.pile).unwrap();
            let collection = open_configured(
                &mut pile,
                archive_schema::DEFAULT_SCOPE_ID,
                signer.verifying_key(),
            )
            .unwrap();
            pile.commit(collection, &signer, self.fragment).unwrap();
            pile.close().unwrap();
            maintainer_pass(fixture);
        }
    }

    /// `zooid/<name>` threads back from where that native zooid's history
    /// ends, after one line naming the node and its time: its own newest
    /// tail, never another zooid's; a name no context carries and a history
    /// that diverges are refused.
    #[test]
    fn a_zooid_locator_threads_back_from_where_its_history_ends() {
        let fixture = fixture();
        let mut native = Native::default();
        // A lives twice: its second context resumes the first's tail.
        let first = native.context("zooid-a");
        let before = native.chain(None, first, 3);
        let second = native.context("zooid-a");
        native.continues(second, before);
        let resumed = native.chain(None, second, 2);
        // B lives once, later and longer.
        let other = native.context("zooid-b");
        let b_tail = native.chain(None, other, 4);
        native.commit(&fixture);

        let a = thread_of(&fixture, "zooid/zooid-a", None).unwrap();
        let line = a.lines().next().unwrap();
        assert_eq!(
            line,
            format!("zooid: zooid-a, history ends at {resumed:X} at 2026-11-18T11:11:40Z"),
            "{a}"
        );
        assert!(a.contains(&format!("block: {resumed:X}")), "{a}");
        assert!(!a.contains(&format!("block: {b_tail:X}")), "{a}");
        assert!(!a.contains(&format!("block: {before:X}")), "{a}");
        assert!(!a.contains("timestamp: <untimed>"), "{a}");

        let b = thread_of(&fixture, "zooid/zooid-b", Some(2)).unwrap();
        assert!(
            b.starts_with(&format!("zooid: zooid-b, history ends at {b_tail:X} at ")),
            "{b}"
        );
        assert!(b.contains("thread: the last 2 of "), "{b}");

        let never = thread_of(&fixture, "zooid/zooid-unknown", None).unwrap_err();
        assert!(
            format!("{never:#}").contains("no archived context names zooid/zooid-unknown"),
            "{never:#}"
        );
        // A name is matched exactly, not by prefix.
        assert!(thread_of(&fixture, "zooid/zooid", None).is_err());

        let diverging = self::fixture();
        let mut native = Native::default();
        let (one, two) = (native.context("zooid-c"), native.context("zooid-c"));
        let left = native.chain(None, one, 2);
        let right = native.chain(None, two, 2);
        native.commit(&diverging);
        let diverged = format!(
            "{:#}",
            thread_of(&diverging, "zooid/zooid-c", None).unwrap_err()
        );
        assert!(diverged.contains("diverges"), "{diverged}");
        assert!(diverged.contains(&format!("{left:x}")), "{diverged}");
        assert!(diverged.contains(&format!("{right:x}")), "{diverged}");
    }

    /// The text Claude Code writes after a classifier stop, as the session
    /// records it, and a message that only quotes it.
    const STOP: &str = "Your response above was stopped by a safety classifier — this is not a tool or API error. The rest of it was withheld, and tool calls in it that had not finished did not run. Do not produce that content again, even reworded.";

    /// A session shaped like the recorded stops: an input, the stopped
    /// response, the notice Claude Code writes, then the stop itself; a
    /// second input stopped with no response recorded; and an input followed
    /// by a message that merely quotes the stop text.
    /// The bulk set found backwards from the stops is exactly the nodes the
    /// forward walk withholds one at a time.
    fn assert_bulk_agrees(fixture: &Fixture) {
        let archive = storage(fixture).load().unwrap();
        let facts = archive.facts().clone();
        let nodes: BTreeSet<Id> = find!(
            node: Id,
            pattern!(&facts, [{ ?node @ archive_schema::block::holds: _?fact }])
        )
        .collect();
        let forward: BTreeSet<Id> = nodes
            .into_iter()
            .filter(|&node| {
                classifier_stop(&facts, archive.snapshot(), node)
                    .unwrap()
                    .is_some()
            })
            .collect();
        assert!(!forward.is_empty());
        assert_eq!(classifier_stopped(&facts), forward);
    }

    fn stopped_session(fixture: &Fixture) {
        let source = fixture._directory.path().join("stopped.jsonl");
        let line = |json: String| json + "\n";
        let quoted = format!("He pasted this: {STOP} and we went on.");
        let text = [
            line(r#"{"type":"user","sessionId":"stop","uuid":"u1","timestamp":"2026-03-01T15:34:01Z","message":{"role":"user","content":"plain opening words"}}"#.to_owned()),
            line(r#"{"type":"user","sessionId":"stop","uuid":"u2","parentUuid":"u1","timestamp":"2026-03-01T15:34:02Z","message":{"role":"user","content":"violet lantern probe"}}"#.to_owned()),
            line(r#"{"type":"assistant","sessionId":"stop","uuid":"a1","parentUuid":"u2","timestamp":"2026-03-01T15:34:03Z","message":{"role":"assistant","model":"claude-test-9","stop_reason":"refusal","content":[{"type":"thinking","thinking":"weighing it","signature":"opaque"}]}}"#.to_owned()),
            line(r#"{"type":"system","subtype":"informational","level":"notice","sessionId":"stop","uuid":"s1","parentUuid":"a1","timestamp":"2026-03-01T15:34:04Z","content":"stopped"}"#.to_owned()),
            line(serde_json::json!({"type":"user","isMeta":true,"sessionId":"stop","uuid":"x1","parentUuid":"s1","timestamp":"2026-03-01T15:34:05Z","message":{"role":"user","content":STOP}}).to_string()),
            line(r#"{"type":"user","sessionId":"stop","uuid":"u3","parentUuid":"x1","timestamp":"2026-03-01T15:34:06Z","message":{"role":"user","content":"copper bell retry"}}"#.to_owned()),
            line(r#"{"type":"system","subtype":"informational","level":"notice","sessionId":"stop","uuid":"s2","parentUuid":"u3","timestamp":"2026-03-01T15:34:07Z","content":"stopped again"}"#.to_owned()),
            line(serde_json::json!({"type":"user","isMeta":true,"sessionId":"stop","uuid":"x2","parentUuid":"s2","timestamp":"2026-03-01T15:34:08Z","message":{"role":"user","content":STOP}}).to_string()),
            line(r#"{"type":"user","sessionId":"quote","uuid":"q1","timestamp":"2026-03-01T15:35:01Z","message":{"role":"user","content":"amber kettle words"}}"#.to_owned()),
            line(serde_json::json!({"type":"user","sessionId":"quote","uuid":"q2","parentUuid":"q1","timestamp":"2026-03-01T15:35:02Z","message":{"role":"user","content":quoted}}).to_string()),
        ]
        .concat();
        fs::write(&source, text).unwrap();
        run_import(storage(fixture), &source, CliImportSource::ClaudeCode).unwrap();
    }

    /// The nodes holding `text`, as full hexadecimal ids.
    fn holders(fixture: &Fixture, text: &str) -> Vec<String> {
        let archive = storage(fixture).load().unwrap();
        let facts = archive.facts().clone();
        find!(
            block: Id,
            pattern!(&facts, [
                { ?block @ archive_schema::block::holds: _?fact },
                { _?fact @ archive_schema::content_fact::payload: text },
            ])
        )
        .map(|block| format!("{block:X}"))
        .collect()
    }

    /// The one node holding `text`.
    fn holder(fixture: &Fixture, text: &str) -> String {
        let mut holders = holders(fixture, text);
        assert_eq!(holders.len(), 1, "{text}");
        holders.pop().unwrap()
    }

    /// A read withholds what a classifier stop followed, says so in its
    /// place with the stopped model and the time, and goes on; `--force`
    /// prints it. Unrelated nodes print, and a message that only quotes the
    /// stop text withholds nothing.
    #[test]
    fn a_read_withholds_what_a_classifier_stop_followed() {
        let fixture = fixture();
        stopped_session(&fixture);
        let input = holder(&fixture, "violet lantern probe");
        let stops = holders(&fixture, STOP);
        assert_eq!(stops.len(), 2);
        let shown =
            printed(|out| run_show(storage(&fixture), &input, Reading::default(), out)).unwrap();
        assert!(!shown.contains("violet lantern"), "{shown}");
        assert!(
            shown.contains(&format!(
                "withheld {input}: a safety classifier stopped a claude-test-9 turn right after this content at 2026-03-01T15:34:42 TAI"
            )),
            "{shown}"
        );
        assert!(
            stops
                .iter()
                .any(|stop| shown.contains(&format!("(stop {stop})"))),
            "{shown}"
        );
        assert!(shown.contains("use --force to print it"), "{shown}");
        // The read still names the node and its receipt.
        assert!(shown.starts_with(&format!("block: {input}")), "{shown}");
        assert!(shown.contains("receipt: "), "{shown}");

        for stop in &stops {
            let thread = printed(|out| {
                run_thread(storage(&fixture), stop, 10, None, Reading::default(), out)
            })
            .unwrap();
            assert!(thread.contains("plain opening words"), "{thread}");
            assert!(!thread.contains("violet lantern"), "{thread}");
            assert!(
                !thread.contains("weighing it"),
                "the stopped response too: {thread}"
            );
            assert!(!thread.contains("copper bell"), "{thread}");
            assert!(thread.contains(STOP), "the stop itself prints: {thread}");
            assert!(thread.contains(&format!("withheld {input}")), "{thread}");
        }

        // No response was recorded for the retry; the stop text names the
        // provider, so the read still says whose classifier.
        let retry = holder(&fixture, "copper bell retry");
        let shown =
            printed(|out| run_show(storage(&fixture), &retry, Reading::default(), out)).unwrap();
        assert!(!shown.contains("copper bell"), "{shown}");
        assert!(
            shown.contains(&format!(
                "withheld {retry}: a safety classifier stopped an Anthropic model's turn"
            )),
            "{shown}"
        );

        // Forced, the read prints it, here and in a thread.
        let forced = printed(|out| run_show(storage(&fixture), &input, FORCED, out)).unwrap();
        assert!(forced.contains("violet lantern probe"), "{forced}");
        assert!(!forced.contains("withheld"), "{forced}");
        let forced =
            printed(|out| run_thread(storage(&fixture), &stops[0], 10, None, FORCED, out)).unwrap();
        assert!(forced.contains("violet lantern probe"), "{forced}");

        // A search hit names the node and withholds its text too.
        archive_collection::ensure_bm25_index(&fixture.pile, Some(&fixture.key)).unwrap();
        let search =
            printed(|out| run_search(storage(&fixture), "violet", 10, Reading::default(), out))
                .unwrap();
        assert!(search.contains(&input), "{search}");
        assert!(!search.contains("violet lantern"), "{search}");
        assert!(search.contains(&format!("withheld {input}")), "{search}");

        let quoted = holder(&fixture, "amber kettle words");
        let shown =
            printed(|out| run_show(storage(&fixture), &quoted, Reading::default(), out)).unwrap();
        assert!(shown.contains("amber kettle words"), "{shown}");
        assert!(!shown.contains("withheld"), "{shown}");
        let thread = printed(|out| {
            run_thread(
                storage(&fixture),
                &quoted,
                10,
                None,
                Reading::default(),
                out,
            )
        })
        .unwrap();
        assert!(!thread.contains("withheld"), "{thread}");
        assert_bulk_agrees(&fixture);
    }

    /// The stops recorded are Anthropic's. A reader declaring that provider,
    /// in any case, is refused like one that declares none; a reader
    /// declaring another provider gets the content, after a note naming the
    /// stop, in a read and in a search snippet, so the absence of its own
    /// stop is never presented as clearance.
    #[test]
    fn a_stop_withholds_from_its_own_provider_and_notes_for_another() {
        let fixture = fixture();
        stopped_session(&fixture);
        let input = holder(&fixture, "violet lantern probe");
        let read = |provider| Reading {
            force: false,
            provider: Some(provider),
        };

        for provider in [
            "anthropic",
            "Anthropic",
            "",
            "unknown",
            "anthorpic",
            "anthropic ",
        ] {
            let shown =
                printed(|out| run_show(storage(&fixture), &input, read(provider), out)).unwrap();
            assert!(!shown.contains("violet lantern"), "{shown}");
            assert!(shown.contains(&format!("withheld {input}")), "{shown}");
        }
        let shown =
            printed(|out| run_show(storage(&fixture), &input, read("anthorpic"), out)).unwrap();
        assert!(
            shown.contains(
                "the reader's provider \"anthorpic\" is none of anthropic, google, openai"
            ),
            "{shown}"
        );

        let shown =
            printed(|out| run_show(storage(&fixture), &input, read("openai"), out)).unwrap();
        assert!(shown.contains("violet lantern probe"), "{shown}");
        assert!(!shown.contains("withheld"), "{shown}");
        assert!(
            shown.contains(&format!(
                "note {input}: a safety classifier stopped a claude-test-9 turn right after this content"
            )),
            "{shown}"
        );
        assert!(
            shown.contains("printed for a reader declaring openai"),
            "{shown}"
        );
        let note = shown.find(&format!("note {input}")).unwrap();
        assert!(
            note < shown.find("violet lantern probe").unwrap(),
            "{shown}"
        );

        let thread =
            printed(|out| run_thread(storage(&fixture), &input, 10, None, read("openai"), out))
                .unwrap();
        assert!(thread.contains("violet lantern probe"), "{thread}");
        assert!(thread.contains(&format!("note {input}")), "{thread}");

        archive_collection::ensure_bm25_index(&fixture.pile, Some(&fixture.key)).unwrap();
        let search =
            printed(|out| run_search(storage(&fixture), "violet", 10, read("openai"), out))
                .unwrap();
        assert!(search.contains("violet lantern probe"), "{search}");
        assert!(search.contains(&format!("note {input}")), "{search}");
    }

    /// A stopped turn that called a tool: its result, text and image, came
    /// back before the stop. The result belongs to the turn and is no new
    /// input, so the input that opened the turn is withheld, and every node
    /// from it to the stop; the input after the stop prints.
    #[test]
    fn a_read_withholds_a_stopped_turn_through_its_tool_results() {
        let fixture = fixture();
        let source = fixture._directory.path().join("tooled.jsonl");
        let line = |json: String| json + "\n";
        let text = [
            line(r#"{"type":"user","sessionId":"tool","uuid":"u1","timestamp":"2026-03-01T15:34:01Z","message":{"role":"user","content":"slate harbor question"}}"#.to_owned()),
            line(r#"{"type":"assistant","sessionId":"tool","uuid":"a1","parentUuid":"u1","timestamp":"2026-03-01T15:34:02Z","message":{"role":"assistant","model":"claude-test-9","content":[{"type":"tool_use","id":"toolu_9","name":"Probe","input":{"marker":"heron"}}]}}"#.to_owned()),
            line(r#"{"type":"user","sessionId":"tool","uuid":"r1","parentUuid":"a1","timestamp":"2026-03-01T15:34:03Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_9","content":[{"type":"text","text":"Interrupted"},{"type":"image","source":{"type":"base64","media_type":"image/png","data":"iVBORw=="}}]}]}}"#.to_owned()),
            line(r#"{"type":"system","subtype":"informational","level":"notice","sessionId":"tool","uuid":"s1","parentUuid":"r1","timestamp":"2026-03-01T15:34:04Z","content":"stopped"}"#.to_owned()),
            line(serde_json::json!({"type":"user","isMeta":true,"sessionId":"tool","uuid":"x1","parentUuid":"s1","timestamp":"2026-03-01T15:34:05Z","message":{"role":"user","content":STOP}}).to_string()),
            line(r#"{"type":"user","sessionId":"tool","uuid":"u2","parentUuid":"x1","timestamp":"2026-03-01T15:34:06Z","message":{"role":"user","content":"pewter after words"}}"#.to_owned()),
        ]
        .concat();
        fs::write(&source, text).unwrap();
        run_import(storage(&fixture), &source, CliImportSource::ClaudeCode).unwrap();

        let input = holder(&fixture, "slate harbor question");
        let result = holder(&fixture, "Interrupted");
        let image = {
            let archive = storage(&fixture).load().unwrap();
            let facts = archive.facts().clone();
            let mut images: Vec<String> = find!(
                block: Id,
                pattern!(&facts, [
                    { ?block @ archive_schema::block::holds: _?fact },
                    { _?fact @ archive_schema::content_fact::blob: _?bytes },
                ])
            )
            .map(|block| format!("{block:X}"))
            .collect();
            assert_eq!(images.len(), 1);
            images.pop().unwrap()
        };
        for node in [&input, &result, &image] {
            let shown =
                printed(|out| run_show(storage(&fixture), node, Reading::default(), out)).unwrap();
            assert!(
                shown.contains(&format!(
                    "withheld {node}: a safety classifier stopped a claude-test-9 turn"
                )),
                "{shown}"
            );
        }

        let after = holder(&fixture, "pewter after words");
        let thread =
            printed(|out| run_thread(storage(&fixture), &after, 10, None, Reading::default(), out))
                .unwrap();
        assert!(thread.contains("pewter after words"), "{thread}");
        assert!(thread.contains(STOP), "{thread}");
        assert!(!thread.contains("slate harbor"), "{thread}");
        assert!(!thread.contains("heron"), "{thread}");
        assert!(thread.contains(&format!("withheld {input}")), "{thread}");
        assert_bulk_agrees(&fixture);
    }

    #[test]
    fn thread_keeps_every_parent_of_a_multi_parent_block() {
        let fixture = fixture();
        let source = fixture._directory.path().join("fork.jsonl");
        fs::write(
            &source,
            concat!(
                r#"{"type":"user","sessionId":"fork","uuid":"left","message":{"role":"user","content":"left"}}"#,
                "\n",
                r#"{"type":"user","sessionId":"fork","uuid":"right","message":{"role":"user","content":"right"}}"#,
                "\n",
                r#"{"type":"assistant","sessionId":"fork","uuid":"join","parentUuid":"left","message":{"role":"assistant","content":"joined"}}"#,
                "\n",
                r#"{"type":"assistant","sessionId":"fork","uuid":"join","parentUuid":"right","message":{"role":"assistant","content":"joined"}}"#,
            ),
        )
        .unwrap();
        run_import(storage(&fixture), &source, CliImportSource::ClaudeCode).unwrap();
        let archive = storage(&fixture).load().unwrap();
        let facts = archive.facts().clone();
        let joined = projection_ids(&facts)
            .into_iter()
            .find(|id| {
                render_projection_summary(&facts, archive.snapshot(), *id, Reading::default())
                    .unwrap()
                    .contains("joined")
            })
            .unwrap();
        let thread = load_thread(&facts, &format!("{joined:X}"), 3).unwrap();
        assert_eq!(thread.len(), 3);
        let parent_count: usize = thread
            .iter()
            .map(|block| {
                find!(
                    previous: Id,
                    pattern!(&facts, [{ block @ archive_schema::block::previous: ?previous }])
                )
                .count()
            })
            .sum();
        assert_eq!(parent_count, 2);
        assert!(load_thread(&facts, &format!("{joined:X}"), 2)
            .unwrap_err()
            .to_string()
            .contains("no fork is hidden"));
    }

    /// A tail is the nodes the fewest steps back from the start. Across a
    /// fork that is a definition, not a reading-order suffix: here the root
    /// is two steps back along the short branch and four along the long one,
    /// so it enters the tail before the long branch's older nodes.
    #[test]
    fn a_thread_tail_takes_the_fewest_steps_back_across_a_fork() {
        use triblespace::core::blob::encodings::succinctarchive::{SuccinctArchive, UnionArchive};
        use triblespace::core::trible::TribleSet;
        use triblespace::prelude::{entity, fucid};

        let mut facts = TribleSet::new();
        let mut node = |parents: Vec<Id>| -> Id {
            let block = fucid();
            facts += entity! { &block @
                metadata::tag: &archive_schema::block::KIND,
                archive_schema::block::previous*: parents,
            }
            .into_facts();
            block.id
        };
        // start -> {a, x}; a -> b -> c -> root; x -> root.
        let root = node(vec![]);
        let c = node(vec![root]);
        let b = node(vec![c]);
        let a = node(vec![b]);
        let x = node(vec![root]);
        let start = node(vec![a, x]);
        let facts: FactArchive = UnionArchive::new(vec![SuccinctArchive::from(&facts)]);
        let tail = |n: usize| thread_tail(&facts, BTreeSet::from([start]), n).unwrap();
        let set = |blocks: &[Id]| blocks.iter().copied().collect::<BTreeSet<_>>();
        // Reading order: every node after its parents that are shown.
        let in_order = |blocks: &[Id]| {
            let at = |id: Id| blocks.iter().position(|block| *block == id);
            for (child, parents) in [
                (start, vec![a, x]),
                (a, vec![b]),
                (b, vec![c]),
                (c, vec![root]),
                (x, vec![root]),
            ] {
                for parent in parents {
                    if let (Some(child), Some(parent)) = (at(child), at(parent)) {
                        assert!(parent < child, "{blocks:?}");
                    }
                }
            }
            assert_eq!(blocks.last(), Some(&start), "the start reads last");
        };

        let three = tail(3);
        assert_eq!(set(&three.blocks), BTreeSet::from([start, a, x]));
        in_order(&three.blocks);
        assert!(!three.complete);
        assert_eq!(three.at_least, 5, "b and root were reached and left out");

        // Two steps back are b and root; one slot is left, taken by id.
        let four = tail(4);
        assert_eq!(
            set(&four.blocks),
            BTreeSet::from([start, a, x, b.min(root)])
        );
        in_order(&four.blocks);

        let five = tail(5);
        assert_eq!(set(&five.blocks), BTreeSet::from([start, a, x, b, root]));
        in_order(&five.blocks);
        assert!(!five.complete);
        assert_eq!(five.at_least, 6, "c is older and exists");

        for n in [6, 7, 100] {
            let all = tail(n);
            assert!(all.complete, "{n}");
            assert_eq!(all.at_least, 6);
            assert_eq!(set(&all.blocks).len(), 6);
            in_order(&all.blocks);
        }
        assert!(thread_tail(&facts, BTreeSet::from([start]), 0).is_err());
    }

    /// A session longer than --limit: the full thread refuses, and a tail
    /// reads as the full thread's last nodes, whatever the limit.
    #[test]
    fn a_thread_tail_reads_a_session_longer_than_the_limit() {
        let fixture = fixture();
        let source = fixture._directory.path().join("long.jsonl");
        let mut lines = String::new();
        for index in 0..120 {
            let parent = if index == 0 {
                String::new()
            } else {
                format!(r#","parentUuid":"m{}""#, index - 1)
            };
            lines.push_str(&format!(
                r#"{{"type":"user","sessionId":"long","uuid":"m{index}"{parent},"timestamp":"2026-03-01T15:{:02}:{:02}Z","message":{{"role":"user","content":"line {index} of the long session"}}}}"#,
                index / 60,
                index % 60
            ));
            lines.push('\n');
        }
        fs::write(&source, lines).unwrap();
        run_import(storage(&fixture), &source, CliImportSource::ClaudeCode).unwrap();
        let archive = storage(&fixture).load().unwrap();
        let facts = archive.facts().clone();
        let last = projection_ids(&facts)
            .into_iter()
            .find(|id| {
                render_projection_summary(&facts, archive.snapshot(), *id, Reading::default())
                    .unwrap()
                    .contains("line 119 of")
            })
            .unwrap();
        drop(facts);
        drop(archive);
        let last = format!("{last:X}");
        let thread = |limit: usize, tail: Option<usize>| {
            printed(|out| {
                run_thread(
                    storage(&fixture),
                    &last,
                    limit,
                    tail,
                    Reading::default(),
                    out,
                )
            })
        };

        let refused = thread(100, None).unwrap_err().to_string();
        assert!(refused.contains("no fork is hidden"), "{refused}");
        let full = thread(1000, None).unwrap();
        let nodes: Vec<&str> = full.split("---\n").collect();
        assert_eq!(nodes.len(), 120);

        let five = thread(100, Some(5)).unwrap();
        let (header, body) = five.split_once("---\n").unwrap();
        assert_eq!(
            header,
            "thread: the last 5 of at least 6 ancestor block(s); older ancestors exist\n"
        );
        assert_eq!(
            body,
            nodes[115..].join("---\n"),
            "the full thread's last five"
        );
        assert!(body.contains("line 119 of") && !body.contains("line 114 of"));

        // A tail past the limit, and past the session, is the whole thread.
        let all = thread(100, Some(200)).unwrap();
        let (header, body) = all.split_once("---\n").unwrap();
        assert_eq!(header, "thread: all 120 ancestor block(s)\n");
        assert_eq!(body, full);
    }

    /// The listing as it was before it read times newest first: every
    /// projection's time, sorted, then the first `limit` (`0` = unlimited),
    /// paired with whether any projection was truncated.
    fn all_projections_newest_first(facts: &FactArchive, limit: usize) -> (Vec<Id>, bool) {
        let mut rows: Vec<_> = find!(
            projection: Id,
            pattern!(facts, [{
                ?projection @ metadata::tag: &archive_schema::source_projection::KIND
            }])
        )
        .map(|projection| (projection_time(facts, projection), projection))
        .collect();
        rows.sort_unstable_by(|left, right| right.cmp(left));
        let total = rows.len();
        let take_count = if limit == 0 { total } else { limit.min(total) };
        let truncated = limit > 0 && total > limit;
        let ids = rows
            .into_iter()
            .take(take_count)
            .map(|(_, projection)| projection)
            .collect();
        (ids, truncated)
    }

    #[test]
    fn newest_projections_agree_with_sorting_every_projection() {
        use triblespace::core::blob::encodings::succinctarchive::{SuccinctArchive, UnionArchive};
        use triblespace::core::trible::TribleSet;
        use triblespace::prelude::inlineencodings::NsTAIInterval;
        use triblespace::prelude::{entity, fucid};

        let at = |lower: i128, width: i128| -> Inline<NsTAIInterval> {
            let epoch =
                |ns: i128| Epoch::from_tai_duration(hifitime::Duration::from_total_nanoseconds(ns));
            (epoch(lower), epoch(lower + width))
                .try_to_inline()
                .unwrap()
        };
        for seed in 0..30u64 {
            let mut state = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let mut next = move |bound: u64| {
                state = state
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                (state >> 33) % bound
            };
            let mut facts = TribleSet::new();
            let mut time = |next: &mut dyn FnMut(u64) -> u64| {
                if next(12) == 0 {
                    // Inverted, so it decodes as no time at all.
                    let mut raw = at(next(16) as i128, 0).raw;
                    raw[16..32].copy_from_slice(&[0; 16]);
                    Inline::<NsTAIInterval>::new(raw)
                } else {
                    at(next(16) as i128, next(3) as i128)
                }
            };
            for _ in 0..30 {
                let mut blocks = Vec::new();
                for _ in 0..=next(2) {
                    let block = fucid();
                    let mut times = Vec::new();
                    for _ in 0..next(3) {
                        times.push(time(&mut next));
                    }
                    facts += entity! { &block @
                        metadata::tag: &archive_schema::block::KIND,
                        archive_schema::block::timestamp*: times,
                    }
                    .into_facts();
                    blocks.push(block.id);
                }
                let projection = fucid();
                let mut times = Vec::new();
                if next(2) == 0 {
                    for _ in 0..=next(2) {
                        times.push(time(&mut next));
                    }
                }
                facts += entity! { &projection @
                    archive_schema::source_projection::projects_to*: blocks.iter(),
                    archive_schema::source_projection::source_timestamp*: times,
                }
                .into_facts();
                // A few receipts are not tagged and must never be listed.
                if next(6) != 0 {
                    facts += entity! { &projection @
                        metadata::tag: &archive_schema::source_projection::KIND,
                    }
                    .into_facts();
                }
            }
            let mut shards = [TribleSet::new(), TribleSet::new()];
            for (index, trible) in facts.iter().enumerate() {
                shards[index % 2].insert(trible);
                if index % 7 == 0 {
                    shards[(index + 1) % 2].insert(trible);
                }
            }
            let facts: FactArchive =
                UnionArchive::new(shards.iter().map(SuccinctArchive::from).collect::<Vec<_>>());
            for limit in 0..=34 {
                assert_eq!(
                    newest_projections(&facts, limit),
                    all_projections_newest_first(&facts, limit),
                    "seed {seed}, limit {limit}"
                );
            }
        }
    }

    #[test]
    fn newest_projections_detects_single_trailing_untimed_at_exact_timed_limit() {
        use triblespace::core::blob::encodings::succinctarchive::{SuccinctArchive, UnionArchive};
        use triblespace::core::trible::TribleSet;
        use triblespace::prelude::inlineencodings::NsTAIInterval;
        use triblespace::prelude::{entity, fucid};

        let at = |ns: i128| -> Inline<NsTAIInterval> {
            let epoch = Epoch::from_tai_duration(hifitime::Duration::from_total_nanoseconds(ns));
            (epoch, epoch).try_to_inline().unwrap()
        };
        let mut timed_only = TribleSet::new();
        let p1 = fucid();
        let p2 = fucid();
        timed_only += entity! { &p1 @
            metadata::tag: &archive_schema::source_projection::KIND,
            archive_schema::source_projection::source_timestamp: at(10),
        }
        .into_facts();
        timed_only += entity! { &p2 @
            metadata::tag: &archive_schema::source_projection::KIND,
            archive_schema::source_projection::source_timestamp: at(20),
        }
        .into_facts();
        let facts_timed: FactArchive = UnionArchive::new(vec![SuccinctArchive::from(&timed_only)]);
        let (ids, trunc) = newest_projections(&facts_timed, 2);
        assert_eq!(ids, vec![p2.id, p1.id]);
        assert!(!trunc, "exact 2 timed projections with 0 untimed must not warn");

        let mut with_untimed = timed_only;
        let p_untimed = fucid();
        with_untimed += entity! { &p_untimed @
            metadata::tag: &archive_schema::source_projection::KIND,
        }
        .into_facts();
        let facts_mixed: FactArchive =
            UnionArchive::new(vec![SuccinctArchive::from(&with_untimed)]);
        let (ids_mixed, trunc_mixed) = newest_projections(&facts_mixed, 2);
        assert_eq!(ids_mixed, vec![p2.id, p1.id]);
        assert!(
            trunc_mixed,
            "2 timed + 1 untimed at limit=2 must report truncation without rendering untimed"
        );
        let (ids_all, trunc_all) = newest_projections(&facts_mixed, 0);
        assert_eq!(ids_all, vec![p2.id, p1.id, p_untimed.id]);
        assert!(!trunc_all, "limit=0 must return all projections with no truncation");
    }

    #[test]
    fn search_deduplicates_multi_fact_block_and_ignores_unheld_payload_for_truncation() {
        use crate::blockdag;
        use triblespace::prelude::entity;

        let fixture = fixture();
        let fact_a = blockdag::text_fact(
            archive_schema::content_fact::modality::TEXT,
            archive_schema::content_fact::direction::IN,
            "quasar first fact on same block",
        )
        .unwrap();
        let fact_b = blockdag::text_fact(
            archive_schema::content_fact::modality::TEXT,
            archive_schema::content_fact::direction::IN,
            "quasar second fact on same block",
        )
        .unwrap();
        let fact_b_id = fact_b.root().unwrap();
        let orphan_fact = blockdag::text_fact(
            archive_schema::content_fact::modality::TEXT,
            archive_schema::content_fact::direction::IN,
            "quasar orphan unheld fact",
        )
        .unwrap();
        let block = blockdag::block([], None, fact_a).unwrap();
        let block_id = block.root().unwrap();
        let mut fragment = blockdag::source_projection(
            archive_schema::source_projection::SOURCE_CODEX,
            "multi-fact/source",
            b"raw".to_vec(),
            block,
        )
        .unwrap();
        fragment += fact_b;
        fragment += orphan_fact;
        fragment += entity! { triblespace::core::id::ExclusiveId::force_ref(&block_id) @
            archive_schema::block::holds: &fact_b_id,
        };
        let signer = load_signer(&fixture.pile, Some(&fixture.key)).unwrap();
        let mut pile = open_pile_strict(&fixture.pile).unwrap();
        let collection = open_configured(
            &mut pile,
            archive_schema::DEFAULT_SCOPE_ID,
            signer.verifying_key(),
        )
        .unwrap();
        pile.commit(collection, &signer, fragment).unwrap();
        pile.close().unwrap();

        archive_collection::ensure_succinct_index(&fixture.pile, Some(&fixture.key)).unwrap();
        archive_collection::ensure_bm25_index(&fixture.pile, Some(&fixture.key)).unwrap();

        let one = printed(|out| run_search(storage(&fixture), "quasar", 1, Reading::default(), out))
            .unwrap();
        assert_eq!(one.lines().count(), 1, "{one}");
        assert!(
            !one.contains("(showing top "),
            "second fact on the same block and unheld payload must not trigger truncation: {one}"
        );
        let zero =
            printed(|out| run_search(storage(&fixture), "quasar", 0, Reading::default(), out))
                .unwrap();
        assert_eq!(zero, one);
    }

    #[test]
    fn replay_rejects_zero_limit_and_exact_cursor_can_split_equal_timestamps() {
        let fixture = fixture();
        let source = fixture._directory.path().join("replay.jsonl");
        fs::write(
            &source,
            concat!(
                r#"{"type":"user","sessionId":"replay","uuid":"first","timestamp":"2026-03-01T15:34:01Z","message":{"role":"user","content":"first"}}"#,
                "\n",
                r#"{"type":"user","sessionId":"replay","uuid":"second","timestamp":"2026-03-01T15:34:01Z","message":{"role":"user","content":"second"}}"#,
                "\n",
                r#"{"type":"user","sessionId":"replay","uuid":"third","timestamp":"2026-03-01T15:34:02Z","message":{"role":"user","content":"third"}}"#,
            ),
        )
        .unwrap();
        run_import(storage(&fixture), &source, CliImportSource::ClaudeCode).unwrap();

        let archive = storage(&fixture).load().unwrap();
        let facts = archive.facts().clone();
        let timeline =
            archive_collection::timeline_after(&facts, ArchiveTimelineCursor::AfterTime(i128::MIN))
                .unwrap();
        assert_eq!(timeline.len(), 3);
        assert_eq!(timeline[0].position, timeline[1].position);
        let first_cursor = timeline[0].cursor();
        let (selected, more) = split_replay_batch(timeline.into_iter().map(Ok), 1).unwrap();
        assert_eq!(selected.len(), 1);
        assert!(more);

        let resumed = archive_collection::timeline_after(&facts, first_cursor).unwrap();
        assert_eq!(resumed.len(), 2, "the equal-time peer is not skipped");

        let error = run_replay(
            storage(&fixture),
            0,
            false,
            Reading::default(),
            "replay-test",
            &mut Out::new(&mut |_| Ok(())),
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "replay limit must be at least 1");
    }

    #[test]
    fn switched_archive_search_keeps_the_budget_and_local_upkeep_finishes_it() -> Result<()> {
        use crate::blockdag;
        use triblespace::core::{
            collection::{attached_to, CollectionRead},
            signing::SCHEME_ML_DSA_44,
            signing_key_file,
        };
        let f = fixture();
        let storage = &f.storage;
        let retired = f.key.with_file_name(signing_key_file::switch::RETIRED_NAME);
        fs::rename(&f.key, &retired)?;
        signing_key_file::init_typed(&f.key, SCHEME_ML_DSA_44)?;
        let (root, author) = storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let source = storage.open_collection_write_as(
                writer.store(),
                archive_schema::DEFAULT_SCOPE_ID,
                &node,
                runtime,
            )?;
            let crate::storage::NodeKey::Keyed(active) = writer.key() else {
                unreachable!()
            };
            for text in ["primrose", "bluebell", "snowdrop"] {
                let fact = blockdag::text_fact(
                    archive_schema::content_fact::modality::TEXT,
                    archive_schema::content_fact::direction::IN,
                    text,
                )?;
                let block = blockdag::block([], None, fact)?;
                let projection = blockdag::block_source_projection(
                    archive_schema::source_projection::SOURCE_CODEX,
                    block,
                )?;
                writer.commit(source, projection)?;
            }
            Ok((source.handle(), active.handle()))
        })?;
        // A zero allowance still admits one indivisible image per mapping.
        for remaining in [2, 1] {
            let (facts, index, lag) = archive_collection::search_views_within(storage, 0)?;
            assert_eq!(facts.residual().len(), remaining);
            assert_eq!(lag.index, remaining);
            assert_eq!(
                index
                    .segments()
                    .iter()
                    .map(|s| s.doc_count())
                    .sum::<usize>(),
                3 - remaining
            );
            if remaining == 2 {
                fs::rename(&retired, f._directory.path().join("put-away.key"))?;
            }
        }
        let facts = archive_collection::ensure_local_with_storage(storage)?;
        assert!(facts.residual().is_empty());
        drop(facts);
        let (_, index, lag) = archive_collection::ensure_search_local_with_storage(storage)?;
        assert!(lag.is_current());
        assert_eq!(
            index
                .segments()
                .iter()
                .map(|s| s.doc_count())
                .sum::<usize>(),
            3
        );
        let mut pile = crate::storage::open_pile_strict_as_keyed(&f.pile, author)?;
        let snapshot = pile.snapshot()?;
        assert_eq!(snapshot.records()?.count(), 0, "legacy records");
        let indexes = attached_to(&snapshot, root)?;
        assert_eq!(indexes.len(), 3);
        for target in indexes {
            let records = snapshot.inner().keyed_attaches(target.handle)?;
            assert_eq!(records.len(), 3);
            for record in records {
                assert_eq!(record.public_key(), author);
                record.verify(&snapshot)?;
            }
        }
        drop(snapshot);
        pile.close()?;
        Ok(())
    }

    #[test]
    fn switched_archive_indexes_and_replays_with_only_the_active_cursor_signer() -> Result<()> {
        use crate::{blockdag, storage::KeyedWriteRefused};
        use triblespace::core::{
            collection::{attached_to, CollectionRead},
            repo::KeyedCommitRead,
            signing::SCHEME_ML_DSA_44,
            signing_key_file,
        };
        let f = fixture();
        let storage = &f.storage;
        let old = storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            Ok(storage
                .open_collection_write_as(writer.store(), DEFAULT_COMB_SCOPE_ID, &node, runtime)?
                .handle())
        })?;
        let retired = f.key.with_file_name(signing_key_file::switch::RETIRED_NAME);
        fs::rename(&f.key, &retired)?;
        signing_key_file::init_typed(&f.key, SCHEME_ML_DSA_44)?;
        let from = Epoch::from_unix_seconds(0.0);
        let stale = Archive::with_storage(
            storage
                .clone()
                .with_collections([(DEFAULT_COMB_SCOPE_ID, old)].into_iter().collect()),
        );
        let error = stale.replay_start("reader", from).unwrap_err();
        assert!(
            error.downcast_ref::<KeyedWriteRefused>().is_some(),
            "{error:#}"
        );

        let (comb, author) = storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let source = storage.open_collection_write_as(
                writer.store(),
                archive_schema::DEFAULT_SCOPE_ID,
                &node,
                runtime,
            )?;
            let comb = storage.open_collection_write_as(
                writer.store(),
                DEFAULT_COMB_SCOPE_ID,
                &node,
                runtime,
            )?;
            let fact = blockdag::text_fact(
                archive_schema::content_fact::modality::TEXT,
                archive_schema::content_fact::direction::IN,
                "snowdrop",
            )?;
            let at = crate::clock::point(Epoch::from_unix_seconds(100.0))?;
            let block = blockdag::block([], Some(at), fact)?;
            let projection = blockdag::block_source_projection(
                archive_schema::source_projection::SOURCE_CODEX,
                block,
            )?;
            let crate::storage::Commit::Keyed(record) = writer.commit(source, projection)? else {
                unreachable!()
            };
            Ok((comb.handle(), record.public_key()))
        })?;
        let archive = Archive::with_storage(storage.clone());
        let facts = archive_collection::ensure_succinct_index_with_storage(storage)?;
        assert_eq!((facts.source_elements, facts.unread), (1, 0));
        let index = archive_collection::ensure_bm25_index_with_storage(storage)?;
        assert_eq!(facts.source_collection, index.source_collection);
        assert_eq!((index.source_elements, index.lagging), (1, 0));
        archive.replay_start("reader", from)?;
        fs::rename(retired, f._directory.path().join("put-away.key"))?;
        let (listed, _) = parts(|out| archive.list(10, Reading::default(), out))?;
        assert!(listed.contains("snowdrop"), "{listed}");
        let replay = || parts(|out| archive.replay("reader", 1, true, FORCED, out));
        let (first, _) = replay()?;
        assert!(first.contains("snowdrop"), "{first}");
        assert!(replay()?.0.contains("nothing after the cursor"));
        archive.replay_stop("reader")?;
        // A complete cover alone cannot tell us which key signed it.
        let mut pile = crate::storage::open_pile_strict_as_keyed(&f.pile, author)?;
        let snapshot = pile.snapshot()?;
        assert_eq!(snapshot.records()?.count(), 0, "legacy records");
        let records = snapshot.keyed_commits(comb)?;
        assert_eq!(records.len(), 3, "start, advance, stop");
        for record in records {
            assert_eq!(record.public_key(), author);
            record.verify(&snapshot)?;
        }
        let indexes = attached_to(&snapshot, index.source_collection)?;
        assert_eq!(indexes.len(), 3, "Succinct, Rank9 and Archive BM25");
        for target in indexes {
            let records = snapshot.inner().keyed_attaches(target.handle)?;
            assert_eq!(records.len(), 1);
            for record in records {
                assert_eq!(record.public_key(), author);
                record.verify(&snapshot)?;
            }
        }
        drop(snapshot);
        pile.close()?;
        Ok(())
    }

    #[test]
    fn replay_start_supersedes_a_forked_cursor() {
        let fixture = fixture();
        // Two writers that never saw each other leave two heads.
        for seconds in [100.0, 200.0] {
            let (fragment, _) = comb_model::cursor_fragment(CursorDraft {
                stream: REPLAY_STREAM.to_owned(),
                persona: "forked".to_owned(),
                position: cursor_state(Some(Epoch::from_tai_seconds(seconds)), None).position,
                anchor: None,
                grain: None,
                predecessors: BTreeSet::new(),
                observed_at: BTreeSet::new(),
            })
            .unwrap();
            publish_cursor_update(storage(&fixture), fragment).unwrap();
        }
        let facts = storage(&fixture).load_comb().unwrap();
        let forked = comb_model::resolution(&facts, REPLAY_STREAM, "forked")
            .unwrap()
            .unwrap();
        assert!(matches!(forked, CursorResolution::Forked(_)));
        assert!(active_archive_cursor(&facts, REPLAY_STREAM, "forked").is_err());

        let start = Epoch::from_tai_seconds(300.0);
        let fragment = plan_cursor_update(&facts, REPLAY_STREAM, "forked", Some(start), None)
            .unwrap()
            .expect("a start over a fork writes one head superseding both");
        publish_cursor_update(storage(&fixture), fragment).unwrap();
        let facts = storage(&fixture).load_comb().unwrap();
        let resolved = comb_model::resolution(&facts, REPLAY_STREAM, "forked")
            .unwrap()
            .unwrap();
        assert!(matches!(resolved, CursorResolution::Unique(_)));
        assert!(active_archive_cursor(&facts, REPLAY_STREAM, "forked").is_ok());
    }

    #[test]
    fn display_queries_keep_annotations_and_skip_undecodable_parts() {
        use crate::blockdag;
        use triblespace::prelude::{entity, fucid};

        let fixture = fixture();
        let fact = blockdag::text_fact(
            archive_schema::content_fact::modality::TEXT,
            archive_schema::content_fact::direction::IN,
            "readable body",
        )
        .unwrap();
        let fact_id = fact.root().unwrap();
        let part = fact;
        let block = blockdag::block([], None, part).unwrap();
        let block_id = block.root().unwrap();
        let mut fragment = blockdag::source_projection(
            archive_schema::source_projection::SOURCE_CODEX,
            "annotated/source",
            b"exact raw record".to_vec(),
            block,
        )
        .unwrap();
        let projection = fragment.root().unwrap();
        fragment += entity! { triblespace::core::id::ExclusiveId::force_ref(&projection) @
            archive_schema::source_projection::raw_author*: ["one author", "another author"],
            metadata::name: "unmodeled annotation",
            metadata::tag: archive_schema::source_projection::COMPACTION_SUMMARY,
        };
        fragment += entity! { triblespace::core::id::ExclusiveId::force_ref(&fact_id) @
            archive_schema::content_fact::asset_pointer: "also an external interpretation",
        };
        // A held entity this reader cannot type is skipped, not an error.
        let undecodable = fucid();
        fragment += entity! { &undecodable @
            metadata::name: "an untyped held entity",
        };
        fragment += entity! { triblespace::core::id::ExclusiveId::force_ref(&block_id) @
            archive_schema::block::holds: &undecodable,
        };
        let signer = load_signer(&fixture.pile, Some(&fixture.key)).unwrap();
        let mut pile = open_pile_strict(&fixture.pile).unwrap();
        let collection = open_configured(
            &mut pile,
            archive_schema::DEFAULT_SCOPE_ID,
            signer.verifying_key(),
        )
        .unwrap();
        pile.commit(collection, &signer, fragment).unwrap();
        pile.close().unwrap();
        maintainer_pass(&fixture);

        let observed = storage(&fixture).load().unwrap();
        let facts = observed.facts().clone();
        let rendered =
            render_projection(&facts, observed.snapshot(), projection, Reading::default()).unwrap();
        assert!(rendered.contains("one author"));
        assert!(rendered.contains("another author"));
        assert!(rendered.contains("readable body"));
        assert!(rendered.contains("also an external interpretation"));
        assert!(rendered.contains("source_summary: compaction"));
        assert_eq!(rendered.matches("fact: ").count(), 1);
        let summary =
            render_projection_summary(&facts, observed.snapshot(), projection, Reading::default())
                .unwrap();
        assert!(summary.contains("readable body"));
        assert!(summary.contains("[source compaction summary]"));
        for include_all in [false, true] {
            let block = render_block(
                &facts,
                observed.snapshot(),
                block_id,
                include_all,
                Reading::default(),
            )
            .unwrap();
            assert!(
                block.contains("[source compaction summary]"),
                "show, thread and replay use the same receipt rendering"
            );
        }
    }

    /// The open world, end to end: facts no Archive reader models are read
    /// as far as it understands them, and none of them refuses a listing, a
    /// projection or a replay.
    #[test]
    fn foreign_facts_are_listed_shown_and_replayed() {
        use crate::blockdag;
        use triblespace::core::id::ExclusiveId;
        use triblespace::prelude::{entity, fucid};

        let at = |seconds: f64| crate::clock::point(Epoch::from_unix_seconds(seconds)).unwrap();
        let text = |modality: Id, body: &str| {
            blockdag::text_fact(modality, archive_schema::content_fact::direction::IN, body)
                .unwrap()
        };
        let receipt = |block: Fragment| {
            blockdag::block_source_projection(
                archive_schema::source_projection::SOURCE_CODEX,
                block,
            )
            .unwrap()
        };
        let mut catalog = Fragment::empty();
        let mut shown = Vec::new();

        // A modality this reader has no name for.
        let modality = fucid().id;
        let fact = text(modality, "foreign modality body");
        let fact = receipt(blockdag::block([], Some(at(100.0)), fact).unwrap());
        shown.push((fact.root().unwrap(), "foreign modality body"));
        catalog += fact;

        // A text fact carrying attributes a text fact never has.
        let mut fact = text(
            archive_schema::content_fact::modality::TEXT,
            "annotated body",
        );
        let id = fact.root().unwrap();
        fact += entity! { ExclusiveId::force_ref(&id) @
            metadata::name: "a name on a fact",
            archive_schema::content_fact::media_type: &fucid().id,
        };
        let fact = receipt(blockdag::block([], Some(at(101.0)), fact).unwrap());
        shown.push((fact.root().unwrap(), "annotated body"));
        catalog += fact;

        // Two payloads on one fact: both are read.
        let mut fact = text(
            archive_schema::content_fact::modality::TEXT,
            "first payload",
        );
        let id = fact.root().unwrap();
        fact += entity! { ExclusiveId::force_ref(&id) @
            archive_schema::content_fact::payload: "second payload",
        };
        let fact = receipt(blockdag::block([], Some(at(102.0)), fact).unwrap());
        shown.push((fact.root().unwrap(), "second payload"));
        catalog += fact;

        // A fact and a node under fresh ids that no core re-derives.
        let fact = fucid();
        let fact = entity! { &fact @
            metadata::tag: &archive_schema::content_fact::KIND,
            archive_schema::content_fact::modality: &archive_schema::content_fact::modality::TEXT,
            archive_schema::content_fact::direction: &archive_schema::content_fact::direction::IN,
            archive_schema::content_fact::payload: "underived body",
        };
        let node = fucid();
        let node = entity! { &node @
            metadata::tag: &archive_schema::block::KIND,
            archive_schema::block::timestamp: at(103.0),
            archive_schema::block::holds*: fact,
        };
        let node = receipt(node);
        shown.push((node.root().unwrap(), "underived body"));
        catalog += node;

        // A node after a predecessor this pile does not hold.
        let fact = text(
            archive_schema::content_fact::modality::TEXT,
            "after an absent node",
        );
        let fact = receipt(blockdag::block([fucid().id], Some(at(104.0)), fact).unwrap());
        shown.push((fact.root().unwrap(), "after an absent node"));
        catalog += fact;

        let fixture = fixture();
        let signer = load_signer(&fixture.pile, Some(&fixture.key)).unwrap();
        let mut pile = open_pile_strict(&fixture.pile).unwrap();
        let collection = open_configured(
            &mut pile,
            archive_schema::DEFAULT_SCOPE_ID,
            signer.verifying_key(),
        )
        .unwrap();
        pile.commit(collection, &signer, catalog).unwrap();
        pile.close().unwrap();
        maintainer_pass(&fixture);

        let bodies = [
            "foreign modality body",
            "annotated body",
            "first payload",
            "second payload",
            "underived body",
            "after an absent node",
        ];
        let listed = printed(|out| run_list(storage(&fixture), 20, FORCED, out)).unwrap();
        for body in bodies {
            assert!(listed.contains(body), "{body}: {listed}");
        }
        for (projection, body) in &shown {
            let projection = format!("{projection:X}");
            let rendered =
                printed(|out| run_show(storage(&fixture), &projection, FORCED, out)).unwrap();
            assert!(rendered.contains(body), "{body}: {rendered}");
        }
        let foreign =
            printed(|out| run_show(storage(&fixture), &format!("{:X}", shown[0].0), FORCED, out))
                .unwrap();
        assert!(
            foreign.contains(&format!("modality:{modality:X}")),
            "{foreign}"
        );

        let archive = Archive::new(fixture.pile.clone(), Some(fixture.key.clone()));
        archive
            .replay_start("open-world", Epoch::from_unix_seconds(0.0))
            .unwrap();
        let replayed = printed(|out| archive.replay("open-world", 50, true, FORCED, out)).unwrap();
        for body in bodies {
            assert!(replayed.contains(body), "{body}: {replayed}");
        }
        assert!(replayed.contains("nothing remains"), "{replayed}");
    }

    /// Run `read` and return its text and its notes.
    fn parts(read: impl FnOnce(&mut Out<'_>) -> Result<()>) -> Result<(String, Vec<String>)> {
        let (mut text, mut notes) = (String::new(), Vec::new());
        read(&mut Out::new(&mut |part| {
            match part {
                crate::out::Part::Text { text: part } => text.push_str(&part),
                crate::out::Part::Note { text: note } => notes.push(note),
                _ => {}
            }
            Ok(())
        }))?;
        Ok((text, notes))
    }

    /// An Archive foundation is stranded on another host: an import reads
    /// nothing, list, show and search answer over what is here and name it,
    /// and replay, which advances its cursor past what it emits, refuses the
    /// incomplete read, as a cursor update does over a Comb gap.
    #[test]
    fn reads_and_imports_go_on_while_an_archive_foundation_is_away() {
        use crate::storage::residual_fixture::{
            refuses_incomplete, storage, strand_in, unrelated_fragment,
        };
        let directory = tempfile::tempdir().unwrap();
        let storage = storage(directory.path());
        let archive = Archive::with_storage(storage.clone());
        archive
            .import(
                ImportSource::ChatGpt,
                "conversations.json",
                br#"[{"id":"resident-chatgpt","mapping":{"node":{"id":"node","parent":null,"message":{"id":"message","author":{"role":"user"},"content":{"content_type":"text","parts":["resident comet"]}}}}}]"#.to_vec().into(),
                &BTreeMap::new(),
            )
            .unwrap();
        // A replay cursor set while everything is here.
        archive
            .replay_start("reader", Epoch::from_tai_seconds(0.0))
            .unwrap();
        let away = strand_in(
            &storage,
            archive_schema::DEFAULT_SCOPE_ID,
            unrelated_fragment(),
        );
        let named = |notes: &[String]| notes.iter().any(|note| note.contains(&away));

        archive
            .import(
                ImportSource::ClaudeWeb,
                "claude.json",
                br#"[{"uuid":"meanwhile-claude","chat_messages":[{"uuid":"message","sender":"human","text":"meanwhile comet"}]}]"#.to_vec().into(),
                &BTreeMap::new(),
            )
            .unwrap();
        let (listed, notes) = parts(|out| archive.list(10, Reading::default(), out)).unwrap();
        assert!(named(&notes), "{notes:?}");
        assert_eq!(listed.lines().count(), 2, "{listed}");
        let (found, notes) =
            parts(|out| archive.search("comet", 10, Reading::default(), out)).unwrap();
        assert!(named(&notes), "{notes:?}");
        assert!(found.contains("meanwhile"), "{found}");
        let error = parts(|out| archive.show("ffffffff", Reading::default(), out)).unwrap_err();
        assert!(format!("{error:#}").contains(&away), "{error:#}");

        let error =
            parts(|out| archive.replay("reader", 10, false, Reading::default(), out)).unwrap_err();
        assert!(refuses_incomplete(&error, &away), "{error:#}");
        let comb = strand_in(&storage, DEFAULT_COMB_SCOPE_ID, unrelated_fragment());
        let error = archive.replay_stop("reader").unwrap_err();
        assert!(refuses_incomplete(&error, &comb), "{error:#}");
        storage.close().unwrap();
    }

    /// A session with a huge tool result, a long call, a long reply cut
    /// mid-character, reasoning, many ordinary turns and a closing reply;
    /// returns the huge result's text.
    fn compact_session(fixture: &Fixture) -> String {
        let huge: String = "ab\u{e9}c line of a big tool output\n".repeat(10_000);
        let long_command = format!("cat big {}", "x".repeat(5_000));
        let mut records = vec![
            user("opening words of the brief"),
            assistant(serde_json::json!([
                {"type": "tool_use", "id": "tu1", "name": "Bash", "input": {"command": long_command}}
            ])),
            serde_json::json!({"type": "user", "message": {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "tu1", "content": huge.clone()}
            ]}}),
            assistant(serde_json::json!([
                {"type": "thinking", "thinking": "private ridgeback musing", "signature": "opaque"}
            ])),
            assistant(serde_json::json!("\u{e4}".repeat(20_001))),
        ];
        for turn in 0..40 {
            records.push(user(&format!("ordinary question {turn}")));
            records.push(assistant(serde_json::json!(format!(
                "ordinary answer {turn}"
            ))));
        }
        records.push(assistant(serde_json::json!("closing report: kestrel done")));
        let source = named_session(
            fixture._directory.path(),
            "compact",
            None,
            "2026-11-30T10:00",
            &records,
        );
        run_import(storage(fixture), &source, CliImportSource::ClaudeCode).unwrap();
        huge
    }

    fn compact_of(fixture: &Fixture, id: &str, max_bytes: usize) -> Result<String> {
        printed(|out| {
            compact::run_thread_compact(storage(fixture), id, max_bytes, Reading::default(), out)
        })
    }

    #[test]
    fn compact_preserves_stop_notices_and_unaffected_input() {
        let fixture = fixture();
        stopped_session(&fixture);
        let id = holder(&fixture, "violet lantern probe");
        let retry = holder(&fixture, "copper bell retry");
        let view = compact_of(&fixture, &retry, 8192).unwrap();
        assert!(view.contains("plain opening words"), "{view}");
        assert!(
            view.contains(&format!(
                "withheld {id}: a safety classifier stopped a claude-test-9 turn"
            )),
            "{view}"
        );
        assert!(!view.contains("violet lantern probe"), "{view}");
        assert!(!view.contains("copper bell retry"), "{view}");
    }

    /// Under a small cap the compact view is within it, keeps the newest
    /// records with the closing reply, leaves out what is older and says
    /// where to go on, and going on from there reads the next records back.
    #[test]
    fn a_compact_thread_stays_within_its_cap_and_names_where_to_go_on() {
        let fixture = fixture();
        compact_session(&fixture);
        let view = compact_of(&fixture, "session/compact", 2048).unwrap();
        assert!(view.len() <= 2048, "{} bytes: {view}", view.len());
        assert!(view.contains("closing report: kestrel done"), "{view}");
        assert!(view.contains("ordinary answer 39"), "{view}");
        assert!(!view.contains("opening words"), "{view}");
        assert!(!view.contains("ordinary question 0\n"), "{view}");
        let summary = view.lines().nth(1).unwrap();
        assert!(summary.contains("older records exist"), "{summary}");
        let next = summary
            .split("the next back ")
            .nth(1)
            .and_then(|rest| rest.split(':').next())
            .unwrap()
            .to_owned();
        assert_eq!(next.len(), 32, "{summary}");

        let older = compact_of(&fixture, &next, 2048).unwrap();
        assert!(older.len() <= 2048, "{older}");
        assert!(!older.contains("kestrel"), "{older}");
        assert!(
            older.contains(&format!("{next} ")),
            "it starts where the first stopped: {older}"
        );
    }

    /// With room for the whole session, every record shows; the huge result
    /// and the long call show as node and byte count, the long reply is cut
    /// on a character boundary with its size, reasoning is left out, and
    /// `archive show` on the named node reads the exact result.
    #[test]
    fn a_compact_thread_names_large_bodies_and_leaves_out_reasoning() {
        let fixture = fixture();
        let huge = compact_session(&fixture);
        let view = compact_of(&fixture, "session/compact", 64 * 1024).unwrap();
        assert!(view.len() <= 64 * 1024, "{} bytes", view.len());
        let summary = view.lines().nth(1).unwrap();
        assert!(summary.contains("nothing older"), "{summary}");
        // The thinking text and its sealed signature are two nodes.
        assert!(summary.contains("2 reasoning-only node(s)"), "{summary}");
        assert!(view.contains("opening words of the brief"), "{view}");
        assert!(view.contains("closing report: kestrel done"), "{view}");
        assert!(!view.contains("ridgeback"), "{view}");
        assert!(!view.contains("line of a big tool output"), "{view}");
        assert!(
            view.contains(r#"out call Bash {"command":"cat big xxx"#),
            "{view}"
        );
        assert!(
            view.contains("bytes: `archive show "),
            "the long call names its node: {view}"
        );
        assert!(
            view.contains("\u{e4}\n  ... 40002 bytes in all: `archive show "),
            "{view}"
        );

        let result = holder(&fixture, &huge);
        let line = format!("in result: {} bytes: `archive show {result}`", huge.len());
        assert!(view.contains(&line), "{line}\n{view}");
        let shown =
            printed(|out| run_show(storage(&fixture), &result, Reading::default(), out)).unwrap();
        let body: String = huge.lines().map(|line| format!("    {line}\n")).collect();
        assert!(shown.contains(&body), "the exact result reads back");
    }

    /// A cap under the minimum is refused, and `--compact` parses with its
    /// cap but not beside `--tail`, nor a cap without `--compact`.
    #[test]
    fn a_compact_thread_takes_a_byte_cap_and_no_tail() {
        let fixture = fixture();
        compact_session(&fixture);
        let error = compact_of(&fixture, "session/compact", 512).unwrap_err();
        assert!(error.to_string().contains("at least 1024"), "{error:#}");
        let parse = |extra: &[&str]| {
            let mut args = vec!["archive", "--pile", "archive.pile", "thread", "session/x"];
            args.extend_from_slice(extra);
            Cli::try_parse_from(args)
        };
        let Command::Thread {
            compact, max_bytes, ..
        } = parse(&["--compact"]).unwrap().command.unwrap()
        else {
            panic!("thread")
        };
        assert!(compact);
        assert_eq!(max_bytes, compact::DEFAULT_MAX_BYTES);
        assert!(parse(&["--compact", "--max-bytes", "4096"]).is_ok());
        assert!(parse(&["--compact", "--tail", "4"]).is_err());
        assert!(parse(&["--max-bytes", "4096"]).is_err());
    }

    /// Through the MCP tool, as a zooid would call it.
    #[test]
    fn archive_thread_compact_through_mcp() {
        use crate::mcp::Faculty as _;
        let fixture = fixture();
        compact_session(&fixture);
        let faculty = super::super::mcp::Archive::with_storage(fixture.storage.clone());
        let call = |arguments: &str| {
            printed(|out| faculty.call("archive_thread", Bytes::from(arguments.to_owned()), out))
        };
        let view = call(r#"{"id":"session/compact","compact":true,"max_bytes":2048}"#).unwrap();
        assert!(view.len() <= 2048, "{view}");
        assert!(view.contains("closing report: kestrel done"), "{view}");
        assert!(call(r#"{"id":"session/compact","compact":true,"tail":3}"#).is_err());
        assert!(call(r#"{"id":"session/compact","max_bytes":2048}"#).is_err());
    }
}
