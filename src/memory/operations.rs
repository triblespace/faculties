//! Resident Memory operations over frozen maintained views. No argv, host input
//! expansion, ambient persona, or temporary image files live in this module.
//! The shared memory_cover module remains the sole recollection algorithm.

use crate::memory_cover::CoverReport;
#[cfg(test)]
use crate::memory_cover::DEFAULT_SIM_THRESHOLD;
use crate::out::Out;
#[cfg(test)]
use crate::storage::FactRead;
use triblespace::core::collection::succinctarchive_union::raw_to_rank9;
use triblespace::core::collection::succinctarchive_union::simple_to_succinct;

#[derive(Clone, Debug)]
pub struct Memory {
    storage: crate::storage::Storage,
}

/// BM25 still scores the least summary handle, as ordinary Memory recall
/// does. Alternatives are identities, not additional scored documents.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct SearchHit {
    pub chunk: String,
    pub score: f32,
    pub summary: String,
    pub scored_summary: String,
    pub summary_handles: Vec<String>,
    pub open: crate::search::OpenTarget,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CreatedMemory {
    pub id: Id,
    pub start: Epoch,
    pub end: Epoch,
}
impl CreatedMemory {
    pub fn emit(&self, out: &mut Out<'_>) -> Result<()> {
        out.line(format!(
            "range: {}",
            format_time_range(self.start, self.end)
        ))?;
        out.line(format!("id: {:x}", self.id))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct RespanReceipt {
    pub memory: CreatedMemory,
    pub previous: Id,
    pub previous_range: String,
}
impl RespanReceipt {
    pub fn emit(&self, out: &mut Out<'_>) -> Result<()> {
        self.memory.emit(out)?;
        out.line(format!(
            "  the same memory as {:x} ({}), which stands aside",
            self.previous, self.previous_range
        ))
    }
}

/// What `memory correct` writes in the register for one original.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CorrectionAction<'a> {
    /// A new memory, at the original's exact span, stands in its place.
    Replace(&'a str),
    /// Nothing stands in its place.
    Withdraw,
    /// The original itself stands again.
    Restore,
}

/// What `memory correct` did.
#[derive(Clone, Debug, PartialEq)]
pub struct CorrectionReceipt {
    /// The original the record corrects.
    pub of: Id,
    /// The correction record.
    pub record: Id,
    /// The replacement memory a `Replace` wrote.
    pub replacement: Option<CreatedMemory>,
    pub restored: bool,
    /// The records it follows: the heads it saw. More than one settles a conflict.
    pub after: Vec<Id>,
}
impl CorrectionReceipt {
    pub fn emit(&self, out: &mut Out<'_>) -> Result<()> {
        if let Some(memory) = &self.replacement {
            memory.emit(out)?;
            out.line(format!(
                "  stands in the place of {:x} in recall (record {:x}); the original stays readable by id",
                self.of, self.record
            ))?;
        } else if self.restored {
            out.line(format!(
                "restored {:x} to recall (record {:x})",
                self.of, self.record
            ))?;
        } else {
            out.line(format!(
                "withdrew {:x} from recall (record {:x}); it stays readable by id",
                self.of, self.record
            ))?;
        }
        if self.after.len() > 1 {
            out.line(format!(
                "  settles a conflict of {} corrections: {}",
                self.after.len(),
                self.after
                    .iter()
                    .map(|id| format!("{id:x}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ))?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ChurnOptions {
    pub budget_chars: usize,
    pub steps: usize,
    pub step_units: i128,
}
impl Default for ChurnOptions {
    fn default() -> Self {
        Self {
            budget_chars: 800_000,
            steps: 160,
            step_units: 1,
        }
    }
}

impl Memory {
    /// Pile/key paths belong to the trusted launcher, never an MCP tool caller.
    pub fn new(pile: PathBuf, key: Option<PathBuf>) -> Self {
        Self::with_storage(crate::storage::Storage::new(pile, key))
    }
    pub fn with_storage(storage: crate::storage::Storage) -> Self {
        Self { storage }
    }
    fn with_operation<T>(
        &self,
        operation: impl FnOnce(MemoryStorage<'_>) -> Result<T>,
    ) -> Result<T> {
        self.storage
            .scope(|storage| operation(MemoryStorage { storage }))
    }

    /// An id/alias prefix or a temporal range is a domain selector, not argv.
    pub fn show(&self, selector: &str, out: &mut Out<'_>) -> Result<()> {
        self.show_many(&[selector.to_owned()], out)
    }
    /// One exact entity's selected text reading, without terminal framing.
    /// As ordinary recall does, choose the least typed summary handle. Extra
    /// readings are alternatives, not a cardinality error. Images are not text.
    pub fn raw(&self, id: Id, out: &mut Out<'_>) -> Result<()> {
        self.with_operation(|storage| {
            let (loaded, unread) = storage.load_read()?;
            note_unread(out, &unread)?;
            let handle = chunk_summary_handle(&loaded.memory.facts, id)
                .with_context(|| format!("memory {id:x} has no text summary"))?;
            let summary: View<str> = loaded
                .memory
                .reader
                .get(handle)
                .context("read raw Memory summary")?;
            out.text(summary.as_ref())
        })
    }
    /// All selectors resolve against one frozen Memory view; retain input order.
    ///
    /// A lookup names what it holds, so it answers from the foundations this
    /// observation could read and says how many it could not, in a note
    /// beside the answer that every frontend delivers, rather than
    /// refusing the whole view for one absent member (JP, 2026-11-03: a
    /// preview may show a failure, a dependent calculation must refuse, and
    /// neither may claim completeness it does not have).
    pub fn show_many(&self, selectors: &[String], out: &mut Out<'_>) -> Result<()> {
        self.with_operation(|storage| {
            let (loaded, unread) = storage.load_read()?;
            note_unread(out, &unread)?;
            for (index, raw) in selectors.iter().enumerate() {
                let id = if raw.contains("..") {
                    let (start, end) = parse_time_range(raw)?;
                    find_chunk_by_time_range(&loaded.memory.facts, start, end)
                        .ok_or_else(|| anyhow!("no memory covers range {raw}"))?
                } else {
                    resolve_chunk_id(&loaded, raw)
                        .map_err(|error| invalid_memory_id_error(raw, error))?
                };
                if index != 0 {
                    out.line("")?;
                }
                print_chunk(&loaded.memory.reader, &loaded.memory.facts, id, out)?;
            }
            Ok(())
        })
    }
    pub fn turn(&self, turn: &str, out: &mut Out<'_>) -> Result<()> {
        self.with_operation(|storage| {
            let (loaded, unread) = storage.load_read()?;
            note_unread(out, &unread)?;
            print_turn_facets(&loaded.memory.reader, &loaded.memory.facts, turn, out)
        })
    }
    pub fn meta(&self, selector: &str, out: &mut Out<'_>) -> Result<()> {
        self.with_operation(|storage| meta(storage, selector, out))
    }
    pub fn provenance(&self, id: &str, out: &mut Out<'_>) -> Result<()> {
        self.with_operation(|storage| provenance(storage, id, out))
    }
    pub fn search(&self, query: &str, out: &mut Out<'_>) -> Result<()> {
        self.search_limited(query, false, DEFAULT_SEARCH_LIMIT, out)
    }
    pub fn search_with(&self, query: &str, literal: bool, out: &mut Out<'_>) -> Result<()> {
        self.search_limited(query, literal, DEFAULT_SEARCH_LIMIT, out)
    }
    pub fn search_limited(
        &self,
        query: &str,
        literal: bool,
        limit: usize,
        out: &mut Out<'_>,
    ) -> Result<()> {
        self.with_operation(|storage| search(storage, query, literal, limit, out))
    }
    pub fn search_hits(&self, query: &str) -> Result<crate::search::SourceRead<SearchHit>> {
        self.with_operation(|storage| search_hits(storage, query))
    }
    /// Register Memory's Word and Trigram BM25 covers over `ctx::summary` and
    /// bring them up to date over what the pile holds; later Memory commits
    /// keep them current via `ensure_downstream`.
    pub fn index(&self) -> Result<[usize; 2]> {
        self.storage.scope(super::index::index)
    }
    /// Rank chunks by meaning (see [`similar`]), binding the WeMM model the
    /// environment names, as the resident maintainer embeds the query
    /// (`crate::wemm::resident`): this process binds no model.
    #[cfg(feature = "wemm")]
    pub fn similar(&self, query: &str, out: &mut Out<'_>) -> Result<()> {
        self.similar_limited(query, DEFAULT_SIMILAR_LIMIT, out)
    }
    /// [`Self::similar`] with an explicit row cap (`0` means unlimited).
    #[cfg(feature = "wemm")]
    pub fn similar_limited(&self, query: &str, limit: usize, out: &mut Out<'_>) -> Result<()> {
        if query.is_empty() {
            bail!("memory similar requires a query");
        }
        let asked =
            crate::wemm::Asked::text(&self.storage, query, crate::wemm::resident::SIMILAR_WAIT)?;
        self.with_operation(|storage| {
            similar(
                storage,
                crate::wemm::Scorer::Asked(&asked),
                query,
                limit,
                out,
            )
        })
    }
    /// [`Self::similar`] with a model already bound in this process.
    #[cfg(feature = "wemm")]
    pub fn similar_with(
        &self,
        session: &crate::wemm::Session,
        query: &str,
        out: &mut Out<'_>,
    ) -> Result<()> {
        self.similar_with_limited(session, query, DEFAULT_SIMILAR_LIMIT, out)
    }
    /// [`Self::similar_with`] with an explicit row cap (`0` means unlimited).
    #[cfg(feature = "wemm")]
    pub fn similar_with_limited(
        &self,
        session: &crate::wemm::Session,
        query: &str,
        limit: usize,
        out: &mut Out<'_>,
    ) -> Result<()> {
        self.with_operation(|storage| {
            similar(
                storage,
                crate::wemm::Scorer::Bound(session),
                query,
                limit,
                out,
            )
        })
    }
    #[cfg(not(feature = "wemm"))]
    pub fn similar(&self, _query: &str, _out: &mut Out<'_>) -> Result<()> {
        crate::wemm_unavailable()
    }
    #[cfg(not(feature = "wemm"))]
    pub fn similar_limited(&self, _query: &str, _limit: usize, _out: &mut Out<'_>) -> Result<()> {
        crate::wemm_unavailable()
    }
    /// Derive the WeMM rows the journal's prose and images are missing, with
    /// a model already bound: what `faculties maintain` runs whenever the
    /// pile grows. Writing a memory never embeds.
    #[cfg(feature = "wemm")]
    pub fn derive_wemm(&self, session: &crate::wemm::Session) -> Result<crate::wemm::Derived> {
        session.derive_scope(&self.storage, MEMORY_SCOPE_ID, &content_attributes())
    }
    /// `memory correct <id>`: write the next record of `<id>`'s correction
    /// register, following its current heads. A replacement is an ordinary
    /// memory written at the exact span recall shows the original at, so it
    /// takes the original's place; the original stays in the journal.
    /// Naming a chunk that a correction presents corrects its original.
    pub fn correct(
        &self,
        selector: &str,
        action: CorrectionAction<'_>,
        writer: Option<&str>,
    ) -> Result<CorrectionReceipt> {
        if action == CorrectionAction::Replace("") {
            bail!("a correction needs its words: memory correct <id> <text>");
        }
        self.with_operation(|storage| {
            let author = writer
                .map(|writer| crate::relations::operations::resolve_writer(storage.storage, writer))
                .transpose()
                .context("resolve the correction's writer")?;
            let loaded = storage.load()?;
            let space = &loaded.memory.facts;
            // A register belongs to a memory, whatever coordinates it was
            // named at: its respan root. A replacement names its original.
            let named = crate::memory_cover::respan_root(space, resolve_chunk_id(&loaded, selector)?);
            let originals: BTreeSet<Id> = find!(
                of: Id,
                pattern!(space, [{
                    _?record @ metadata::tag: &crate::schemas::memory::KIND_CORRECTION,
                    crate::schemas::memory::correction::presents: named,
                    crate::schemas::memory::correction::of: ?of,
                }])
            )
            .map(|of| crate::memory_cover::respan_root(space, of))
            .filter(|of| *of != named)
            .collect();
            let of = match originals.len() {
                0 => named,
                1 => *originals.first().expect("one original"),
                _ => bail!(
                    "memory {named:x} stands in for several originals ({}); name the one to correct",
                    originals
                        .iter()
                        .map(|id| format!("{id:x}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            };
            let heads = crate::memory_cover::correction_heads(space, of);
            let mut fragment = Fragment::empty();
            let mut replacement = None;
            let presents = match action {
                CorrectionAction::Replace(text) => {
                    let standing = crate::memory_cover::standing_respan(space, of);
                    let (Some(start_at), Some(end_at)) =
                        (chunk_start_at(space, standing), chunk_end_at(space, standing))
                    else {
                        bail!("memory {of:x} has no span to stand in");
                    };
                    let (chunk, id) = memory_model::chunk_fragment(memory_model::ChunkDraft {
                        content: memory_model::ChunkDraftContent::Text(text.to_owned()),
                        start_at,
                        end_at,
                        tags: BTreeSet::new(),
                        references: resolve_hard_references(&loaded, text)?,
                        about_exec_result: None,
                        about_archive_message: None,
                        observed_at: BTreeSet::from([clock::point(clock::now()?)?]),
                        aliases: BTreeSet::new(),
                        corrects: Some(of),
                    })?;
                    fragment += chunk;
                    if let Some(author) = author {
                        fragment += memory_model::author_fragment(id, author);
                    }
                    replacement = Some(CreatedMemory {
                        id,
                        start: epoch_from_interval(start_at),
                        end: epoch_end_from_interval(end_at),
                    });
                    Some(id)
                }
                CorrectionAction::Withdraw => None,
                CorrectionAction::Restore => {
                    if heads.is_empty() {
                        bail!("memory {of:x} has no correction to undo");
                    }
                    Some(of)
                }
            };
            let (record_facts, record) = memory_model::correction_fragment(of, presents, &heads);
            fragment += record_facts;
            storage.publish_memory(fragment)?;
            Ok(CorrectionReceipt {
                of,
                record,
                replacement,
                restored: action == CorrectionAction::Restore,
                after: heads.into_iter().collect(),
            })
        })
    }
    pub fn tag(&self, tag: Option<&str>, out: &mut Out<'_>) -> Result<()> {
        self.with_operation(|storage| list_tags(storage, tag, out))
    }
    /// One-off: give every chunk that carries the retired `ctx::lens` the
    /// tag of the same name. Append-only and idempotent.
    pub fn migrate_lens_tags(&self, dry_run: bool, out: &mut Out<'_>) -> Result<()> {
        self.with_operation(|storage| migrate_lens_tags(storage, dry_run, out))
    }
    pub fn list(&self, grain: Option<&str>, out: &mut Out<'_>) -> Result<()> {
        self.with_operation(|storage| list(storage, grain, out))
    }
    pub fn check(&self, grain: &str, out: &mut Out<'_>) -> Result<()> {
        self.with_operation(|storage| check(storage, grain, out))
    }
    pub fn density(&self, grain: Option<&str>, out: &mut Out<'_>) -> Result<()> {
        self.with_operation(|storage| density(storage, grain, out))
    }
    pub fn churn(&self, options: &ChurnOptions, out: &mut Out<'_>) -> Result<()> {
        if options.step_units <= 0 {
            bail!("churn step_units must be positive");
        }
        options
            .step_units
            .checked_mul(crate::memory_cover::REPLAY_QUANTUM_NS)
            .and_then(|step| step.checked_mul(options.steps as i128))
            .filter(|duration| *duration <= i128::MAX / 2)
            .ok_or_else(|| anyhow!("churn diagnostic time span is too large"))?;
        self.with_operation(|storage| churn(storage, options, out))
    }
    pub fn respan_instants(&self, dry_run: bool, out: &mut Out<'_>) -> Result<()> {
        self.with_operation(|storage| respan_instants(storage, dry_run, out))
    }
    pub fn respan_seams(&self, dry_run: bool, out: &mut Out<'_>) -> Result<()> {
        self.with_operation(|storage| respan_seams(storage, dry_run, out))
    }

    /// Summary/tag strings are literal resident data, including @ prefixes.
    /// Writes no author; [`Self::create_by`] names one.
    pub fn create(
        &self,
        summary: &str,
        range: Option<(Epoch, Epoch)>,
        tags: &[String],
    ) -> Result<CreatedMemory> {
        self.create_by(summary, range, tags, None)
    }

    /// [`Self::create`], recording who wrote it: `writer` is a Relations
    /// person selector (the persona label), resolved and written as
    /// `archive::author` beside the chunk's identity core, so the chunk's id
    /// is the same with or without it. The memory still belongs to the one
    /// being; this says only which zooid told it. `None` writes no author:
    /// it is never guessed from the environment here.
    pub fn create_by(
        &self,
        summary: &str,
        range: Option<(Epoch, Epoch)>,
        tags: &[String],
        writer: Option<&str>,
    ) -> Result<CreatedMemory> {
        self.create_by_with_image(summary, range, tags, writer, None)
    }

    /// Create a text memory chunk, optionally opting in to store lossless image
    /// bytes beside `ctx::summary` on `ctx::image`. When `image` is `None`, the
    /// chunk's identity core is identical to [`Self::create_by`].
    pub fn create_by_with_image(
        &self,
        summary: &str,
        range: Option<(Epoch, Epoch)>,
        tags: &[String],
        writer: Option<&str>,
        image: Option<&[u8]>,
    ) -> Result<CreatedMemory> {
        if summary.is_empty() {
            bail!("memory summary must not be empty");
        }
        if let Some(bytes) = image {
            if bytes.is_empty() {
                bail!("memory image must not be empty");
            }
        }
        let now = clock::now()?;
        let range = range.unwrap_or((now - moment(), now));
        require_duration(range)?;
        self.with_operation(|storage| {
            let author = writer
                .map(|writer| crate::relations::operations::resolve_writer(storage.storage, writer))
                .transpose()
                .context("resolve the memory's writer")?;
            // Writing an entry reads nothing unless it links to one: the
            // journal stays writable while a foundation is away (2026-11-26).
            // A link resolves against what is here, and a target that could
            // not be found says what could not be loaded.
            let references = if scan_hard_references(summary).is_empty() {
                BTreeSet::new()
            } else {
                let (loaded, unread) = storage.load_read()?;
                resolve_hard_references(&loaded, summary).map_err(|error| {
                    match crate::storage::unread_foundations_note("Memory", &unread) {
                        Some(note) => error.context(note),
                        None => error,
                    }
                })?
            };
            let id = publish_text_chunk(
                storage, references, summary, image, range, tags, now, author,
            )?;
            Ok(CreatedMemory {
                id,
                start: range.0,
                end: range.1,
            })
        })
    }

    /// Attach a compact NVFP4 visual impression observation to an existing
    /// Memory chunk in the same Memory collection, never mutating the chunk's
    /// own identity core.
    pub fn attach_visual_impression(
        &self,
        about_chunk: Id,
        model_root: Id,
        nvfp4_payload: &[u8],
        source_image: Option<memory_model::ImageHandle>,
        codec_version: &str,
        origin: memory_model::VisualImpressionOrigin,
    ) -> Result<Id> {
        let now = clock::now()?;
        let observed_at = clock::point(now)?;
        self.with_operation(|storage| {
            let (fragment, id) =
                memory_model::visual_impression_fragment(memory_model::VisualImpressionDraft {
                    about_chunk,
                    model_root,
                    nvfp4_payload: nvfp4_payload.to_vec(),
                    source_image,
                    codec_version: codec_version.to_owned(),
                    origin,
                    observed_at: BTreeSet::from([observed_at]),
                })?;
            storage.publish_memory(fragment)?;
            Ok(id)
        })
    }

    /// List active (non-withdrawn) Memory chunks carrying `ctx::image` that do
    /// not yet have a `KIND_VISUAL_IMPRESSION_NVFP4` observation for
    /// `model_root`. Pure read; never reads raw image blobs.
    pub fn pending_visual_impressions(
        &self,
        model_root: Id,
    ) -> Result<(Vec<memory_model::PendingVisualImpression>, Vec<String>)> {
        self.with_operation(|storage| {
            let (loaded, _unread) = storage.load_read()?;
            Ok(memory_model::chunks_missing_visual_impression(
                &loaded.memory.facts,
                &loaded.memory.reader,
                model_root,
            ))
        })
    }

    /// Read raw `ctx::image` bytes for one handle from the Memory collection's
    /// blob store without copying through CLI or MCP text layers.
    pub fn read_image_bytes(&self, handle: memory_model::ImageHandle) -> Result<Vec<u8>> {
        self.with_operation(|storage| {
            let (loaded, _unread) = storage.load_read()?;
            let bytes: anybytes::Bytes = loaded
                .memory
                .reader
                .get::<anybytes::Bytes, blobencodings::RawBytes>(handle)
                .with_context(|| {
                    format!(
                        "read memory image blob {}",
                        memory_model::format_raw_handle_hex(handle)
                    )
                })?;
            Ok(bytes.as_ref().to_vec())
        })
    }
    /// Store exact resident bytes. Presentation validates/derives a view later;
    /// storage does not decode, convert, or relabel the image.
    pub fn image(&self, bytes: &[u8], range: (Epoch, Epoch)) -> Result<CreatedMemory> {
        let now = clock::now()?;
        let id = self.with_operation(|storage| create_image_chunk(storage, bytes, range, now))?;
        Ok(CreatedMemory {
            id,
            start: range.0,
            end: range.1,
        })
    }
    pub fn respan(&self, previous: &str, range: (Epoch, Epoch)) -> Result<RespanReceipt> {
        require_duration(range)?;
        self.with_operation(|storage| {
            let loaded = storage.load()?;
            let previous = resolve_chunk_id(&loaded, previous)?;
            let (fragment, id) = respan_fragment(&loaded, previous, range)?;
            storage.publish_memory(fragment)?;
            Ok(RespanReceipt {
                memory: CreatedMemory {
                    id,
                    start: range.0,
                    end: range.1,
                },
                previous,
                previous_range: chunk_span_str(&loaded.memory.facts, previous),
            })
        })
    }
    /// Exact charged text is separate from diagnostics, including fail-open
    /// filter/remove warnings. Selection and emitted order are unchanged.
    pub fn context(&self, options: &CoverOpts) -> Result<CoverReport> {
        if !options.sim_threshold.is_finite() || !(0.0..=1.0).contains(&options.sim_threshold) {
            bail!("sim_threshold must be a finite number in [0, 1]");
        }
        self.with_operation(|storage| {
            // The cover is what a wake reads: one foundation that could not
            // be loaded leaves its memories out and says so in the
            // diagnostics, rather than leaving the wake with no cover.
            let (loaded, unread) = storage.load_read()?;
            #[allow(unused_mut)]
            let mut unavailable: Option<String> = None;
            #[cfg(feature = "wemm")]
            let mut asked = std::collections::HashMap::new();
            #[cfg(feature = "wemm")]
            let mut semantic = |query: &str| {
                semantic_scores(storage, &loaded, &mut asked, &mut unavailable, query)
            };
            #[cfg(not(feature = "wemm"))]
            let mut semantic =
                |_: &str| -> Result<Option<std::collections::HashMap<Id, f32>>> { Ok(None) };
            let mut report = crate::memory_cover::render_cover_report(
                &loaded.memory.facts,
                &loaded.memory.reader,
                options,
                &mut semantic,
            )?;
            report.diagnostics.extend(unavailable);
            report
                .diagnostics
                .extend(crate::storage::unread_foundations_note("Memory", &unread));
            Ok(report)
        })
    }
    /// Every recollection's score by meaning against `query`, as
    /// `memory context --about` scores it, or `None` when no semantic index
    /// answers (exact BM25 then stands in) or no exact span offers a choice
    /// (nothing is scored, and no model is bound). A caller that renders the
    /// cover elsewhere (spawn, through Orient's wake) scores its tint here.
    pub fn about_scores(&self, query: &str) -> Result<Option<std::collections::HashMap<Id, f32>>> {
        #[cfg(feature = "wemm")]
        return self.with_operation(|storage| {
            // A tint over what is here: a memory in a foundation that could
            // not be loaded is simply unscored, and the cover it tints says
            // what it omits.
            let (loaded, _unread) = storage.load_read()?;
            let (mut asked, mut unavailable) = (std::collections::HashMap::new(), None);
            crate::memory_cover::about_scores_if_choice(&loaded.memory.facts, query, &mut |query| {
                semantic_scores(storage, &loaded, &mut asked, &mut unavailable, query)
            })
        });
        #[cfg(not(feature = "wemm"))]
        {
            let _ = query;
            Ok(None)
        }
    }
    pub fn consolidate_start(&self, persona: &str, edge: Epoch) -> Result<()> {
        self.set_cursor(CONSOLIDATE_STREAM, persona, Some(edge), None)
    }
    pub fn consolidate_stop(&self, persona: &str) -> Result<()> {
        self.set_cursor(CONSOLIDATE_STREAM, persona, None, None)
    }
    pub fn replay_start(&self, persona: &str, grain: &str, from: Option<Epoch>) -> Result<()> {
        parse_grain(grain)?;
        let from = from.unwrap_or_else(|| Epoch::from_gregorian_tai(1970, 1, 1, 0, 0, 0, 0));
        self.set_cursor(
            MEMORY_REPLAY_STREAM,
            persona,
            Some(from - Duration::from_total_nanoseconds(1)),
            Some(grain),
        )
    }
    pub fn replay_stop(&self, persona: &str) -> Result<()> {
        self.set_cursor(MEMORY_REPLAY_STREAM, persona, None, None)
    }
    fn set_cursor(
        &self,
        stream: &str,
        persona: &str,
        position: Option<Epoch>,
        grain: Option<&str>,
    ) -> Result<()> {
        require_persona(persona)?;
        self.with_operation(|storage| {
            let loaded = storage.load_comb()?;
            comb_advance(storage, &loaded, stream, persona, position, grain)
        })
    }
}

fn require_persona(persona: &str) -> Result<()> {
    if persona.is_empty() {
        bail!("persona must be explicit and nonempty");
    }
    Ok(())
}

/// Legacy fixture seam; the report and text-only API must agree byte-for-byte.
#[cfg(test)]
fn build_context_cover(
    loaded: &LoadedMemory,
    budget_chars: usize,
    chunk_overhead: usize,
    about: Option<&str>,
    filter_q: Option<&str>,
    remove_q: Option<&str>,
    sim_threshold: f32,
) -> Result<String> {
    let options = CoverOpts {
        budget_chars,
        chunk_overhead,
        raw_memory: false,
        about: about.map(str::to_owned),
        preferred_author: None,
        neutral_sealed_min_level: None,
        filter: filter_q.map(str::to_owned),
        remove: remove_q.map(str::to_owned),
        sim_threshold,
        tags: Vec::new(),
        without_tags: Vec::new(),
    };
    Ok(crate::memory_cover::render_cover_report(
        &loaded.memory.facts,
        &loaded.memory.reader,
        &options,
        &mut |_| Ok(None),
    )?
    .text)
}

fn emit_image(
    reader: &PileSnapshot,
    handle: Inline<Handle<RawBytes>>,
    out: &mut Out<'_>,
) -> Result<()> {
    let bytes: Bytes = reader.get(handle).context("read image bytes")?;
    let format =
        image::guess_format(bytes.as_ref()).context("memory image has no recognized format")?;
    let part = crate::files::presentation::present(
        bytes,
        format.to_mime_type(),
        &crate::files::presentation::ViewOptions::default(),
    )
    .context("present memory image (stored bytes remain unchanged)")?;
    out.emit(part)
}

use std::collections::{BTreeMap, BTreeSet};
#[cfg(test)]
use std::path::Path;
use std::path::PathBuf;

use crate::schemas::archive::archive as legacy_archive_schema;
use crate::schemas::memory::KIND_CHUNK_ID;
use crate::schemas::memory::{ctx, DEFAULT_COMB_SCOPE_ID, DEFAULT_SCOPE_ID as MEMORY_SCOPE_ID};
use crate::schemas::{blockdag as archive_schema, cognition as cognition_schema};
use crate::storage::{AcquiringReader, FactArchive, FacultySnapshot};
use anyhow::{anyhow, bail, Context, Result};
// The shared recollection renderer and accessors also serve Orient in-process.
#[cfg(test)]
use crate::collection_names::open_configured;
use crate::memory_cover::{
    all_chunk_ids, chunk_about_archive_message, chunk_about_exec_result, chunk_aliases,
    chunk_end_at, chunk_image_handle, chunk_lens_handle, chunk_observed_at, chunk_references,
    chunk_span_str, chunk_start_at, chunk_summary_handle, collect_chunk_spans,
    epoch_end_from_interval, epoch_from_interval, fmt_epoch, format_time_range, interval_key,
    key_to_epoch, CoverOpts,
};
use crate::{clock, cognition as cognition_model, comb as comb_model, memory as memory_model};
use hifitime::{Duration, Epoch};
use triblespace::core::blob::encodings::succinctarchive::Rank9AcceleratedSuccinctArchiveBlob;
use triblespace::core::blob::Bytes;
#[cfg(test)]
use triblespace::core::collection::CollectionStoreExt;
use triblespace::core::collection::{CollectionSnapshotExt, Support};
use triblespace::core::metadata;
use triblespace::core::query::TriblePattern;
use triblespace::core::repo::BlobStoreGet;
use triblespace::macros::{find, pattern};
use triblespace::prelude::blobencodings::{RawBytes, UTF8String};
use triblespace::prelude::inlineencodings::{Handle, NsTAIInterval};
use triblespace::prelude::*;
#[cfg(feature = "wemm")]
use triblespace_search::nvfp4::ReconstructedCosines;

type PileSnapshot = AcquiringReader<FacultySnapshot>;

#[derive(Clone, Copy)]
struct MemoryStorage<'a> {
    storage: &'a crate::storage::Storage,
}

struct CollectionView {
    facts: FactArchive,
    reader: PileSnapshot,
}

struct LoadedMemory {
    memory: CollectionView,
}

struct LoadedComb {
    memory: LoadedMemory,
    comb: CombView,
}

/// The Comb's cursor facts, read through its stored Rank9 index.
struct CombView {
    facts: FactArchive,
}

struct LoadedProvenance {
    memory: LoadedMemory,
    cognition: CollectionView,
    archive: CollectionView,
    /// What each of the three reads could not load, one note per
    /// collection that left something out.
    unread: Vec<String>,
}

impl MemoryStorage<'_> {
    /// The facts of `source` as its stored Rank9 index holds them, for a
    /// read a write builds on: refused while the index does not reach every
    /// foundation ([`crate::storage::stored_facts_complete`]).
    fn attach_collection(
        source: Collection<blobencodings::SimpleArchive>,
        store_snapshot: &PileSnapshot,
        label: &str,
    ) -> Result<CollectionView> {
        let facts = crate::storage::stored_facts_complete(store_snapshot, source)
            .with_context(|| format!("read the stored {label} index"))?;
        Ok(CollectionView {
            facts,
            reader: store_snapshot.clone(),
        })
    }

    /// [`Self::attach_collection`] for an answer over what is stored: the
    /// facts the index holds, and the foundations it does not reach yet, so
    /// the caller can say so ([`note_unread`]).
    fn attach_collection_read(
        source: Collection<blobencodings::SimpleArchive>,
        store_snapshot: &PileSnapshot,
        label: &str,
    ) -> Result<(CollectionView, Support<blobencodings::SimpleArchive>)> {
        let (facts, unread) = crate::storage::stored_facts_read(store_snapshot, source)
            .with_context(|| format!("read the stored {label} index"))?;
        Ok((
            CollectionView {
                facts,
                reader: store_snapshot.clone(),
            },
            unread,
        ))
    }

    /// Memory alone, as stored, with the foundations its index does not
    /// reach yet. Every view reads this and says what it omits; only a write
    /// that supersedes what it saw calls [`Self::load`].
    fn load_read(&self) -> Result<(LoadedMemory, Support<blobencodings::SimpleArchive>)> {
        self.load_with(Self::attach_collection_read)
            .map(|(loaded, unread, _)| (loaded, unread))
    }

    /// Memory alone, as stored, refused while its index lags: for a write
    /// that supersedes what it read.
    fn load(&self) -> Result<LoadedMemory> {
        self.load_with(|source, snapshot, label| {
            Self::attach_collection(source, snapshot, label).map(|view| (view, ()))
        })
        .map(|(loaded, (), _)| loaded)
    }

    /// Read Memory through its stored Rank9 index, and only read: nothing is
    /// registered, attached, ensured or maintained here. The writers'
    /// `ensure_downstream` and the resident maintainer keep the index; what
    /// it does not reach yet is the read's lag, refused or noted by `attach`.
    fn load_with<U>(
        &self,
        attach: impl FnOnce(
            Collection<blobencodings::SimpleArchive>,
            &PileSnapshot,
            &str,
        ) -> Result<(CollectionView, U)>,
    ) -> Result<(
        LoadedMemory,
        U,
        triblespace::core::collection::CollectionHandle,
    )> {
        self.storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let pile = writer.store();
            let source =
                self.storage
                    .open_collection_read_as(pile, MEMORY_SCOPE_ID, &node, runtime)?;
            let store_snapshot = AcquiringReader::new(
                pile.snapshot().context("freeze the Memory snapshot")?,
                runtime.clone(),
            );
            let (memory, extra) = attach(source, &store_snapshot, "Memory")?;
            Ok((LoadedMemory { memory }, extra, source.handle()))
        })
    }

    /// Memory and the Comb at one snapshot for cursor transitions, both read
    /// strictly through their stored Rank9 indexes: a cursor update
    /// supersedes the cursor it read, so a read that leaves anything out is
    /// refused rather than forking a track.
    fn load_comb(&self) -> Result<LoadedComb> {
        self.storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let pile = writer.store();
            let memory_source =
                self.storage
                    .open_collection_read_as(pile, MEMORY_SCOPE_ID, &node, runtime)?;
            let comb_source = self.storage.open_collection_read_as(
                pile,
                DEFAULT_COMB_SCOPE_ID,
                &node,
                runtime,
            )?;
            let store_snapshot = AcquiringReader::new(
                pile.snapshot()
                    .context("freeze the Memory and Comb snapshot")?,
                runtime.clone(),
            );
            let memory = LoadedMemory {
                memory: Self::attach_collection(memory_source, &store_snapshot, "Memory")?,
            };
            let facts = crate::storage::stored_facts_complete(&store_snapshot, comb_source)
                .context("read the stored Comb index")?;
            Ok(LoadedComb {
                memory,
                comb: CombView { facts },
            })
        })
    }

    /// Memory, Cognition and Archive from exactly one pile snapshot for a
    /// coherent cross-scope provenance read, each through its stored index,
    /// with a note for every collection whose index leaves something out.
    fn load_provenance(&self) -> Result<LoadedProvenance> {
        let scopes = [
            MEMORY_SCOPE_ID,
            cognition_schema::DEFAULT_SCOPE_ID,
            archive_schema::DEFAULT_SCOPE_ID,
        ];
        self.storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let pile = writer.store();
            let mut sources = Vec::with_capacity(scopes.len());
            for scope in scopes {
                sources.push(
                    self.storage
                        .open_collection_read_as(pile, scope, &node, runtime)?,
                );
            }
            let store_snapshot = AcquiringReader::new(
                pile.snapshot()
                    .context("freeze the Memory/Cognition/Archive snapshot")?,
                runtime.clone(),
            );
            let mut unread = Vec::new();
            let mut read = |source, label| {
                let (view, missing) = Self::attach_collection_read(source, &store_snapshot, label)?;
                unread.extend(crate::storage::unread_foundations_note(label, &missing));
                Ok::<_, anyhow::Error>(view)
            };
            let memory = LoadedMemory {
                memory: read(sources[0], "Memory")?,
            };
            let cognition = read(sources[1], "Cognition")?;
            let archive = read(sources[2], "Archive")?;
            Ok(LoadedProvenance {
                memory,
                cognition,
                archive,
                unread,
            })
        })
    }

    fn publish_memory(&self, fragment: Fragment) -> Result<()> {
        self.publish(MEMORY_SCOPE_ID, fragment, "Memory fragment")
    }

    fn publish_comb(&self, fragment: Fragment) -> Result<()> {
        self.publish(DEFAULT_COMB_SCOPE_ID, fragment, "Comb cursor")
    }

    fn publish(&self, scope: Id, fragment: Fragment, label: &str) -> Result<()> {
        self.storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            // Keep the READ preflight on the source before publishing to it.
            self.storage
                .open_collection_read_as(writer.store(), scope, &node, runtime)?;
            let collection =
                self.storage
                    .open_collection_write_as(writer.store(), scope, &node, runtime)?;
            writer
                .commit(collection, fragment)
                .with_context(|| format!("commit authored {label}"))?;
            writer.ensure_downstream(collection).with_context(|| {
                format!("{label} was committed, but ensuring its derived views failed")
            })
        })
    }

    /// Score a text query against the Memory index as it stands.
    #[cfg(feature = "wemm")]
    fn cosines(&self, scorer: crate::wemm::Scorer<'_>, query: &str) -> Result<crate::wemm::Scores> {
        self.storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let pile = writer.store();
            let source =
                self.storage
                    .open_collection_read_as(pile, MEMORY_SCOPE_ID, &node, runtime)?;
            let query = crate::wemm::Query::Text(query);
            scorer.cosines(pile, source, &content_attributes(), runtime, query)
        })
    }
}

// ── on-demand chunk queries ───────────────────────────────────────────
// Chunks are queried directly from their maintained pattern — no flattening.

/// One-line render of a chunk for list/similar output: the summary's first
/// line, or a wordless-image marker, or empty.
fn chunk_oneline<P: TriblePattern>(reader: &PileSnapshot, space: &P, id: Id) -> String {
    if let Some(h) = chunk_summary_handle(space, id) {
        return reader
            .get::<View<str>, UTF8String>(h)
            .ok()
            .map(|v| v.as_ref().lines().next().unwrap_or("").to_string())
            .unwrap_or_default();
    }
    if chunk_image_handle(space, id).is_some() {
        return format!("[image memory @ {}]", chunk_span_str(space, id));
    }
    String::new()
}

// ---------------------------------------------------------------------------
// time-range helpers
// ---------------------------------------------------------------------------

pub fn parse_tai_timestamp(s: &str) -> Result<Epoch> {
    // Parse "YYYY-MM-DDTHH:MM:SS"
    let parts: Vec<&str> = s.split('T').collect();
    if parts.len() != 2 {
        bail!("invalid timestamp: {s}");
    }
    let date_parts: Vec<&str> = parts[0].split('-').collect();
    let time_parts: Vec<&str> = parts[1].split(':').collect();
    if date_parts.len() != 3 || time_parts.len() != 3 {
        bail!("invalid timestamp: {s}");
    }
    let y: i32 = date_parts[0].parse().context("year")?;
    let m: u8 = date_parts[1].parse().context("month")?;
    let d: u8 = date_parts[2].parse().context("day")?;
    let hh: u8 = time_parts[0].parse().context("hour")?;
    let mm: u8 = time_parts[1].parse().context("minute")?;
    let ss: u8 = time_parts[2].parse().context("second")?;
    Epoch::maybe_from_gregorian_tai(y, m, d, hh, mm, ss, 0)
        .map_err(|error| anyhow!("invalid timestamp {s}: {error}"))
}

pub fn parse_time_range(s: &str) -> Result<(Epoch, Epoch)> {
    let Some((from_str, to_str)) = s.split_once("..") else {
        bail!("invalid time range (expected `from..to`): {s}");
    };
    // Bare TAI is the written form; a trailing Z, a +HH:MM offset, a space for
    // the T, or a missing seconds field are accepted and normalised, so a range
    // can never fold into the summary because of one letter (three junk
    // memories, 2026-09-05).
    let from = parse_tai_timestamp(from_str)
        .or_else(|_| {
            parse_written_stamp(from_str).ok_or_else(|| anyhow!("invalid timestamp: {from_str}"))
        })
        .context("parsing range start")?;
    let to = parse_tai_timestamp(to_str)
        .or_else(|_| {
            parse_written_stamp(to_str).ok_or_else(|| anyhow!("invalid timestamp: {to_str}"))
        })
        .context("parsing range end")?;
    if to < from {
        bail!("a time range runs forward, and this one ends before it starts: {s}");
    }
    Ok((from, to))
}

/// A memory lasts. An explicit range that is an instant is refused with the
/// remedy; a rangeless create spans the moment ending now (see
/// [`memory_model::MOMENT_SECONDS`]).
fn require_duration(range: (Epoch, Epoch)) -> Result<()> {
    if range.1 <= range.0 {
        bail!(
            "a memory lasts: {} is an instant. Give the span it covers (from..to), or leave the \
             range out to mean the moment ending now ({}s).",
            format_time_range(range.0, range.1),
            memory_model::MOMENT_SECONDS
        );
    }
    Ok(())
}

fn moment() -> Duration {
    Duration::from_seconds(memory_model::MOMENT_SECONDS)
}

/// Find the best chunk covering a query time range — the most *specific*
/// summary, by overlap, at a scale matching the query.
///
/// Each overlapping chunk is scored `2*overlap - width = overlap - (width -
/// overlap)`: it rewards covering the query and penalises span wasted outside
/// it. A snug cover (width ≈ overlap ≈ query) wins; a vastly wider container
/// (e.g. a whole-life root) scores deeply negative and only wins when the
/// query itself is whole-life-scale; a sub-query moment scores below a cover
/// that matches the query's width. This replaces a "narrowest strict
/// container, else max raw overlap" rule that let an oversized root shadow
/// every finer cover (raw overlap also favours wide chunks).
pub fn find_chunk_by_time_range<P: TriblePattern>(
    space: &P,
    query_start: Epoch,
    query_end: Epoch,
) -> Option<Id> {
    find_chunk_in_spans(&collect_chunk_spans(space), query_start, query_end)
}

/// [`find_chunk_by_time_range`] over a span projection the caller already
/// holds ([`collect_chunk_spans`] of the same space), so a caller resolving
/// many ranges against one frozen view projects the journal once.
pub fn find_chunk_in_spans(
    spans: &[(i128, i128, Id)],
    query_start: Epoch,
    query_end: Epoch,
) -> Option<Id> {
    let query_start_ns = query_start.to_tai_duration().total_nanoseconds();
    let query_end_ns = query_end.to_tai_duration().total_nanoseconds();

    let mut best: Option<(Id, i128)> = None; // (id, specificity score)

    for &(chunk_start, chunk_end, chunk_id) in spans {
        if chunk_start > query_end_ns || chunk_end < query_start_ns {
            continue;
        }

        let overlap_start = chunk_start.max(query_start_ns);
        let overlap_end = chunk_end.min(query_end_ns);
        let overlap = overlap_end.saturating_sub(overlap_start);
        let width = chunk_end - chunk_start;
        let score = 2 * overlap - width;
        match best {
            Some((prev_id, prev_score))
                if prev_score > score || (prev_score == score && prev_id <= chunk_id) => {}
            _ => best = Some((chunk_id, score)),
        }
    }

    best.map(|(id, _)| id)
}

// ── exact BM25 search over the frozen Memory collection ───────────────

fn search_hits(
    storage: MemoryStorage<'_>,
    query: &str,
) -> Result<crate::search::SourceRead<SearchHit>> {
    if query.is_empty() {
        bail!("memory search requires a query");
    }
    let (loaded, source, collection) = storage.load_with(|source, snapshot, label| {
        MemoryStorage::attach_collection(source, snapshot, label).map(|view| (view, source))
    })?;
    Ok(crate::search::SourceRead {
        collection,
        hits: scored_hits(&loaded, source, query)?,
    })
}

/// The BM25 hits for `query` over one frozen Memory view, best first. Uses the
/// stored attached Word BM25 cover when complete; otherwise rebuilds exact
/// lexical BM25 over the frozen view.
fn scored_hits(
    loaded: &LoadedMemory,
    source: Collection<blobencodings::SimpleArchive>,
    query: &str,
) -> Result<Vec<SearchHit>> {
    let mut rows: Vec<(Id, f32)> =
        if let Some(word) = super::index::open_word(&loaded.memory.reader, source)? {
            super::index::score_attached_word(&word, &loaded.memory.facts, query)?
        } else {
            // Every chunk, strictly, as before: a summary not here yet fails
            // the search with its MissingBlob rather than leaving a hit out.
            crate::memory_cover::lexical_relevance_scores(
                &loaded.memory.facts,
                &loaded.memory.reader,
                query,
                &crate::memory_cover::all_chunk_ids(&loaded.memory.facts),
            )?
            .into_iter()
            .collect()
        };
    rows.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    let mut hits = Vec::new();
    for (chunk, score) in rows {
        // This is the exact reading BM25 just scored, not whichever body
        // happens to be resident when the frontend renders the result.
        let handle = chunk_summary_handle(&loaded.memory.facts, chunk)
            .context("a scored Memory chunk has no summary")?;
        let text: View<str> = loaded
            .memory
            .reader
            .get(handle)
            .context("read scored Memory summary")?;
        let summaries: BTreeSet<_> = find!(
            handle: Inline<Handle<UTF8String>>,
            pattern!(&loaded.memory.facts, [{ chunk @ ctx::summary: ?handle }])
        )
        .collect();
        let chunk = format!("{chunk:x}");
        hits.push(SearchHit {
            open: crate::search::OpenTarget::Memory {
                selector: chunk.clone(),
            },
            chunk,
            score,
            summary: text.as_ref().lines().next().unwrap_or("").to_owned(),
            scored_summary: hex::encode(handle.raw),
            summary_handles: summaries.into_iter().map(|h| hex::encode(h.raw)).collect(),
        });
    }
    Ok(hits)
}

pub const DEFAULT_SEARCH_LIMIT: usize = 10;
pub const DEFAULT_SIMILAR_LIMIT: usize = 10;

fn search(
    storage: MemoryStorage<'_>,
    query: &str,
    literal: bool,
    limit: usize,
    out: &mut Out<'_>,
) -> Result<()> {
    if query.is_empty() {
        bail!("memory search requires a query");
    }
    let (loaded, (unread, source), _) = storage.load_with(|source, snapshot, label| {
        MemoryStorage::attach_collection_read(source, snapshot, label)
            .map(|(view, unread)| (view, (unread, source)))
    })?;
    note_unread(out, &unread)?;
    if literal {
        let trigram = super::index::open_trigram(&loaded.memory.reader, source)?;
        let chunks = super::index::literal_chunks(
            &loaded.memory.facts,
            &loaded.memory.reader,
            trigram.as_ref(),
            query,
        )?;
        let total = chunks.len();
        if total == 0 {
            return out.line("no matches.");
        }
        let take = if limit == 0 { total } else { limit.min(total) };
        for chunk in chunks.into_iter().take(take) {
            let handle = chunk_summary_handle(&loaded.memory.facts, chunk)
                .context("a matched Memory chunk has no summary")?;
            let text: View<str> = loaded
                .memory
                .reader
                .get(handle)
                .context("read matched Memory summary")?;
            let first = text.as_ref().lines().next().unwrap_or("");
            out.line(format!("{chunk:x}  {first}"))?;
        }
        if limit > 0 && total > limit {
            out.line(format!(
                "(showing {take} of {total} matching memories; pass a larger limit or limit=0 for all)"
            ))?;
        }
        return Ok(());
    }
    let hits = scored_hits(&loaded, source, query)?;
    let total = hits.len();
    if total == 0 {
        return out.line("no matches.");
    }
    let take = if limit == 0 { total } else { limit.min(total) };
    for hit in hits.into_iter().take(take) {
        out.line(format!("{:6.2}  {}  {}", hit.score, hit.chunk, hit.summary))?;
    }
    if limit > 0 && total > limit {
        out.line(format!(
            "(showing top {take} of {total} matching memories; pass a larger limit or limit=0 for all)"
        ))?;
    }
    Ok(())
}

// ── semantic index and search (WeMM) ─────────────────────────────────────
// Where BM25 matches tokens, this matches MEANING: a paraphrase with no shared
// words still recalls the right memory. `faculties maintain` derives one WeMM
// row set per journal commit from its chunk prose and wordless images, keyed by
// content handle (`crate::wemm`); `memory similar` and `memory context
// --about/--filter/--remove` score a query against those rows and join them
// to the journal here, at the point of use. Text and images share the one
// space, as Files and Knowledge contents do.

/// The journal content the WeMM index reads: chunk prose and wordless images.
#[cfg(feature = "wemm")]
pub(crate) fn content_attributes() -> [Id; 2] {
    [ctx::summary.id(), ctx::image.id()]
}

/// Every chunk's best WeMM cosine over its prose and image contents. The two
/// attributes type one content differently, so the join reads both as the
/// mapping does, as raw bytes; a chunk with several contents scores its best.
#[cfg(feature = "wemm")]
pub(crate) fn chunk_cosines<P: TriblePattern>(
    facts: &P,
    cosines: &ReconstructedCosines,
) -> std::collections::HashMap<Id, f64> {
    let summary: Inline<inlineencodings::GenId> = ctx::summary.id().to_inline();
    let image: Inline<inlineencodings::GenId> = ctx::image.id().to_inline();
    let mut best = std::collections::HashMap::new();
    for (chunk, content) in find!(
        (chunk: Id, content: Inline<Handle<RawBytes>>),
        and!(
            cosines.similar_to::<Handle<RawBytes>>(content, f64::NEG_INFINITY),
            pattern!(facts, [{ ?chunk @ metadata::tag: &KIND_CHUNK_ID }]),
            or!(
                facts.pattern(chunk, summary, content),
                facts.pattern(chunk, image, content),
            ),
        )
    ) {
        let cosine = cosines
            .cosine(&content)
            .expect("similar_to binds scored contents");
        best.entry(chunk)
            .and_modify(|kept: &mut f64| *kept = kept.max(cosine))
            .or_insert(cosine);
    }
    best
}

/// `memory context`'s scores by meaning: none unless `WEMM_ROOT` names the
/// model and the index has rows, so the cover falls back to BM25. The
/// resident maintainer embeds the query (`crate::wemm::resident`), asked once
/// for the rest of the cover and waited for a few seconds at most; when it
/// does not answer the cover uses BM25 too, and `unavailable` says why.
#[cfg(feature = "wemm")]
fn semantic_scores(
    storage: MemoryStorage<'_>,
    loaded: &LoadedMemory,
    asked: &mut std::collections::HashMap<String, Option<crate::wemm::Asked>>,
    unavailable: &mut Option<String>,
    query: &str,
) -> Result<Option<std::collections::HashMap<Id, f32>>> {
    if std::env::var_os("WEMM_ROOT").is_none() {
        return Ok(None);
    }
    if !asked.contains_key(query) {
        let answer =
            crate::wemm::Asked::text(storage.storage, query, crate::wemm::resident::WAKE_WAIT);
        let entry = match answer {
            Ok(answer) => Some(answer),
            Err(error) => {
                unavailable.get_or_insert_with(|| {
                    format!("WeMM unavailable, --about used BM25: {error:#}")
                });
                None
            }
        };
        asked.insert(query.to_owned(), entry);
    }
    let Some(Some(asked)) = asked.get(query) else {
        return Ok(None);
    };
    let cosines = storage
        .cosines(crate::wemm::Scorer::Asked(asked), query)?
        .cosines;
    if cosines.is_empty() {
        return Ok(None);
    }
    Ok(Some(
        chunk_cosines(&loaded.memory.facts, &cosines)
            .into_iter()
            .map(|(chunk, cosine)| (chunk, cosine.max(0.0) as f32))
            .collect(),
    ))
}

/// `memory similar <query>`: journal chunks, prose and wordless images alike,
/// ranked by WeMM cosine to a text query over the index as it stands.
#[cfg(feature = "wemm")]
fn similar(
    storage: MemoryStorage<'_>,
    scorer: crate::wemm::Scorer<'_>,
    query: &str,
    limit: usize,
    out: &mut Out<'_>,
) -> Result<()> {
    if query.is_empty() {
        bail!("memory similar requires a query");
    }
    let scores = storage.cosines(scorer, query)?;
    scores.require_rows("Memory")?;
    let cosines = &scores.cosines;
    let (loaded, unread) = storage.load_read()?;
    note_unread(out, &unread)?;
    let space = &loaded.memory.facts;
    let mut ranked: Vec<(f64, Id)> = chunk_cosines(space, cosines)
        .into_iter()
        .map(|(chunk, cosine)| (cosine, chunk))
        .collect();
    ranked.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
    let partial = scores.partial_note("Memory");
    let total = ranked.len();
    if total == 0 {
        out.line("no matches.".to_owned())?;
        if let Some(note) = partial {
            out.line(note)?;
        }
        return Ok(());
    }
    let take = if limit == 0 { total } else { limit.min(total) };
    for (cos, chunk) in ranked.into_iter().take(take) {
        let span = chunk_span_str(space, chunk);
        let summary = chunk_oneline(&loaded.memory.reader, space, chunk);
        out.line(format!("{cos:6.3}  {chunk:x}  {span}\n        {summary}"))?;
        if let Some(handle) = chunk_image_handle(space, chunk) {
            emit_image(&loaded.memory.reader, handle, out)?;
        }
    }
    if limit > 0 && total > limit {
        out.line(format!(
            "(showing top {take} of {total} similar memories; pass a larger limit or limit=0 for all)"
        ))?;
    }
    if let Some(note) = partial {
        out.line(note)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// create subcommand
// ---------------------------------------------------------------------------

/// `memory respan <id> <from>..<to>` -- the same memory over corrected time
/// coordinates. A new chunk with the identical text, tags, references and
/// provenance is written over the new range and supersedes the old one; the
/// cover then shows the new coordinates and the old chunk stands aside, still
/// a member of the journal and readable by id. The text cannot change here:
/// that would be a new memory, and a journal is not a mutable fact store.

/// The respan itself: the old chunk's text, tags, references and provenance
/// over `range`, plus the edge. Shared by `respan` and `respan-instants`.
/// Every `metadata::tag` of the old chunk is carried forward as it stands; a
/// historical `ctx::lens` theme becomes a tag of the same name, since the new
/// chunk has a new core of its own and the lens attribute is no longer written.
///
/// Every `metadata::created_at` is carried as it stands too, and none is added:
/// the text is as old as its source, and the time of the move would make it
/// look newly written. A source without one gives its respan none, since
/// nothing here knows when it was written.
fn respan_fragment(
    loaded: &LoadedMemory,
    old: Id,
    range: (Epoch, Epoch),
) -> Result<(Fragment, Id)> {
    let space = &loaded.memory.facts;
    let reader = &loaded.memory.reader;
    if let (Some(s), Some(e)) = (chunk_start_at(space, old), chunk_end_at(space, old)) {
        if (epoch_from_interval(s), epoch_end_from_interval(e)) == range {
            bail!(
                "memory {old:x} already spans {}",
                format_time_range(range.0, range.1)
            );
        }
    }
    let Some(summary_handle) = chunk_summary_handle(space, old) else {
        bail!(
            "memory {old:x} has no text summary; respanning an image memory is not supported yet"
        );
    };
    let summary: View<str> = reader
        .get(summary_handle)
        .context("read the memory's text")?;
    let mut tags = BTreeSet::new();
    if let Some(handle) = chunk_lens_handle(space, old) {
        let lens: View<str> = reader.get(handle).context("read the memory's lens")?;
        tags.insert(lens.as_ref().to_owned());
    }
    let (mut fragment, moved) = memory_model::chunk_fragment(memory_model::ChunkDraft {
        content: memory_model::ChunkDraftContent::Text(summary.as_ref().to_owned()),
        start_at: clock::point(range.0)?,
        end_at: clock::point(range.1)?,
        tags,
        references: chunk_references(space, old).into_iter().collect(),
        about_exec_result: chunk_about_exec_result(space, old),
        about_archive_message: chunk_about_archive_message(space, old),
        observed_at: BTreeSet::new(),
        aliases: BTreeSet::new(),
        corrects: find!(
            of: Id,
            pattern!(space, [{
                old @ metadata::tag: &crate::schemas::memory::KIND_CHUNK_ID,
                crate::schemas::memory::correction::of: ?of,
            }])
        )
        .min(),
    })?;
    if moved == old {
        bail!(
            "memory {old:x} already spans {}",
            format_time_range(range.0, range.1)
        );
    }
    // The old chunk's kind marker is among these; restating it is harmless.
    let carried: BTreeSet<Id> =
        find!(tag: Id, pattern!(space, [{ old @ metadata::tag: ?tag }])).collect();
    fragment += entity! { ExclusiveId::force_ref(&moved) @ metadata::tag*: carried.iter() };
    let written = chunk_observed_at(space, old);
    fragment += entity! { ExclusiveId::force_ref(&moved) @ metadata::created_at*: written.iter() };
    fragment += memory_model::respan_edge(moved, old);
    Ok((fragment, moved))
}

/// Parse one timestamp as people actually wrote them at the head of a memory:
/// `YYYY-MM-DDTHH:MM[:SS]`, a space instead of the `T`, a trailing `Z`, or a
/// `+HH:MM`/`-HH:MM` offset (converted to the bare form everyone else writes).
fn parse_written_stamp(raw: &str) -> Option<Epoch> {
    let raw = raw.trim();
    let bytes = raw.as_bytes();
    let (body, offset_secs): (&str, i64) = if let Some(body) = raw.strip_suffix('Z') {
        (body, 0)
    } else if raw.len() > 6
        && (bytes[raw.len() - 6] == b'+' || bytes[raw.len() - 6] == b'-')
        && bytes[raw.len() - 3] == b':'
    {
        let (body, off) = raw.split_at(raw.len() - 6);
        if !off.is_ascii() {
            return None;
        }
        let sign: i64 = if off.starts_with('-') { -1 } else { 1 };
        let hh: i64 = off[1..3].parse().ok()?;
        let mm: i64 = off[4..6].parse().ok()?;
        (body, sign * (hh * 3600 + mm * 60))
    } else {
        (raw, 0)
    };
    let mut body = body.replacen(' ', "T", 1);
    if body.len() == 16 && body.as_bytes()[13] == b':' {
        body.push_str(":00");
    }
    let epoch = parse_tai_timestamp(&body).ok()?;
    Some(epoch - Duration::from_seconds(offset_secs as f64))
}

/// What the head of a memory's text says about its span, if anything:
/// `A..B` or `A/B` with either stamp form above (a space between date and
/// time allowed), or a duration such as `10m` / `2h` meaning the stretch that
/// ended at the memory's stamp.
fn leading_range(text: &str, stamp: Epoch) -> Option<(Epoch, Epoch)> {
    let text = text.trim_start();
    // Up to four whitespace-separated tokens can carry `DATE TIME..DATE TIME`.
    let tokens: Vec<&str> = text.split_whitespace().take(4).collect();
    let first = *tokens.first()?;
    // A duration prefix.
    if let Some(number) = first
        .strip_suffix('m')
        .or_else(|| first.strip_suffix('h'))
        .or_else(|| first.strip_suffix('s'))
    {
        if let Ok(n) = number.parse::<f64>() {
            if n > 0.0 && tokens.len() > 1 {
                let unit = match first.chars().last()? {
                    'h' => 3600.0,
                    'm' => 60.0,
                    _ => 1.0,
                };
                return Some((stamp - Duration::from_seconds(n * unit), stamp));
            }
        }
    }
    let looks_like_date =
        |t: &str| t.len() >= 10 && t.as_bytes()[4] == b'-' && t.as_bytes()[7] == b'-';
    // Rejoin `DATE TIME` pairs so a range written with spaces still parses.
    let mut joined = String::new();
    let mut i = 0;
    while i < tokens.len() {
        let t = tokens[i];
        if looks_like_date(t) && t.len() == 10 && i + 1 < tokens.len() {
            joined.push_str(t);
            joined.push('T');
            joined.push_str(tokens[i + 1]);
            i += 2;
        } else {
            joined.push_str(t);
            i += 1;
        }
        if joined.contains("..") || joined.contains('/') {
            break;
        }
        joined.push(' ');
    }
    let head = joined.split_whitespace().next()?;
    if !looks_like_date(head) {
        return None;
    }
    let (a, b) = head.split_once("..").or_else(|| head.split_once('/'))?;
    let from = parse_written_stamp(a)?;
    let to = parse_written_stamp(b)?;
    (from < to).then_some((from, to))
}

/// `memory respan-instants [--dry-run]` -- give every zero-length memory the
/// span it should have had: the range its own text begins with, a duration
/// its text begins with, or else the moment ending at its stamp. An inverted
/// range is turned forward. Each becomes one respan; all of them are published
/// as one commit. Repeating it finds nothing to do.
fn respan_instants(storage: MemoryStorage<'_>, dry_run: bool, out: &mut Out<'_>) -> Result<()> {
    let loaded = storage.load()?;
    let space = &loaded.memory.facts;
    let reader = &loaded.memory.reader;
    let mut counts = std::collections::BTreeMap::<&str, usize>::new();
    let mut examples = std::collections::BTreeMap::<&str, Vec<String>>::new();
    let mut batch = Fragment::empty();
    let mut planned = 0usize;
    for id in all_chunk_ids(space) {
        let (Some(s), Some(e)) = (chunk_start_at(space, id), chunk_end_at(space, id)) else {
            continue;
        };
        let (start, end) = (epoch_from_interval(s), epoch_end_from_interval(e));
        if start < end {
            continue;
        }
        let Some(summary_handle) = chunk_summary_handle(space, id) else {
            *counts.entry("image (skipped)").or_default() += 1;
            continue;
        };
        // Already respanned: a chunk with the same text supersedes it.
        let already = find!(
            n: Id,
            pattern!(space, [{ ?n @ metadata::tag: &crate::schemas::memory::KIND_CHUNK_ID, metadata::supersedes: id }])
        )
        .any(|n| chunk_summary_handle(space, n) == Some(summary_handle));
        if already {
            *counts.entry("already respanned").or_default() += 1;
            continue;
        }
        let text: View<str> = reader.get(summary_handle).context("read a memory's text")?;
        let (category, range) = if start > end {
            ("inverted, turned forward", (end, start))
        } else if let Some(range) = leading_range(text.as_ref(), start) {
            // A range in the text nowhere near the stamp is a quotation, not a
            // claim about this memory: give it a moment and list it for review.
            let near = |t: Epoch| (t - start).abs() < Duration::from_days(2.0);
            if near(range.0) || near(range.1) {
                ("range in its own text", range)
            } else {
                (
                    "far-off range in text (given a moment; review)",
                    (start - moment(), start),
                )
            }
        } else {
            ("a moment ending at the stamp", (start - moment(), start))
        };
        *counts.entry(category).or_default() += 1;
        let shown = examples.entry(category).or_default();
        if shown.len() < 3 {
            let head: String = text.as_ref().chars().take(70).collect();
            shown.push(format!(
                "  {:x} {} -> {}  {:?}",
                id,
                format_time_range(start, end),
                format_time_range(range.0, range.1),
                head
            ));
        }
        if !dry_run {
            let (fragment, _) = respan_fragment(&loaded, id, range)?;
            batch += fragment;
        }
        planned += 1;
    }
    for (category, n) in &counts {
        out.line(format!("{n:>6}  {category}"))?;
        for line in examples.get(category).into_iter().flatten() {
            out.line(format!("{line}"))?;
        }
    }
    if dry_run {
        out.line(format!(
            "dry run: {planned} respan(s) would be written as one commit"
        ))?;
        return Ok(());
    }
    if planned == 0 {
        out.line(format!("nothing to do"))?;
        return Ok(());
    }
    storage.publish_memory(batch)?;
    out.line(format!("{planned} respan(s) written as one commit"))?;
    Ok(())
}

/// `memory respan-seams [--dry-run]` -- close the seams between arcs written
/// with rounded edges. An arc that ends "through 23:59:59" or "through hh:mm"
/// and the next memory that starts one second or one minute later leave a
/// sliver of time nobody lived through uncovered, and the cover, which is
/// coarser further back and complete by construction, fills each sliver with
/// the widest memory over it: a whole-life root paragraph for one second.
/// Extending the arc to the next start is a coordinate correction with the
/// text unchanged, so it is a respan. Only arcs an hour or wider, only gaps
/// of a minute or less, one commit; a second run finds nothing.
fn respan_seams(storage: MemoryStorage<'_>, dry_run: bool, out: &mut Out<'_>) -> Result<()> {
    let loaded = storage.load()?;
    let space = &loaded.memory.facts;
    let spans = collect_chunk_spans(space);
    let mut starts: Vec<i128> = spans.iter().map(|s| s.0).collect();
    starts.sort_unstable();
    starts.dedup();
    let hour: i128 = 3_600 * 1_000_000_000;
    let minute: i128 = 60 * 1_000_000_000;
    let mut batch = Fragment::empty();
    let mut planned = Vec::new();
    for &(start, end, id) in &spans {
        if end - start < hour {
            continue;
        }
        let next = match starts.binary_search(&end) {
            Ok(k) => starts.get(k + 1).copied(),
            Err(k) => starts.get(k).copied(),
        };
        let Some(next) = next else { continue };
        if next <= end || next - end > minute {
            continue;
        }
        let range = (key_to_epoch(start), key_to_epoch(next));
        planned.push((
            id,
            format_time_range(key_to_epoch(start), key_to_epoch(end)),
            format_time_range(range.0, range.1),
        ));
        if !dry_run {
            let (fragment, _) = respan_fragment(&loaded, id, range)?;
            batch += fragment;
        }
    }
    for (id, from, to) in planned.iter().take(12) {
        out.line(format!("  {id:x} {from} -> {to}"))?;
    }
    if planned.len() > 12 {
        out.line(format!("  ... {} more", planned.len() - 12))?;
    }
    if dry_run {
        out.line(format!(
            "dry run: {} seam(s) would be closed as one commit",
            planned.len()
        ))?;
        return Ok(());
    }
    if planned.is_empty() {
        out.line(format!("nothing to do"))?;
        return Ok(());
    }
    storage.publish_memory(batch)?;
    out.line(format!("{} seam(s) closed as one commit", planned.len()))?;
    Ok(())
}

/// The chunk-creation core, shared by `create` and `consolidate`.
///
/// Hard references `[context](memory:<hex>)` in the summary become
/// ctx::reference facts (resolved against the catalog so a dangling hard ref
/// fails at write time). Soft references `(memory:<from>..<to>)` stay prose.
/// Neither affects the span: temporal containment is the only hierarchy, and
/// the given range is stored as typed. The memory belongs to the one being;
/// only cursors are session-scoped. Who wrote a chunk is an optional
/// annotation beside its core ([`memory_model::author_fragment`]); this core
/// writes none, and `consolidate`'s cursor persona is not taken for one.
/// `observed_at` is the time of writing ([`memory_model::ChunkDraft`]), never
/// the range's end: the same text over the same range keeps its id and gains
/// at most one observation per write.
fn create_chunk(
    storage: MemoryStorage<'_>,
    loaded: &LoadedMemory,
    summary_text: &str,
    range: (Epoch, Epoch),
    tags: &[String],
    observed_at: Epoch,
) -> Result<Id> {
    let references = resolve_hard_references(loaded, summary_text)?;
    publish_text_chunk(
        storage,
        references,
        summary_text,
        None,
        range,
        tags,
        observed_at,
        None,
    )
}

/// The chunks `summary_text`'s hard references `[text](memory:<hex>)` name.
fn resolve_hard_references(loaded: &LoadedMemory, summary_text: &str) -> Result<BTreeSet<Id>> {
    let mut reference_ids = BTreeSet::new();
    for hex in &scan_hard_references(summary_text) {
        let target = resolve_chunk_id(loaded, hex)
            .map_err(|e| anyhow!("hard reference (memory:{hex}): {e}"))?;
        reference_ids.insert(target);
    }
    Ok(reference_ids)
}

/// Publish a text chunk whose references are already resolved.
#[allow(clippy::too_many_arguments)]
fn publish_text_chunk(
    storage: MemoryStorage<'_>,
    reference_ids: BTreeSet<Id>,
    summary_text: &str,
    image: Option<&[u8]>,
    range: (Epoch, Epoch),
    tags: &[String],
    observed_at: Epoch,
    author: Option<Id>,
) -> Result<Id> {
    let start_at = clock::point(range.0)?;
    let end_at = clock::point(range.1)?;
    let observed_at = clock::point(observed_at)?;
    let content = match image {
        Some(bytes) => memory_model::ChunkDraftContent::TextWithImage {
            summary: summary_text.to_owned(),
            image: bytes.to_vec(),
        },
        None => memory_model::ChunkDraftContent::Text(summary_text.to_owned()),
    };
    let (fragment, chunk_id) = memory_model::chunk_fragment(memory_model::ChunkDraft {
        content,
        start_at,
        end_at,
        tags: tags.iter().cloned().collect(),
        references: reference_ids,
        about_exec_result: None,
        about_archive_message: None,
        observed_at: BTreeSet::from([observed_at]),
        aliases: BTreeSet::new(),
        corrects: None,
    })?;
    let fragment = match author {
        Some(author) => fragment + memory_model::author_fragment(chunk_id, author),
        None => fragment,
    };
    storage.publish_memory(fragment)?;
    Ok(chunk_id)
}

// ---------------------------------------------------------------------------
// image subcommand — a WORDLESS memory at a time-coordinate
// ---------------------------------------------------------------------------

/// `memory image <when> <image-path>` — create an image memory chunk. It is
/// JUST a chunk (tag KIND_CHUNK_ID) whose content is a picture instead of prose:
/// no `ctx::summary`, the image bytes live on `ctx::image`. Same time-coordinate
/// as any chunk — `<when>` is a single `YYYY-MM-DDTHH:MM:SS` point (start==end)
/// or a `from..to` range. `faculties maintain` places it in the one WeMM space
/// with text memories, so it ranks in `memory similar` by MEANING beside them.
/// Reference it from prose
/// like any chunk: `[caption](memory:<hex>)`.

/// Store image bytes as a blob and create a wordless image chunk at `range`.
/// Mirrors `create_chunk`, but the content is the picture (`ctx::image`) rather
/// than a summary — temporal containment (the only hierarchy) still relates it
/// to text chunks by time, and `[caption](memory:<hex>)` references still point
/// at it like any chunk.
fn create_image_chunk(
    storage: MemoryStorage<'_>,
    bytes: &[u8],
    range: (Epoch, Epoch),
    observed_at: Epoch,
) -> Result<Id> {
    let start_at = clock::point(range.0)?;
    let end_at = clock::point(range.1)?;
    let observed_at = clock::point(observed_at)?;
    let (fragment, chunk_id) = memory_model::chunk_fragment(memory_model::ChunkDraft {
        content: memory_model::ChunkDraftContent::Image(bytes.to_vec()),
        start_at,
        end_at,
        tags: BTreeSet::new(),
        references: BTreeSet::new(),
        about_exec_result: None,
        about_archive_message: None,
        observed_at: BTreeSet::from([observed_at]),
        aliases: BTreeSet::new(),
        corrects: None,
    })?;
    storage.publish_memory(fragment)?;
    Ok(chunk_id)
}

// ---------------------------------------------------------------------------
// consolidate + replay — the comb verbs
// ---------------------------------------------------------------------------

const CONSOLIDATE_STREAM: &str = "consolidate-edge";
const MEMORY_REPLAY_STREAM: &str = "memory-replay";

fn comb_advance(
    storage: MemoryStorage<'_>,
    loaded: &LoadedComb,
    stream: &str,
    persona: &str,
    position: Option<Epoch>,
    grain: Option<&str>,
) -> Result<()> {
    let now = clock::now()?;
    let position = position.map(clock::point).transpose()?;
    let observed_at = clock::point(now)?;
    let comb = &loaded.comb.facts;
    let predecessors = comb_model::resolution(comb, stream, persona)?
        .map(|resolution| resolution.head_ids())
        .unwrap_or_default()
        .into_iter()
        .collect();
    let (fragment, _) = comb_model::cursor_fragment(comb_model::CursorDraft {
        stream: stream.to_owned(),
        persona: persona.to_owned(),
        position,
        anchor: None,
        grain: grain.map(str::to_owned),
        predecessors,
        observed_at: BTreeSet::from([observed_at]),
    })?;
    storage.publish_comb(fragment)
}

/// `memory consolidate start <ts> | stop | <ts> <summary...>`
///
/// The consolidation edge is where the next chunk opens. `<ts> <summary>`
/// writes a chunk spanning [edge, ts] and advances the edge to ts — the
/// boundary is chosen in hindsight (you pass the timestamp where the shift
/// happened, typically copied from replay output; the shift-signaling
/// message becomes the next chunk's opening).

/// Parse a grain like "90m", "2h", "1d", "4w" into nanoseconds.
fn parse_grain(s: &str) -> Result<i128> {
    let split = s
        .char_indices()
        .next_back()
        .map(|(index, _)| index)
        .ok_or_else(|| anyhow!("grain must be a positive duration like 2h"))?;
    let (num, unit) = s.split_at(split);
    let n: i128 = num.parse().with_context(|| format!("invalid grain: {s}"))?;
    if n <= 0 {
        bail!("grain must be positive: {s}");
    }
    let ns_per = match unit {
        "m" => 60_i128 * 1_000_000_000,
        "h" => 3_600_i128 * 1_000_000_000,
        "d" => 86_400_i128 * 1_000_000_000,
        "w" => 7 * 86_400_i128 * 1_000_000_000,
        _ => bail!("grain unit must be m/h/d/w: {s}"),
    };
    n.checked_mul(ns_per)
        .ok_or_else(|| anyhow!("grain is too large: {s}"))
}

/// Preserve a replay time-coordinate as the atomic batch boundary.  A caller
/// asking for `requested` rows gets at least that many, plus every remaining
/// row with the same start coordinate as the nominal final row.
fn replay_take_count(batch: &[(i128, i128, Id)], requested: usize) -> usize {
    if requested == 0 || batch.is_empty() {
        return 0;
    }
    let nominal_take = requested.min(batch.len());
    let boundary_start = batch[nominal_take - 1].0;
    batch
        .iter()
        .take_while(|(start, _, _)| *start <= boundary_start)
        .count()
}

/// `memory replay start <grain> [<from>] | stop | [<count>]`
///
/// Streams the memory itself, chronologically, at a zoom level: maximal
/// journal chunks whose span-width fits the grain. This is how upper
/// layers get written — replay the layer below, consolidate up. Reads ALL
/// chunks regardless of which session wrote them: one being, one memory.

// ---------------------------------------------------------------------------
// meta subcommand
// ---------------------------------------------------------------------------

/// Humanize a nanosecond duration into a coarse `d/h/m/s` string.
fn humanize_ns(ns: i128) -> String {
    let secs = ns / 1_000_000_000;
    let days = secs / 86_400;
    let hours = (secs % 86_400) / 3600;
    let mins = (secs % 3600) / 60;
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {mins}m")
    } else if mins > 0 {
        format!("{mins}m")
    } else {
        format!("{secs}s")
    }
}

/// `memory tag [<tag>]` -- tags are for finding memories, nothing more. With
/// no tag: every tag in use and how many memories carry it. With a tag: the
/// memories carrying it, in time order (span, id, first line). A tag is a
/// `metadata::tag` edge from a chunk to an entity with a `metadata::name`; the
/// chunk's own kind marker is not one.
fn list_tags(storage: MemoryStorage<'_>, wanted: Option<&str>, out: &mut Out<'_>) -> Result<()> {
    type TextHandle = Inline<Handle<UTF8String>>;
    let wanted = wanted.map(|tag| tag.trim().to_lowercase());
    let (loaded, unread) = storage.load_read()?;
    note_unread(out, &unread)?;
    let space = &loaded.memory.facts;
    let reader = &loaded.memory.reader;
    let mut names: BTreeMap<TextHandle, String> = BTreeMap::new();
    let mut tagged: BTreeMap<String, BTreeSet<Id>> = BTreeMap::new();
    for (chunk, tag, handle) in find!(
        (chunk: Id, tag: Id, handle: TextHandle),
        pattern!(space, [
            { ?chunk @ metadata::tag: &KIND_CHUNK_ID, metadata::tag: ?tag },
            { ?tag @ metadata::name: ?handle },
        ])
    ) {
        if tag == KIND_CHUNK_ID {
            continue;
        }
        let name = match names.get(&handle) {
            Some(name) => name.clone(),
            None => {
                // A name whose bytes are not here is skipped, as any value a
                // typed read cannot decode.
                let Ok(text) = reader.get::<View<str>, UTF8String>(handle) else {
                    continue;
                };
                let text = text.as_ref().to_owned();
                names.insert(handle, text.clone());
                text
            }
        };
        tagged.entry(name).or_default().insert(chunk);
    }

    let Some(wanted) = wanted else {
        if tagged.is_empty() {
            return out.line(
                "no tagged memories -- tag one with `memory create --tag <tag> [<from>..<to>] <summary>`",
            );
        }
        for (name, chunks) in &tagged {
            out.line(format!("{name}  {}", chunks.len()))?;
        }
        return Ok(());
    };
    let Some(chunks) = tagged.get(&wanted) else {
        return out.line(format!("no memories tagged \"{wanted}\""));
    };
    let mut rows: Vec<(i128, i128, Id)> = chunks
        .iter()
        .filter_map(|&id| {
            let start = chunk_start_at(space, id)?;
            let end = chunk_end_at(space, id)?;
            Some((interval_key(start), interval_key(end), id))
        })
        .collect();
    rows.sort();
    for (start, end, id) in rows {
        let first = chunk_summary_handle(space, id)
            .and_then(|h| reader.get::<View<str>, UTF8String>(h).ok())
            .map(|v| v.as_ref().lines().next().unwrap_or("").to_string())
            .unwrap_or_else(|| "[image memory]".to_owned());
        out.line(format!(
            "{}  ({id:x})  {first}",
            format_time_range(key_to_epoch(start), key_to_epoch(end))
        ))?;
    }
    Ok(())
}

/// The chunks a lens-to-tag migration still has to tag: every chunk with a
/// historical `ctx::lens` theme that no tag of the same (normalized) name
/// reaches yet. Pure over the facts, so it can be checked read-only.
pub fn lens_tag_plan<B: BlobStoreGet, P: TriblePattern>(
    space: &P,
    reader: &B,
) -> Result<Vec<(Id, String)>> {
    type TextHandle = Inline<Handle<UTF8String>>;
    let mut plan = Vec::new();
    for (chunk, handle) in find!(
        (chunk: Id, handle: TextHandle),
        pattern!(space, [{ ?chunk @ metadata::tag: &KIND_CHUNK_ID, ctx::lens: ?handle }])
    ) {
        let theme: View<str> = reader
            .get(handle)
            .with_context(|| format!("read memory {chunk:x} lens theme"))?;
        let theme = theme.as_ref().trim().to_lowercase();
        if theme.is_empty() {
            continue;
        }
        let mut present = false;
        for name in find!(
            name: TextHandle,
            pattern!(space, [
                { chunk @ metadata::tag: _?tag },
                { _?tag @ metadata::name: ?name },
            ])
        ) {
            let name: View<str> = reader.get(name).context("read tag name")?;
            if name.as_ref() == theme {
                present = true;
                break;
            }
        }
        if !present {
            plan.push((chunk, theme));
        }
    }
    plan.sort();
    plan.dedup();
    Ok(plan)
}

/// `memory migrate-lens-tags [--dry-run]` -- append, in one commit, a
/// `metadata::tag` of the same name to every chunk still carrying only its
/// historical `ctx::lens`. Nothing is removed: the lens fact stays in the
/// chunk's identity core and the chunk keeps its id. Running it again finds
/// nothing to do.
fn migrate_lens_tags(storage: MemoryStorage<'_>, dry_run: bool, out: &mut Out<'_>) -> Result<()> {
    let loaded = storage.load()?;
    let plan = lens_tag_plan(&loaded.memory.facts, &loaded.memory.reader)?;
    if plan.is_empty() {
        return out.line("no lens memories left to tag");
    }
    let mut fragment = Fragment::empty();
    for (chunk, theme) in &plan {
        out.line(format!("{chunk:x}  {theme}"))?;
        fragment += memory_model::tag_fragment(*chunk, theme)?;
    }
    if dry_run {
        return out.line(format!(
            "{} memory(ies) would be tagged (dry run)",
            plan.len()
        ));
    }
    storage.publish_memory(fragment)?;
    out.line(format!("{} memory(ies) tagged in one commit", plan.len()))
}

/// `memory list [<grain>]` — show the SHAPE of the memory as time-ranges only,
/// never content (coverage is by time range, not by reference). With a grain,
/// lists the maximal journal chunks whose width fits that zoom — the
/// same layer `replay <grain>` would stream. Without a grain, prints every
/// journal chunk as a containment outline: indentation expresses how
/// wider ranges cover narrower ones.
fn list(storage: MemoryStorage<'_>, grain: Option<&str>, out: &mut Out<'_>) -> Result<()> {
    let grain: Option<(String, i128)> = match grain {
        Some(raw) => Some((raw.to_owned(), parse_grain(raw)?)),
        None => None,
    };
    let (loaded, unread) = storage.load_read()?;
    note_unread(out, &unread)?;
    let mut chunks = collect_chunk_spans(&loaded.memory.facts);
    if chunks.is_empty() {
        out.line(format!("no memory chunks"))?;
        return Ok(());
    }

    match grain {
        Some((raw, grain_ns)) => {
            // The layer at this zoom: width <= grain, maximal among fitting
            // (not contained in a wider chunk that also fits) — matches `replay`.
            let fitting: Vec<(i128, i128, Id)> = chunks
                .iter()
                .copied()
                .filter(|(s, e, _)| e - s <= grain_ns)
                .collect();
            let mut layer: Vec<(i128, i128, Id)> = fitting
                .iter()
                .copied()
                .filter(|(s, e, id)| {
                    !fitting
                        .iter()
                        .any(|(os, oe, oid)| oid != id && os <= s && oe >= e && (oe - os) > (e - s))
                })
                .collect();
            layer.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
            out.line(format!(
                "layer at grain {raw}: {} chunk(s) of {} total",
                layer.len(),
                chunks.len()
            ))?;
            for (s, e, id) in &layer {
                out.line(format!(
                    "  {}  [{}]  ({:x})",
                    format_time_range(key_to_epoch(*s), key_to_epoch(*e)),
                    humanize_ns(e - s),
                    id
                ))?;
            }
        }
        None => {
            // Containment outline: containers before contained; indent by
            // how many strictly-wider chunks contain this one.
            chunks.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
            out.line(format!(
                "{} chunk(s) (indent = containment by time range)",
                chunks.len()
            ))?;
            for (s, e, id) in &chunks {
                let depth = chunks
                    .iter()
                    .filter(|(os, oe, oid)| oid != id && os <= s && oe >= e && (oe - os) > (e - s))
                    .count();
                let indent = "  ".repeat(depth + 1);
                out.line(format!(
                    "{indent}{}  ({:x})",
                    format_time_range(key_to_epoch(*s), key_to_epoch(*e)),
                    id
                ))?;
            }
        }
    }
    Ok(())
}

/// `memory churn` replays the recollection over the journal's
/// observation history. The fixed step is diagnostic cadence only; it is not a
/// boundary or quantisation in the selector.
fn churn(storage: MemoryStorage<'_>, opts: &ChurnOptions, out: &mut Out<'_>) -> Result<()> {
    let ChurnOptions {
        budget_chars: budget,
        steps,
        step_units,
    } = *opts;
    let (loaded, unread) = storage.load_read()?;
    note_unread(out, &unread)?;
    let rows = crate::memory_cover::replay_cover(
        &loaded.memory.facts,
        &loaded.memory.reader,
        budget,
        0,
        steps,
        step_units,
    )?;
    if rows.is_empty() {
        out.line(format!("no memory chunks"))?;
        return Ok(());
    }

    out.line(format!(
        "{:<20} {:<20} {:>6} {:>9} {:>7} {:>7} {:>9}",
        "observed", "memory edge", "chunks", "used", "fill%", "kept%", "reread"
    ))?;
    let mut rereads = Vec::new();
    let mut deep = 0usize;
    let mut silent_steps = 0usize;
    for (k, r) in rows.iter().enumerate() {
        let reread = r.used.saturating_sub(r.kept);
        let fill_pct = if budget == 0 {
            0.0
        } else {
            100.0 * r.used as f64 / budget as f64
        };
        let kept_pct = if r.prev_used == 0 {
            0.0
        } else {
            100.0 * r.kept as f64 / r.prev_used as f64
        };
        if k > 0 {
            rereads.push(reread);
            if r.used > 0 && reread * 4 > r.used {
                deep += 1;
            }
        }
        let mut note = String::new();
        if !r.silent_life_quarters.is_empty() {
            silent_steps += 1;
            let stretches: Vec<String> = r
                .silent_life_quarters
                .iter()
                .map(|&(a, b)| format_time_range(key_to_epoch(a), key_to_epoch(b)))
                .collect();
            note.push_str(&format!("  SILENT > LIFE/4: {}", stretches.join(", ")));
        }
        if let Some((a, b)) = r.changed_at {
            note.push_str(&format!(
                "  changed from {}",
                format_time_range(key_to_epoch(a), key_to_epoch(b))
            ));
        }
        out.line(format!(
            "{:<20} {:<20} {:>6} {:>9} {:>6.1}% {:>6.1}% {:>9}{}",
            fmt_epoch(key_to_epoch(r.observed_now)),
            fmt_epoch(key_to_epoch(r.semantic_now)),
            r.chunks,
            r.used,
            fill_pct,
            kept_pct,
            if k == 0 { 0 } else { reread },
            note,
        ))?;
    }

    rereads.sort_unstable();
    let median = rereads.get(rereads.len() / 2).copied().unwrap_or(0);
    let max = rereads.last().copied().unwrap_or(0);
    let total: usize = rereads.iter().sum();
    let unobserved = rows.last().map_or(0, |row| row.unobserved_classes);
    out.line(format!(
        "{} transition(s) of {} quantum(s): re-rendered median {} chars, max {}, total {}; {} transition(s) re-rendered more than a quarter; {} step(s) had a silent stretch > LIFE/4; {} class(es) used range-end fallback for missing observation time",
        rereads.len(),
        step_units,
        median,
        max,
        total,
        deep,
        silent_steps,
        unobserved,
    ))?;
    Ok(())
}

fn check(storage: MemoryStorage<'_>, grain_raw: &str, out: &mut Out<'_>) -> Result<()> {
    let grain_ns = parse_grain(grain_raw)?;
    let (loaded, unread) = storage.load_read()?;
    note_unread(out, &unread)?;
    let all = collect_chunk_spans(&loaded.memory.facts);
    if all.is_empty() {
        out.line(format!("no memory chunks"))?;
        return Ok(());
    }
    let global_start = all.iter().map(|(s, _, _)| *s).min().unwrap();
    let global_end = all.iter().map(|(_, e, _)| *e).max().unwrap();

    // Coverage at this zoom: intervals of chunks with width <= grain.
    let mut covering: Vec<(i128, i128)> = all
        .iter()
        .filter(|(s, e, _)| e - s <= grain_ns)
        .map(|(s, e, _)| (*s, *e))
        .collect();
    covering.sort_by_key(|(s, _)| *s);

    // Sweep for holes in [global_start, global_end].
    let mut gaps: Vec<(i128, i128)> = Vec::new();
    let mut cursor = global_start;
    for (s, e) in &covering {
        if *s > cursor {
            gaps.push((cursor, *s));
        }
        if *e > cursor {
            cursor = *e;
        }
    }
    if cursor < global_end {
        gaps.push((cursor, global_end));
    }
    // A gap only matters at coarseness G if it is at least G wide; smaller
    // holes are below this zoom's resolution (you'd see them at a finer grain).
    gaps.retain(|(s, e)| e - s >= grain_ns);

    out.line(format!(
        "extent {}  ({} chunk(s) of width <= {grain_raw})",
        format_time_range(key_to_epoch(global_start), key_to_epoch(global_end)),
        covering.len()
    ))?;
    if gaps.is_empty() {
        out.line(format!(
            "OK no gaps >= {grain_raw} — coverage is contiguous at this zoom"
        ))?;
    } else {
        out.line(format!("{} gap(s) at grain {grain_raw}:", gaps.len()))?;
        for (s, e) in &gaps {
            out.line(format!(
                "  GAP {}  ({})",
                format_time_range(key_to_epoch(*s), key_to_epoch(*e)),
                humanize_ns(e - s)
            ))?;
        }
    }
    Ok(())
}

/// `memory density [<grain>]` — inspection tooling that finds where the
/// containment hierarchy is BUSHY: a span with many direct *leaf* children and
/// no intermediate arc summary combing them into mid-level groups. That is a
/// useful journal-maintenance signal: a middle-scale narrative may be missing,
/// even though the recollection can freely sample the leaves. This
/// diagnostic does not drive or constrain recollection and writes nothing.
/// Optional `<grain>` restricts the report to spans of width <= grain.
fn density(storage: MemoryStorage<'_>, grain: Option<&str>, out: &mut Out<'_>) -> Result<()> {
    // Threshold for the BUSHY flag: this many direct leaf-children with no
    // intermediate arc make a span expensive to expand in the cover.
    const BUSHY_LEAVES: usize = 5;
    let grain_ns: Option<i128> = match grain {
        Some(raw) => Some(parse_grain(raw)?),
        None => None,
    };
    let (loaded, unread) = storage.load_read()?;
    note_unread(out, &unread)?;
    let spans = collect_chunk_spans(&loaded.memory.facts);
    if spans.is_empty() {
        out.line(format!("no memory chunks"))?;
        return Ok(());
    }
    let n = spans.len();

    // A diagnostic containment projection only: recollection itself has no
    // parent/child structure. A chunk's diagnostic parent is the tightest
    // strictly-wider chunk that spans it.
    let strict_contains = |a: usize, b: usize| -> bool {
        spans[a].0 <= spans[b].0
            && spans[a].1 >= spans[b].1
            && (spans[a].1 - spans[a].0) > (spans[b].1 - spans[b].0)
    };
    let width = |i: usize| spans[i].1 - spans[i].0;
    let mut parent: Vec<Option<usize>> = vec![None; n];
    for (i, parent_slot) in parent.iter_mut().enumerate() {
        let mut best: Option<usize> = None;
        for j in 0..n {
            if j != i && strict_contains(j, i) {
                best = Some(match best {
                    Some(b) if width(b) <= width(j) => b,
                    _ => j,
                });
            }
        }
        *parent_slot = best;
    }
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (i, parent) in parent.iter().copied().enumerate() {
        if let Some(p) = parent {
            children[p].push(i);
        }
    }

    // Subtree depth (leaves = 0) and size, computed narrow→wide so children
    // are finished before their parent.
    let mut depth = vec![0usize; n];
    let mut subtree = vec![1usize; n];
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by_key(|&i| width(i));
    for &i in &order {
        if let Some(p) = parent[i] {
            depth[p] = depth[p].max(depth[i] + 1);
            subtree[p] += subtree[i];
        }
    }
    let leaf_kids = |i: usize| {
        children[i]
            .iter()
            .filter(|&&c| children[c].is_empty())
            .count()
    };

    // Non-leaf spans (forks worth inspecting: >= 2 children), optionally
    // restricted to a coarseness zoom.
    let mut forks: Vec<usize> = (0..n)
        .filter(|&i| children[i].len() >= 2)
        .filter(|&i| grain_ns.is_none_or(|g| width(i) <= g))
        .collect();

    // Classify each fork: BUSHY (many flat leaves, no comb) / coarse (few
    // children) / balanced (the rest — already has intermediate arcs).
    let classify = |i: usize| -> &'static str {
        if leaf_kids(i) >= BUSHY_LEAVES {
            "BUSHY"
        } else if children[i].len() <= 3 {
            "coarse"
        } else {
            "balanced"
        }
    };

    let total_forks = forks.len();
    let bushy_count = forks.iter().filter(|&&i| classify(i) == "BUSHY").count();
    out.line(format!(
        "memory density — {n} chunk(s), {total_forks} fork(s) (>=2 children){}",
        grain
            .map(|raw| format!(" of width <= {raw}"))
            .unwrap_or_default(),
    ))?;
    out.line(format!(
            "  BUSHY = >= {BUSHY_LEAVES} direct leaf-children with no intermediate arc (expensive to expand → comb leaves into arcs); {bushy_count} found"
        ))?;
    if forks.is_empty() {
        out.line(format!("  (no forks at this zoom)"))?;
        return Ok(());
    }

    // Bushiest first: by direct leaf-children desc, then recency (end) desc.
    // Shallow subtrees with many leaves are the worst — splitting them dumps
    // every leaf into the cover at once.
    forks.sort_by(|&a, &b| {
        leaf_kids(b)
            .cmp(&leaf_kids(a))
            .then(spans[b].1.cmp(&spans[a].1))
    });
    let render = |i: usize| -> String {
        format!(
            "{:8} {}  ({:x})  children={} leaf={} depth={} subtree={}",
            classify(i),
            format_time_range(key_to_epoch(spans[i].0), key_to_epoch(spans[i].1)),
            spans[i].2,
            children[i].len(),
            leaf_kids(i),
            depth[i],
            subtree[i],
        )
    };

    out.line(format!("\nBushiest forks (worst first):"))?;
    for &i in forks.iter().take(15) {
        out.line(format!("  {}", render(i)))?;
    }

    // The recent edge: forks STARTING in the last 14 days, newest first —
    // local structure at the now-end (today's sessions), where chunks are
    // most likely hanging flat and uncombed. (Start-based, so the 2024-rooted
    // apex — whose own fan-out shows in the worst-first list above — doesn't
    // crowd out the genuinely recent forks here.)
    let newest_end = spans.iter().map(|(_, e, _)| *e).max().unwrap();
    let recent_cutoff = newest_end - parse_grain("2w").unwrap_or(0);
    let mut recent: Vec<usize> = forks
        .iter()
        .copied()
        .filter(|&i| spans[i].0 >= recent_cutoff)
        .collect();
    recent.sort_by(|&a, &b| spans[b].1.cmp(&spans[a].1));
    out.line(format!(
        "\nRecent edge (forks starting within 2w, newest first):"
    ))?;
    if recent.is_empty() {
        out.line(format!("  (none)"))?;
    } else {
        for &i in &recent {
            out.line(format!("  {}", render(i)))?;
        }
    }
    Ok(())
}

fn meta(storage: MemoryStorage<'_>, raw: &str, out: &mut Out<'_>) -> Result<()> {
    let loaded = storage.load_provenance()?;
    for note in &loaded.unread {
        out.note(note.clone())?;
    }
    let memory = &loaded.memory;
    let space = &memory.memory.facts;
    let chunk_id = if raw.contains("..") {
        let (start, end) = parse_time_range(raw)?;
        find_chunk_by_time_range(space, start, end)
            .ok_or_else(|| anyhow!("no memory covers range {raw}"))?
    } else {
        resolve_chunk_id(memory, raw).map_err(|e| invalid_memory_id_error(raw, e))?
    };

    if let (Some(start_v), Some(end_v)) = (
        chunk_start_at(space, chunk_id),
        chunk_end_at(space, chunk_id),
    ) {
        out.line(format!(
            "range: {}",
            format_time_range(epoch_from_interval(start_v), epoch_end_from_interval(end_v))
        ))?;
    }
    out.line(format!("id: {chunk_id:x}"))?;
    let written: Vec<String> = chunk_observed_at(space, chunk_id)
        .into_iter()
        .map(|at| fmt_epoch(epoch_from_interval(at)))
        .collect();
    if !written.is_empty() {
        out.line(format!("written_at: {}", written.join(", ")))?;
    }
    // Who wrote it, when a writer was recorded. Here and not in ordinary
    // recall (`memory show`), whose bytes are the summary alone: the wake's
    // recorded pairs replay that output exactly.
    let writers = crate::relations::operations::writer_labels(
        storage.storage,
        &chunk_writers(space, chunk_id),
    );
    if !writers.is_empty() {
        out.line(format!("written_by: {}", writers.join(", ")))?;
    }
    // Read-only history. A retraction record or a `supersedes` edge from the
    // old comb is evidence of what was once done; the journal gives neither
    // any ordering or visibility meaning (memories coexist).
    let span_of = |id: Id| match (chunk_start_at(space, id), chunk_end_at(space, id)) {
        (Some(s), Some(e)) => format!(
            "{} ({:x})",
            format_time_range(epoch_from_interval(s), epoch_end_from_interval(e)),
            id
        ),
        _ => format!("{id:x}"),
    };
    let retractions: Vec<Id> = find!(
        r: Id,
        pattern!(space, [{ ?r @ metadata::tag: &crate::schemas::memory::KIND_RETRACTION, metadata::supersedes: chunk_id }])
    )
    .collect();
    if !retractions.is_empty() {
        out.line(format!(
            "retraction_records: {} (historical; the journal shows every memory)",
            retractions
                .iter()
                .map(|id| format!("{id:x}"))
                .collect::<Vec<_>>()
                .join(", ")
        ))?;
    }
    let edges_out: Vec<Id> =
        find!(o: Id, pattern!(space, [{ chunk_id @ metadata::supersedes: ?o }])).collect();
    if !edges_out.is_empty() {
        out.line(format!(
            "supersedes: {} (a respan when the text is identical)",
            edges_out
                .iter()
                .map(|id| span_of(*id))
                .collect::<Vec<_>>()
                .join(", ")
        ))?;
    }
    let edges_in: Vec<Id> = find!(
        n: Id,
        pattern!(space, [{ ?n @ metadata::tag: &crate::schemas::memory::KIND_CHUNK_ID, metadata::supersedes: chunk_id }])
    )
    .collect();
    if !edges_in.is_empty() {
        out.line(format!(
            "superseded_by: {} (a respan when the text is identical)",
            edges_in
                .iter()
                .map(|id| span_of(*id))
                .collect::<Vec<_>>()
                .join(", ")
        ))?;
    }

    let outgoing = chunk_references(space, chunk_id);
    if !outgoing.is_empty() {
        let refs: Vec<String> = outgoing
            .iter()
            .map(
                |cid| match (chunk_start_at(space, *cid), chunk_end_at(space, *cid)) {
                    (Some(s), Some(e)) => format!(
                        "{} ({:x})",
                        format_time_range(epoch_from_interval(s), epoch_end_from_interval(e)),
                        cid
                    ),
                    _ => format!("{cid:x}"),
                },
            )
            .collect();
        out.line(format!("references: {}", refs.join(", ")))?;
    }
    let incoming: Vec<Id> =
        find!(s: Id, pattern!(space, [{ ?s @ ctx::reference: chunk_id }])).collect();
    if !incoming.is_empty() {
        out.line(format!(
            "referenced_by: {}",
            incoming
                .iter()
                .map(|id| format!("{id:x}"))
                .collect::<Vec<_>>()
                .join(", ")
        ))?;
    }
    if let Some(exec_id) = chunk_about_exec_result(space, chunk_id) {
        out.line(format!("about_exec_result: {exec_id:x}"))?;
    }
    if let Some(archive_id) = chunk_about_archive_message(space, chunk_id) {
        out.line(format!("about_archive_message: {archive_id:x}"))?;
        print_archive_meta(
            &loaded.archive.reader,
            &loaded.archive.facts,
            archive_id,
            out,
        )?;
    }
    Ok(())
}

fn print_archive_meta<P: TriblePattern>(
    reader: &PileSnapshot,
    archive: &P,
    archive_msg_id: Id,
    out: &mut Out<'_>,
) -> Result<()> {
    let mut native_projection = false;
    if let Some((block,)) = find!(
        (block: Id),
        pattern!(archive, [{
            archive_msg_id @ archive_schema::source_projection::projects_to: ?block,
        }])
    )
    .next()
    {
        native_projection = true;
        out.line(format!("  projects_to: {block:x}"))?;
    }
    if let Some((author,)) = find!(
        (author: Id),
        pattern!(archive, [{
            archive_msg_id @ archive_schema::source_projection::author: ?author,
        }])
    )
    .next()
    {
        native_projection = true;
        out.line(format!("  author: {author:x}"))?;
    }
    if let Some((handle,)) = find!(
        (handle: Inline<Handle<UTF8String>>),
        pattern!(archive, [{
            archive_msg_id @ archive_schema::source_projection::raw_author: ?handle,
        }])
    )
    .next()
    {
        native_projection = true;
        let value: View<str> = reader.get(handle).context("read Archive raw author")?;
        out.line(format!("  raw_author: {}", value.as_ref()))?;
    }
    if let Some((namespace,)) = find!(
        (namespace: Id),
        pattern!(archive, [{
            archive_msg_id @ archive_schema::source_projection::source_namespace: ?namespace,
        }])
    )
    .next()
    {
        native_projection = true;
        out.line(format!("  source_namespace: {namespace:x}"))?;
    }
    if let Some((handle,)) = find!(
        (handle: Inline<Handle<UTF8String>>),
        pattern!(archive, [{
            archive_msg_id @ archive_schema::source_projection::source_locator: ?handle,
        }])
    )
    .next()
    {
        native_projection = true;
        let value: View<str> = reader.get(handle).context("read Archive source locator")?;
        out.line(format!("  source_locator: {}", value.as_ref()))?;
    }

    // Additive Archive migration deliberately retains the old message entity
    // id.  A historical Memory link therefore remains meaningful even when it
    // predates the canonical source-projection id and has no remap table.
    if !native_projection {
        if let Some(author) = find!(
            author: Id,
            pattern!(archive, [{ archive_msg_id @ legacy_archive_schema::author: ?author }])
        )
        .next()
        {
            out.line(format!("  legacy_author: {author:x}"))?;
        }
        if let Some(handle) = find!(
            handle: Inline<Handle<UTF8String>>,
            pattern!(archive, [{ archive_msg_id @ legacy_archive_schema::author_name: ?handle }])
        )
        .next()
        {
            let value: View<str> = reader
                .get(handle)
                .context("read legacy Archive author name")?;
            out.line(format!("  legacy_author_name: {}", value.as_ref()))?;
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// reference notation
// ---------------------------------------------------------------------------
//
// Two reference forms live in summary prose (settled design, restored after
// the 2026-06-12 over-steer; see the practice fragment in Knowledge):
//
// - SOFT: `(memory:<from>..<to>)` — a temporal address. Human-readable,
//   machine-recognizable, resolved by range query at read time against
//   whatever the best chunk then is. Deliberately NOT parsed at write time;
//   no fact is minted. Addresses are not links.
//
// - HARD: `[why this matters here](memory:<hex>)` — a contextualised
//   cross-reference to an exact chunk. Extracted at create into a
//   ctx::reference fact: queryable in both directions, pinned forever,
//   zero span effect, zero tree role. The bracket text carries the
//   explanation; a bare reference without context is bad style.
//
// Hierarchy is temporal subsumption only. create() once minted ctx::child
// edges from references and let their union OVERRIDE the typed range; that
// conflation of reference with structure is gone for good.

/// Extract hard references `[text](memory:<hex>)` from summary prose.
/// Returns the hex values; range-form references are soft and stay unparsed.
fn scan_hard_references(text: &str) -> Vec<String> {
    let mut refs = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("](memory:") {
        let after = &rest[start + 9..];
        if let Some(end) = after.find(')') {
            let value = after[..end].trim();
            if !value.is_empty()
                && !value.contains("..")
                && value.chars().all(|c| c.is_ascii_hexdigit())
            {
                refs.push(value.to_string());
            }
        }
        rest = &rest[start + 9..];
    }
    refs
}

/// Extract `[text](faculty:<hex>)` markdown link references from text.
/// Returns (faculty, raw_value) pairs for non-memory faculties.
/// Memory links are handled by `scan_memory_links` instead.
#[allow(dead_code)]
fn extract_references(text: &str) -> Vec<(String, String)> {
    let mut refs = Vec::new();
    let mut rest = text;
    while let Some(paren) = rest.find("](") {
        let after = &rest[paren + 2..];
        let end = after.find(')').unwrap_or(after.len());
        let link = &after[..end];
        if let Some(colon) = link.find(':') {
            let faculty = &link[..colon];
            let value = &link[colon + 1..];
            if !faculty.is_empty()
                && faculty
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_')
                && faculty != "memory"  // memory links handled separately
                && !value.is_empty()
            {
                refs.push((faculty.to_string(), value.to_string()));
            }
        }
        rest = &after[end.min(after.len()).max(1)..];
    }
    refs.sort();
    refs.dedup();
    refs
}

/// Find all canonical Archive source projections whose own timestamp (or the
/// projected block timestamp when source time is absent) falls in the range.
///
/// Two joins over the catalogue rather than up to three point queries per
/// projection: each `find!` plans against every member of a union archive,
/// which made the per-projection form take minutes on a large pile.
fn find_archive_in_range<P: TriblePattern>(
    catalog: &P,
    query_start: Epoch,
    query_end: Epoch,
) -> Vec<(Id, Inline<NsTAIInterval>)> {
    let qs = query_start.to_tai_duration().total_nanoseconds();
    let qe = query_end.to_tai_duration().total_nanoseconds();
    let mut times = BTreeMap::new();
    for (id, value) in find!(
        (id: Id, value: Inline<NsTAIInterval>),
        pattern!(catalog, [{
            ?id @
            metadata::tag: &archive_schema::source_projection::KIND,
            archive_schema::source_projection::source_timestamp: ?value,
        }])
    ) {
        times.entry(id).or_insert(value);
    }
    // A projection's own source time, when present, wins over its block's.
    for (id, value) in find!(
        (id: Id, value: Inline<NsTAIInterval>),
        pattern!(catalog, [
            {
                ?id @
                metadata::tag: &archive_schema::source_projection::KIND,
                archive_schema::source_projection::projects_to: _?block,
            },
            { _?block @ archive_schema::block::timestamp: ?value },
        ])
    ) {
        times.entry(id).or_insert(value);
    }
    let mut out: Vec<_> = times
        .into_iter()
        .filter_map(|(id, t)| {
            let k = interval_key(t);
            (k >= qs && k <= qe).then_some((id, t, k))
        })
        .collect();
    out.sort_by_key(|(_, _, k)| *k);
    out.into_iter().map(|(id, t, _)| (id, t)).collect()
}

/// Resolve provenance for a memory chunk by time-range query — find all
/// exec results (Cognition collection) and Archive source projections
/// whose timestamps fall within the chunk's `[start_at, end_at]` interval.
/// This is the loose-coupling alternative to chunk-side `about_exec_result`
/// / `about_archive_message` attributes: associations emerge from temporal
/// overlap at read-time, so importing archive data after a chunk was written
/// automatically associates it with that chunk.
fn provenance(storage: MemoryStorage<'_>, chunk_arg: &str, out: &mut Out<'_>) -> Result<()> {
    let loaded = storage.load_provenance()?;
    for note in &loaded.unread {
        out.note(note.clone())?;
    }
    let memory_catalog = &loaded.memory.memory.facts;
    let chunk_id = resolve_chunk_id(&loaded.memory, chunk_arg)
        .map_err(|e| anyhow!("resolve chunk id `{chunk_arg}`: {e}"))?;

    let start_at = chunk_start_at(memory_catalog, chunk_id)
        .ok_or_else(|| anyhow!("chunk {chunk_id:x} has no start_at"))?;
    let end_at = chunk_end_at(memory_catalog, chunk_id)
        .ok_or_else(|| anyhow!("chunk {chunk_id:x} has no end_at"))?;
    let (start_epoch, _): (Epoch, Epoch) = start_at.try_from_inline().unwrap();
    let (_, end_epoch): (Epoch, Epoch) = end_at.try_from_inline().unwrap();

    out.line(format!("chunk: {chunk_id:x}"))?;
    out.line(format!(
        "range: {}..{}",
        fmt_epoch(start_epoch),
        fmt_epoch(end_epoch),
    ))?;

    let execs =
        cognition_model::exec_results_in_range(&loaded.cognition.facts, start_epoch, end_epoch);
    out.line(format!(
        "\ncognition exec results in range: {}",
        execs.len()
    ))?;
    for (id, t) in execs {
        let (epoch, _): (Epoch, Epoch) = t.try_from_inline().unwrap();
        out.line(format!("  {id:x}  {}", fmt_epoch(epoch)))?;
    }

    let projections = find_archive_in_range(&loaded.archive.facts, start_epoch, end_epoch);
    out.line(format!(
        "\narchive projections in range: {}",
        projections.len()
    ))?;
    for (id, t) in projections {
        let (epoch, _): (Epoch, Epoch) = t.try_from_inline().unwrap();
        out.line(format!("  {id:x}  {}", fmt_epoch(epoch)))?;
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// show / turn subcommands
// ---------------------------------------------------------------------------

fn print_chunk<P: TriblePattern>(
    reader: &PileSnapshot,
    space: &P,
    chunk_id: Id,
    out: &mut Out<'_>,
) -> Result<()> {
    if let Some(handle) = chunk_summary_handle(space, chunk_id) {
        let summary: View<str> = reader.get(handle).context("read chunk summary")?;
        return out.line(summary.trim_end());
    }
    if let Some(handle) = chunk_image_handle(space, chunk_id) {
        out.line(format!(
            "[image memory @ {}]",
            chunk_span_str(space, chunk_id)
        ))?;
        return emit_image(reader, handle, out);
    }
    bail!("chunk {chunk_id:x} has no summary or image")
}

/// Who wrote a chunk ([`memory_model::author_fragment`]): every recorded
/// writer, since two writers of the same text are two observations. Empty
/// for a chunk that names none, which is as valid as one that does.
fn chunk_writers<P: TriblePattern>(space: &P, chunk_id: Id) -> BTreeSet<Id> {
    find!(
        writer: Id,
        pattern!(space, [{ chunk_id @ legacy_archive_schema::author: ?writer }])
    )
    .collect()
}

fn fmt_id(id: Id) -> String {
    format!("{id:x}")
}

/// Say beside an answer which Memory foundations its read could not load
/// ([`crate::storage::unread_foundations_note`]); nothing when it read all.
fn note_unread(out: &mut Out<'_>, unread: &Support<blobencodings::SimpleArchive>) -> Result<()> {
    match crate::storage::unread_foundations_note("Memory", unread) {
        Some(note) => out.note(note),
        None => Ok(()),
    }
}

fn resolve_chunk_id(loaded: &LoadedMemory, raw: &str) -> Result<Id> {
    let prefix = normalize_prefix(raw)?;
    let space = &loaded.memory.facts;

    // An exact id names its own chunk, even when another chunk carries it as
    // a historical alias: there is no longer prefix to ask for.
    if let Some(chunk_id) = all_chunk_ids(space)
        .into_iter()
        .find(|&chunk_id| fmt_id(chunk_id) == prefix)
    {
        return Ok(chunk_id);
    }

    // Entity ids and historical aliases are both stable names for one
    // immutable episode. Resolve them into target ids before deciding
    // ambiguity, so an id that is also recorded as its own alias still
    // denotes one chunk. No lookup depends on how the id was minted.
    let mut chunk_matches = BTreeSet::new();
    for chunk_id in all_chunk_ids(&loaded.memory.facts) {
        if id_starts_with(chunk_id, prefix.as_str()) {
            chunk_matches.insert(chunk_id);
        }
    }
    // Aliases are annotation, so ask for them per chunk rather than
    // materialising every row. A prefix resolve is a rare path and each lookup
    // is an index probe.
    for chunk_id in all_chunk_ids(&loaded.memory.facts) {
        if chunk_aliases(&loaded.memory.facts, chunk_id)
            .into_iter()
            .any(|alias| id_starts_with(alias, prefix.as_str()))
        {
            chunk_matches.insert(chunk_id);
        }
    }
    match chunk_matches.len() {
        1 => return Ok(*chunk_matches.first().expect("one chunk match")),
        n if n > 1 => {
            bail!("multiple chunk ids or aliases match prefix '{prefix}' (use a longer prefix)")
        }
        _ => {}
    }

    for chunk_id in all_chunk_ids(space) {
        if let Some(turn_id) = chunk_about_exec_result(space, chunk_id) {
            if id_starts_with(turn_id, prefix.as_str()) {
                bail!("turn id `{prefix}` is not a chunk id; use `memory turn {prefix}`");
            }
        }
    }

    bail!("no chunk id matches prefix '{prefix}'")
}

fn print_turn_facets<P: TriblePattern>(
    reader: &PileSnapshot,
    space: &P,
    raw: &str,
    out: &mut Out<'_>,
) -> Result<()> {
    let prefix = normalize_prefix(raw)?;
    let mut turn_matches = Vec::new();
    for chunk_id in all_chunk_ids(space) {
        if let Some(turn_id) = chunk_about_exec_result(space, chunk_id) {
            if id_starts_with(turn_id, prefix.as_str()) {
                turn_matches.push((turn_id, chunk_id));
            }
        }
    }
    if turn_matches.is_empty() {
        bail!("no turn_id matches prefix '{prefix}'");
    }

    turn_matches.sort_unstable_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
    turn_matches.dedup();

    let first_turn = turn_matches[0].0;
    if turn_matches
        .iter()
        .any(|(turn_id, _)| *turn_id != first_turn)
    {
        bail!("multiple turn_id values match prefix '{prefix}' (use a longer prefix)");
    }

    let mut chunk_ids: Vec<Id> = turn_matches.iter().map(|(_, cid)| *cid).collect();
    chunk_ids.sort_unstable_by(|a, b| {
        let a_width = chunk_end_at(space, *a)
            .map(|v| {
                epoch_end_from_interval(v)
                    .to_tai_duration()
                    .total_nanoseconds()
            })
            .unwrap_or(0)
            - chunk_start_at(space, *a)
                .map(|v| epoch_from_interval(v).to_tai_duration().total_nanoseconds())
                .unwrap_or(0);
        let b_width = chunk_end_at(space, *b)
            .map(|v| {
                epoch_end_from_interval(v)
                    .to_tai_duration()
                    .total_nanoseconds()
            })
            .unwrap_or(0)
            - chunk_start_at(space, *b)
                .map(|v| epoch_from_interval(v).to_tai_duration().total_nanoseconds())
                .unwrap_or(0);
        a_width.cmp(&b_width).then(a.cmp(b))
    });

    out.line(format!(
        "turn {} has {} memory facet(s)",
        fmt_id(first_turn),
        chunk_ids.len()
    ))?;
    for (i, chunk_id) in chunk_ids.iter().enumerate() {
        if i > 0 {
            out.line("")?;
        }
        print_chunk(reader, space, *chunk_id, out)?;
    }

    Ok(())
}

fn invalid_memory_id_error(raw: &str, cause: anyhow::Error) -> anyhow::Error {
    anyhow!(
        "memory lookup failed for id `{raw}`: {cause}\n\
         hint: that id is wrong here.\n\
         hint: only call `memory <id>` when you want to inspect an id that already appeared in prior output.\n\
         hint: do not guess memory ids or loop lookups; switch to a concrete non-memory action if no valid id is available."
    )
}

// ---------------------------------------------------------------------------
// utilities
// ---------------------------------------------------------------------------

fn normalize_prefix(raw: &str) -> Result<String> {
    let mut prefix = raw.trim().to_ascii_lowercase();
    if let Some(rest) = prefix.strip_prefix("0x") {
        prefix = rest.to_string();
    }
    if prefix.is_empty() {
        bail!("id prefix is empty");
    }
    Ok(prefix)
}

fn id_starts_with(id: Id, prefix: &str) -> bool {
    format!("{id:x}").starts_with(prefix)
}

impl Memory {
    pub fn consolidate(&self, persona: &str, until: Epoch, summary: &str) -> Result<CreatedMemory> {
        require_persona(persona)?;
        if summary.is_empty() {
            bail!("consolidation summary must not be empty");
        }
        self.with_operation(|storage| {
            let loaded = storage.load_comb()?;
            let Some(resolution) =
                comb_model::resolution(&loaded.comb.facts, CONSOLIDATE_STREAM, persona)?
            else {
                bail!(
                    "no open consolidation edge for persona {persona}: \
                         use `memory consolidate start <ts>`"
                );
            };
            let state = resolution.settled_state()?;
            let Some(position) = state.position else {
                bail!(
                    "no open consolidation edge for persona {persona}: \
                         use `memory consolidate start <ts>`"
                );
            };
            let edge_key = interval_key(position);
            let edge = key_to_epoch(edge_key);
            if until.to_tai_duration().total_nanoseconds() <= edge_key {
                bail!(
                    "consolidate target {} is not after the open edge {}",
                    fmt_epoch(until),
                    fmt_epoch(edge)
                );
            }
            // Memory is published before Comb, so a retry after only Memory
            // landed writes the same chunk id again and adds one observation
            // of this later attempt; readers take the earliest.
            let chunk_id = create_chunk(
                storage,
                &loaded.memory,
                summary,
                (edge, until),
                &[],
                clock::now()?,
            )?;
            comb_advance(
                storage,
                &loaded,
                CONSOLIDATE_STREAM,
                persona,
                Some(until),
                None,
            )?;

            Ok(CreatedMemory {
                id: chunk_id,
                start: edge,
                end: until,
            })
        })
    }
    /// Deliver one coordinate-complete batch before advancing the cursor.
    /// If Out rejects the batch payload, the cursor does not move. The final
    /// cursor-status line is emitted only after publication succeeds.
    pub fn replay(&self, persona: &str, count: usize, out: &mut Out<'_>) -> Result<()> {
        require_persona(persona)?;
        if count == 0 {
            bail!("memory replay batch count must be greater than zero");
        }
        self.with_operation(|storage| {
            let loaded = storage.load_comb()?;
            let Some(resolution) =
                comb_model::resolution(&loaded.comb.facts, MEMORY_REPLAY_STREAM, persona)?
            else {
                bail!(
                    "no active memory replay for persona {persona}: \
                         use `memory replay start <grain> [<from>]`"
                );
            };
            let state = resolution.settled_state()?;
            let (Some(position), Some(grain)) = (state.position, state.grain) else {
                bail!(
                    "no active memory replay for persona {persona}: \
                         use `memory replay start <grain> [<from>]`"
                );
            };
            // The Comb lives in the same pile, so its grain text is in the
            // snapshot Memory was read from.
            let grain_raw: View<str> = loaded
                .memory
                .memory
                .reader
                .get(grain)
                .map_err(|error| anyhow!("read memory replay grain: {error:?}"))?;
            let grain_raw = grain_raw.to_string();
            let position_key = interval_key(position);
            let grain_ns = parse_grain(&grain_raw)?;
            let space = &loaded.memory.memory.facts;

            // Chunks at this zoom: width fits the grain and is maximal among
            // grain-fitting chunks (not contained in a
            // wider one that also fits — that one IS this zoom's voice).
            // The journal as recall sees it: a respanned memory at its new
            // coordinates only, and a corrected one as its correction says.
            let fitting: Vec<(i128, i128, Id)> = collect_chunk_spans(space)
                .into_iter()
                .filter(|(sk, ek, _)| ek - sk <= grain_ns)
                .collect();
            let maximal: Vec<(i128, i128, Id)> = fitting
                .iter()
                .filter(|(sk, ek, id)| {
                    !fitting.iter().any(|(osk, oek, oid)| {
                        oid != id && osk <= sk && oek >= ek && (oek - osk) > (ek - sk)
                    })
                })
                .copied()
                .collect();

            let mut batch: Vec<(i128, i128, Id)> = maximal
                .into_iter()
                .filter(|(sk, _, _)| *sk > position_key)
                .collect();
            batch.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
            let total = batch.len();
            if total == 0 {
                out.line(format!(
                    "memory replay complete at grain {grain_raw}: nothing after the cursor."
                ))?;
                return Ok(());
            }
            let take = replay_take_count(&batch, count);
            let mut last_start = position_key;
            for (sk, ek, chunk_id) in batch.iter().take(take) {
                let summary = match chunk_summary_handle(space, *chunk_id) {
                    Some(handle) => {
                        let view: View<str> = loaded
                            .memory
                            .memory
                            .reader
                            .get(handle)
                            .context("read chunk summary")?;
                        view.trim_end().to_string()
                    }
                    None => String::new(),
                };
                out.line(format!(
                    "── {} ({:x})",
                    format_time_range(key_to_epoch(*sk), key_to_epoch(*ek)),
                    chunk_id
                ))?;
                out.line(format!("{summary}"))?;
                out.line("")?;
                last_start = *sk;
            }
            comb_advance(
                storage,
                &loaded,
                MEMORY_REPLAY_STREAM,
                persona,
                Some(key_to_epoch(last_start)),
                Some(grain_raw.as_str()),
            )?;
            out.line(format!(
                "— batch: {take} chunk(s) at grain {grain_raw}; {} remaining",
                total - take
            ))?;
            Ok(())
        })
    }
}
#[cfg(test)]
mod tests {
    use super::super::cli_cover::*;
    use super::*;
    use std::fs::File;
    use triblespace::core::collection::{
        CollectionRead, CollectionRecord, CollectionRecordSelector, CollectionStore,
    };
    use triblespace::core::repo::memoryrepo::MemoryRepo;
    use triblespace::core::repo::{BlobStoreList, WantRead};

    /// The Memory similarity join: one `find!` over the WeMM cosines and the
    /// journal, reading prose and images, typed differently, as the raw
    /// content handles the index is keyed by. A chunk scores its best content
    /// and an entity that is not a chunk is not answered. The cosines stand in
    /// for the model's: contents that are themselves vectors under the exact
    /// NVFP4 mapping, which keys its rows by content handle as WeMM does.
    #[cfg(feature = "wemm")]
    #[test]
    fn chunk_cosines_join_prose_and_images_to_chunks() {
        use triblespace::core::collection::{AdmissionPolicy, CollectionPolicy};
        use triblespace::core::trible::Trible;
        use triblespace_search::nvfp4::{
            NvFp4CosineIndex, NvFp4CosineSet, NvFp4EmbeddingAttribute,
        };
        use triblespace_search::schemas::Embedding;

        const DIM: usize = 768;
        let vector = |other: usize, weight: f32| {
            let mut v = vec![0.0f32; DIM];
            v[0] = 1.0;
            v[other] += weight;
            v
        };
        let key = ed25519_dalek::SigningKey::from_bytes(&[0x75; 32]);
        let root = key.verifying_key();
        let policy =
            CollectionPolicy::new(AdmissionPolicy::direct(root), AdmissionPolicy::direct(root));
        let mut store = MemoryRepo::default();
        let mut put = |v: Vec<f32>| -> Inline<Handle<RawBytes>> {
            store.put::<Embedding, _>(v).unwrap().transmute()
        };
        let (exact, near, far) = (
            put(vector(0, 0.0)),
            put(vector(1, 0.5)),
            put(vector(5, 9.0)),
        );

        let entity = |byte: u8| Id::new([byte; 16]).unwrap();
        let (prose, image, both, unrelated) = (entity(1), entity(2), entity(3), entity(4));
        let mut facts = TribleSet::new();
        for (holder, attribute, content) in [
            (prose, ctx::summary.id(), near),
            (image, ctx::image.id(), exact),
            (both, ctx::summary.id(), far),
            (both, ctx::image.id(), near),
            (unrelated, ctx::summary.id(), exact),
        ] {
            facts.insert(&Trible::force(&holder, &attribute, &content));
        }
        for chunk in [prose, image, both] {
            facts += TribleSet::from(entity! {
                ExclusiveId::force_ref(&chunk) @ metadata::tag: &KIND_CHUNK_ID
            });
        }

        let attribute = Id::new([0xA9; 16]).unwrap();
        let mut rows = TribleSet::new();
        for (holder, content) in [(11, exact), (12, near), (13, far)] {
            rows.insert(&Trible::force(&entity(holder), &attribute, &content));
        }
        let source = store.collection("contents", policy.clone()).unwrap();
        let target = store
            .derive::<NvFp4CosineSet<Embedding>>(
                source,
                NvFp4EmbeddingAttribute::new(attribute, DIM).unwrap(),
                policy,
            )
            .unwrap();
        store.commit(source, &key, Fragment::from(rows)).unwrap();
        let cosines = pollster::block_on(store.maintain(target, &key))
            .unwrap()
            .collection(target)
            .unwrap()
            .view::<NvFp4CosineIndex<Embedding>>()
            .unwrap()
            .reconstructed_cosines(&vector(0, 0.0))
            .unwrap();

        let scores = chunk_cosines(&facts, &cosines);
        assert_eq!(
            scores.keys().copied().collect::<BTreeSet<_>>(),
            BTreeSet::from([prose, image, both])
        );
        assert!(
            scores[&image] > 0.999,
            "an image chunk answers through ctx::image"
        );
        assert_eq!(Some(scores[&prose]), cosines.cosine(&near));
        assert!(scores[&prose] < scores[&image]);
        assert_eq!(
            Some(scores[&both]),
            cosines.cosine(&near),
            "a chunk scores its best content"
        );
    }

    struct TestPile {
        pile: PathBuf,
        key: PathBuf,
        storage: crate::storage::Storage,
    }

    impl TestPile {
        fn new() -> Self {
            let pile =
                std::env::temp_dir().join(format!("faculties-memory-cover-{}.pile", ufoid().id));
            let key = pile.with_extension("key");
            File::create(&pile).expect("create test pile");
            crate::storage::initialize_signer(&pile, Some(&key)).expect("initialize test signer");
            Self {
                storage: crate::storage::Storage::new(pile.clone(), Some(key.clone())),
                pile,
                key,
            }
        }

        fn storage(&self) -> MemoryStorage<'_> {
            MemoryStorage {
                storage: &self.storage,
            }
        }
    }

    impl Drop for TestPile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.pile);
            let _ = std::fs::remove_file(&self.key);
        }
    }

    fn point(raw: &str) -> Inline<NsTAIInterval> {
        let epoch = parse_tai_timestamp(raw).unwrap();
        (epoch, epoch).try_to_inline().unwrap()
    }

    fn publish_chunk(storage: MemoryStorage<'_>, draft: memory_model::ChunkDraft) -> Id {
        let (fragment, id) = memory_model::chunk_fragment(draft).expect("build Memory chunk");
        storage
            .publish_memory(fragment)
            .expect("publish Memory chunk");
        id
    }

    /// A chunk as the retired `memory create --lens` wrote it: the theme
    /// inside the identity core.
    fn publish_legacy_lens_chunk(
        storage: MemoryStorage<'_>,
        summary: &str,
        start: &str,
        end: &str,
        theme: &str,
    ) -> Id {
        let mut fragment = Fragment::empty();
        let summary = fragment.put::<UTF8String, _>(summary.to_owned());
        let theme = fragment.put::<UTF8String, _>(theme.to_owned());
        let core = entity! {
            metadata::tag: &KIND_CHUNK_ID,
            ctx::summary: summary,
            ctx::start_at: point(start),
            ctx::end_at: point(end),
            ctx::lens: theme,
        };
        let id = core.root().expect("legacy lens core has one root");
        fragment += core;
        storage
            .publish_memory(fragment)
            .expect("publish legacy lens chunk");
        id
    }

    fn run_text(f: impl FnOnce(&mut Out<'_>) -> Result<()>) -> String {
        let mut text = String::new();
        f(&mut Out::new(&mut |part| {
            match part {
                crate::out::Part::Text { text: line } => text.push_str(&line),
                other => panic!("expected text, got {other:?}"),
            }
            Ok(())
        }))
        .expect("operation succeeds");
        text
    }

    fn tag_names(loaded: &LoadedMemory, chunk: Id) -> BTreeSet<String> {
        find!(
            handle: Inline<Handle<UTF8String>>,
            pattern!(&loaded.memory.facts, [
                { chunk @ metadata::tag: _?tag },
                { _?tag @ metadata::name: ?handle },
            ])
        )
        .map(|handle| {
            let name: View<str> = loaded.memory.reader.get(handle).unwrap();
            name.as_ref().to_owned()
        })
        .collect()
    }

    /// `memory correct` through the real writes: the replacement takes the
    /// original's place at its exact span, naming a correction corrects its
    /// original again, withdraw and restore move the head, a respan of a
    /// withdrawn original stays out, and the original is readable by id
    /// throughout. Factual `what-if` and `dream` memories are untouched.
    #[test]
    fn a_correction_takes_the_originals_place_and_the_original_stays_readable() {
        let pile = TestPile::new();
        let memory = Memory::with_storage(pile.storage.clone());
        let range = |text: &str| parse_time_range(text).unwrap();
        let tags =
            |names: &[&str]| -> Vec<String> { names.iter().map(|n| (*n).to_owned()).collect() };
        let context = |tags: &[&str]| {
            let mut options = CoverOpts::plain(100_000);
            options.tags = tags.iter().map(|t| (*t).to_owned()).collect();
            memory.context(&options).unwrap().text
        };
        let raw = |id: Id| run_text(|out| memory.raw(id, out));
        let at = range("2026-12-15T03:21:00..2026-12-15T03:23:00");
        let scene = memory
            .create(
                "a scene composed awake about a lighthouse",
                Some(at),
                &tags(&["dream", "what-if"]),
            )
            .unwrap();
        let sibling = memory
            .create(
                "what actually happened that evening",
                Some(at),
                &tags(&["what-if"]),
            )
            .unwrap();
        memory
            .create(
                "rereading an old night from the archive",
                Some(range("2026-11-01T01:00:00..2026-11-01T02:00:00")),
                &tags(&["dream"]),
            )
            .unwrap();
        assert!(context(&[]).contains("about a lighthouse"));

        let first = memory
            .correct(
                &format!("{:x}", scene.id),
                CorrectionAction::Replace("I wrote an imagined scene that night, awake"),
                None,
            )
            .unwrap();
        assert_eq!(first.of, scene.id);
        let replacement = first.replacement.expect("a replacement memory");
        let loaded = pile.storage().load().unwrap();
        let space = &loaded.memory.facts;
        assert_eq!(
            chunk_start_at(space, replacement.id),
            chunk_start_at(space, scene.id)
        );
        assert_eq!(
            chunk_end_at(space, replacement.id),
            chunk_end_at(space, scene.id)
        );
        let shown = context(&[]);
        assert!(!shown.contains("about a lighthouse"), "{shown}");
        assert!(shown.contains("rereading an old night"), "{shown}");
        assert!(context(&["what-if"]).contains("what actually happened that evening"));
        assert!(context(&["dream"]).contains("rereading an old night"));
        assert_eq!(raw(scene.id), "a scene composed awake about a lighthouse");
        assert_eq!(raw(sibling.id), "what actually happened that evening");

        // Naming the correction corrects its original again.
        let second = memory
            .correct(
                &format!("{:x}", replacement.id),
                CorrectionAction::Replace("the scene, quoted as fiction, written awake"),
                None,
            )
            .unwrap();
        assert_eq!(second.of, scene.id);
        assert_eq!(second.after, vec![first.record]);
        let shown = context(&[]);
        assert!(shown.contains("quoted as fiction"), "{shown}");
        assert!(!shown.contains("I wrote an imagined scene"), "{shown}");
        assert!(!shown.contains("about a lighthouse"), "{shown}");

        // Withdraw, then a respan of the original: it stays out.
        let withdrawn = memory
            .correct(&format!("{:x}", scene.id), CorrectionAction::Withdraw, None)
            .unwrap();
        assert_eq!(withdrawn.after, vec![second.record]);
        let moved = memory
            .respan(
                &format!("{:x}", scene.id),
                range("2026-12-15T03:20:00..2026-12-15T03:24:00"),
            )
            .unwrap();
        let shown = context(&[]);
        assert!(!shown.contains("about a lighthouse"), "{shown}");
        assert!(!shown.contains("quoted as fiction"), "{shown}");
        assert_eq!(
            raw(moved.memory.id),
            "a scene composed awake about a lighthouse"
        );
        // Replay streams the journal as recall sees it.
        memory.replay_start("replay-tester", "1d", None).unwrap();
        let replayed = run_text(|out| memory.replay("replay-tester", 100, out));
        assert!(replayed.contains("rereading an old night"), "{replayed}");
        assert!(!replayed.contains("about a lighthouse"), "{replayed}");
        assert!(!replayed.contains("quoted as fiction"), "{replayed}");

        // Restore: the original (in its respanned place) stands again.
        let restored = memory
            .correct(&format!("{:x}", scene.id), CorrectionAction::Restore, None)
            .unwrap();
        assert!(restored.restored);
        assert!(context(&[]).contains("about a lighthouse"));

        // A correction that says nothing new, an empty one, and an unknown id refuse.
        assert!(memory
            .correct(
                &format!("{:x}", sibling.id),
                CorrectionAction::Restore,
                None
            )
            .is_err());
        assert!(memory
            .correct(
                &format!("{:x}", sibling.id),
                CorrectionAction::Replace(""),
                None
            )
            .is_err());
        assert!(memory
            .correct(
                "ffffffffffffffffffffffffffffffff",
                CorrectionAction::Withdraw,
                None
            )
            .is_err());
    }

    /// A register belongs to the memory, not to one of its coordinates: a
    /// correction named through a respan (the id recall shows) and one named
    /// through the id it was first written under are one register.
    #[test]
    fn a_correction_named_through_a_respan_joins_the_originals_register() {
        let pile = TestPile::new();
        let memory = Memory::with_storage(pile.storage.clone());
        let range = |text: &str| parse_time_range(text).unwrap();
        let context = || memory.context(&CoverOpts::plain(100_000)).unwrap().text;
        let original = memory
            .create(
                "a scene composed awake about a lighthouse",
                Some(range("2026-12-15T03:21:00..2026-12-15T03:23:00")),
                &[],
            )
            .unwrap();
        let shown = memory
            .respan(
                &format!("{:x}", original.id),
                range("2026-12-15T03:20:00..2026-12-15T03:24:00"),
            )
            .unwrap()
            .memory;
        let withdrawn = memory
            .correct(&format!("{:x}", shown.id), CorrectionAction::Withdraw, None)
            .unwrap();
        assert_eq!(
            withdrawn.of, original.id,
            "one register, keyed on the memory"
        );
        assert!(!context().contains("a lighthouse"));
        let restored = memory
            .correct(
                &format!("{:x}", original.id),
                CorrectionAction::Restore,
                None,
            )
            .unwrap();
        assert_eq!(restored.after, vec![withdrawn.record]);
        assert!(context().contains("a lighthouse"));
        let corrected = memory
            .correct(
                &format!("{:x}", original.id),
                CorrectionAction::Replace("I wrote an imagined scene that night"),
                None,
            )
            .unwrap();
        assert_eq!(corrected.after, vec![restored.record]);
        let loaded = pile.storage().load().unwrap();
        assert!(crate::memory_cover::corrections(&loaded.memory.facts)
            .conflicts
            .is_empty());
        // The replacement sits where recall shows the memory now.
        let replacement = corrected.replacement.unwrap();
        assert_eq!(
            (replacement.start, replacement.end),
            (shown.start, shown.end)
        );
    }

    /// A replacement is a correction of its original, by identity: it can
    /// never be the same chunk as an independent memory that happens to say
    /// the same over the same span, before or after, and a respan keeps that.
    #[test]
    fn a_replacement_never_shares_an_id_with_an_independent_memory() {
        let pile = TestPile::new();
        let memory = Memory::with_storage(pile.storage.clone());
        let at = parse_time_range("2026-12-15T03:21:00..2026-12-15T03:23:00").unwrap();
        let context = || memory.context(&CoverOpts::plain(100_000)).unwrap().text;
        let scene = memory
            .create("a scene composed awake about a lighthouse", Some(at), &[])
            .unwrap();
        let factual = memory
            .create("what actually happened that evening", Some(at), &[])
            .unwrap();
        let corrected = memory
            .correct(
                &format!("{:x}", scene.id),
                CorrectionAction::Replace("what actually happened that evening"),
                None,
            )
            .unwrap();
        let replacement = corrected.replacement.unwrap();
        assert_ne!(replacement.id, factual.id);
        memory
            .correct(&format!("{:x}", scene.id), CorrectionAction::Withdraw, None)
            .unwrap();
        assert!(
            context().contains("what actually happened that evening"),
            "the independent memory stands"
        );
        assert!(memory
            .correct(
                &format!("{:x}", factual.id),
                CorrectionAction::Restore,
                None
            )
            .is_err());

        // Moved in time, the replacement is still a correction of the scene.
        let later = parse_time_range("2026-12-15T04:00:00..2026-12-15T04:05:00").unwrap();
        let moved = memory
            .respan(&format!("{:x}", replacement.id), later)
            .unwrap()
            .memory;
        let independent = memory
            .create("what actually happened that evening", Some(later), &[])
            .unwrap();
        assert_ne!(moved.id, independent.id);
        let loaded = pile.storage().load().unwrap();
        let moved_id = moved.id;
        let of: Vec<Id> = find!(
            of: Id,
            pattern!(&loaded.memory.facts, [{
                moved_id @ crate::schemas::memory::correction::of: ?of
            }])
        )
        .collect();
        assert_eq!(of, vec![scene.id]);
    }

    /// A tag is only a tag: tagged memories, and memories written with the
    /// retired lens, sit in the timeline and the recollection like any other.
    /// The migration then tags the lens memory under its own id, append-only,
    /// once; a respan carries the tags forward.
    #[test]
    fn tagged_and_lens_memories_live_in_the_timeline_and_migrate_to_tags() {
        let pile = TestPile::new();
        let storage = pile.storage();
        let loaded = storage.load().unwrap();
        let tagged = create_chunk(
            storage,
            &loaded,
            "a tagged afternoon",
            (
                parse_tai_timestamp("2026-06-01T12:00:00").unwrap(),
                parse_tai_timestamp("2026-06-01T18:00:00").unwrap(),
            ),
            &["Us".to_owned()],
            parse_tai_timestamp("2026-06-01T18:00:00").unwrap(),
        )
        .unwrap();
        let lens = publish_legacy_lens_chunk(
            storage,
            "a wide thematic arc",
            "2026-05-01T00:00:00",
            "2026-06-30T00:00:00",
            "becoming-self",
        );

        let loaded = storage.load().unwrap();
        let spans: BTreeSet<Id> = collect_chunk_spans(&loaded.memory.facts)
            .into_iter()
            .map(|(_, _, id)| id)
            .collect();
        assert_eq!(spans, BTreeSet::from([tagged, lens]));
        let cover =
            build_context_cover(&loaded, 10_000, 0, None, None, None, DEFAULT_SIM_THRESHOLD)
                .unwrap();
        assert!(cover.contains("a tagged afternoon"), "{cover}");
        assert!(cover.contains("a wide thematic arc"), "{cover}");
        assert_eq!(
            tag_names(&loaded, tagged),
            BTreeSet::from(["us".to_owned()])
        );
        assert!(tag_names(&loaded, lens).is_empty());

        assert_eq!(run_text(|out| list_tags(storage, None, out)), "us  1\n");
        let dry = run_text(|out| migrate_lens_tags(storage, true, out));
        assert!(dry.contains(&format!("{lens:x}  becoming-self")), "{dry}");
        assert!(
            tag_names(&storage.load().unwrap(), lens).is_empty(),
            "dry run wrote"
        );
        let migrated = run_text(|out| migrate_lens_tags(storage, false, out));
        assert!(migrated.contains("1 memory(ies) tagged"), "{migrated}");
        assert_eq!(
            run_text(|out| migrate_lens_tags(storage, false, out)),
            "no lens memories left to tag\n"
        );

        let loaded = storage.load().unwrap();
        assert_eq!(
            tag_names(&loaded, lens),
            BTreeSet::from(["becoming-self".to_owned()])
        );
        assert!(
            chunk_lens_handle(&loaded.memory.facts, lens).is_some(),
            "nothing is removed"
        );
        assert_eq!(
            all_chunk_ids(&loaded.memory.facts),
            {
                let mut ids = vec![tagged, lens];
                ids.sort();
                ids
            },
            "the migration mints no chunk"
        );
        assert_eq!(
            run_text(|out| list_tags(storage, None, out)),
            "becoming-self  1\nus  1\n"
        );
        let listed = run_text(|out| list_tags(storage, Some(" Becoming-Self "), out));
        assert!(
            listed.contains(&format!("({lens:x})  a wide thematic arc")),
            "{listed}"
        );
        assert!(!listed.contains("afternoon"));

        // A respan of the legacy chunk: tags carried, the lens not rewritten.
        let range = (
            parse_tai_timestamp("2026-05-02T00:00:00").unwrap(),
            parse_tai_timestamp("2026-06-29T00:00:00").unwrap(),
        );
        let (fragment, moved) = respan_fragment(&loaded, lens, range).unwrap();
        storage.publish_memory(fragment).unwrap();
        let loaded = storage.load().unwrap();
        assert_eq!(
            tag_names(&loaded, moved),
            BTreeSet::from(["becoming-self".to_owned()])
        );
        assert!(chunk_lens_handle(&loaded.memory.facts, moved).is_none());
        let spans: BTreeSet<Id> = collect_chunk_spans(&loaded.memory.facts)
            .into_iter()
            .map(|(_, _, id)| id)
            .collect();
        assert_eq!(spans, BTreeSet::from([tagged, moved]));
    }

    fn written_at(loaded: &LoadedMemory, chunk: Id) -> Vec<Epoch> {
        chunk_observed_at(&loaded.memory.facts, chunk)
            .into_iter()
            .map(epoch_from_interval)
            .collect()
    }

    /// A memory written by a persona names that Relations person as its
    /// `archive::author`, outside the identity core: the id is the one the
    /// same text gets with no writer, an unnamed writer is never guessed, and
    /// a chunk without an author still shows, byte for byte as before. Two
    /// writers of one text are two observations on one chunk (goal 28ea283c).
    #[test]
    fn a_memory_records_its_writer_beside_an_unchanged_id() {
        let pile = TestPile::new();
        let memory = Memory::with_storage(pile.storage.clone());
        let person = |label: &str| {
            crate::relations::operations::Relations::with_storage(pile.storage.clone())
                .add(
                    crate::relations::ProfileInput {
                        label: label.to_owned(),
                        ..Default::default()
                    },
                    None,
                    &[],
                )
                .unwrap()
                .person
        };
        let writer = person("test-writer");
        let other = person("test-other");
        let range = parse_time_range("2025-05-01T00:00:00..2025-05-01T01:00:00").unwrap();

        let plain = memory.create("a quiet hour", Some(range), &[]).unwrap().id;
        let by = memory
            .create_by("a quiet hour", Some(range), &[], Some("test-writer"))
            .unwrap()
            .id;
        assert_eq!(by, plain, "the writer is not part of the chunk's identity");
        let alone = memory
            .create_by("an hour nobody claimed", Some(range), &[], None)
            .unwrap()
            .id;
        memory
            .create_by("a quiet hour", Some(range), &[], Some("test-other"))
            .unwrap();
        assert!(
            memory
                .create_by(
                    "a quiet hour",
                    Some(range),
                    &[],
                    Some("nobody-by-that-name")
                )
                .is_err(),
            "an unknown persona is refused, never written as a guess"
        );

        let loaded = pile.storage().load().unwrap();
        assert_eq!(
            chunk_writers(&loaded.memory.facts, plain),
            BTreeSet::from([writer, other])
        );
        assert!(chunk_writers(&loaded.memory.facts, alone).is_empty());

        // Ordinary recall is the wake pair's output: the summary and one
        // newline, the same bytes whether or not a writer was recorded. The
        // writer is metadata, in `memory meta`.
        for (id, text) in [(plain, "a quiet hour"), (alone, "an hour nobody claimed")] {
            let shown = run_text(|out| memory.show(&format!("{id:x}"), out));
            assert_eq!(shown, format!("{text}\n"));
        }
        let meta = run_text(|out| memory.meta(&format!("{plain:x}"), out));
        assert!(
            meta.lines()
                .any(|line| line == "written_by: test-writer, test-other"
                    || line == "written_by: test-other, test-writer"),
            "{meta}"
        );
        let meta = run_text(|out| memory.meta(&format!("{alone:x}"), out));
        assert!(!meta.contains("written_by"), "{meta}");
    }

    /// The wake is the reader that matters: two piles that differ only in a
    /// recorded writer give byte-identical `orient wake --pairs --raw-memory`
    /// pairs and the same charged diagnostics, for a memory and for a cover
    /// Knowledge entry (goal 28ea283c).
    #[test]
    fn a_recorded_writer_leaves_the_wake_pairs_byte_identical() {
        let person = Id::new([0x5A; 16]).unwrap();
        // One signing key for both piles: a Knowledge revision's identity
        // author is the key, so only the recorded writer may differ.
        let first = TestPile::new();
        let second =
            std::env::temp_dir().join(format!("faculties-memory-cover-{}.pile", ufoid().id));
        let wake = |authored: bool| {
            let storage = if authored {
                File::create(&second).expect("create test pile");
                crate::storage::Storage::new(second.clone(), Some(first.key.clone()))
            } else {
                first.storage.clone()
            };
            crate::relations::operations::Relations::with_storage(storage.clone())
                .add(
                    crate::relations::ProfileInput {
                        label: "test-writer".to_owned(),
                        ..Default::default()
                    },
                    Some(person),
                    &[],
                )
                .unwrap();
            let writer = authored.then_some("test-writer");
            let range = parse_time_range("2025-06-01T00:00:00..2025-06-01T01:00:00").unwrap();
            Memory::with_storage(storage.clone())
                .create_by("an hour worth keeping", Some(range), &[], writer)
                .unwrap();
            crate::knowledge::Knowledge::with_storage(storage.clone())
                .by(writer)
                .create("a standing page", "Its body.", &["cover".to_owned()], false)
                .unwrap();
            let options = crate::orient::WakePairsOptions {
                raw_memory: true,
                ..Default::default()
            };
            let mut pairs = String::new();
            let diagnostics = crate::orient::Orient::with_storage(storage.clone())
                .wake_pairs(
                    &options,
                    &mut Out::new(&mut |part| {
                        if let crate::out::Part::Text { text } = part {
                            pairs.push_str(&text);
                        }
                        Ok(())
                    }),
                )
                .unwrap();
            (pairs, diagnostics)
        };
        let (plain, plain_diagnostics) = wake(false);
        let (authored, authored_diagnostics) = wake(true);
        assert!(plain.contains("an hour worth keeping"), "{plain}");
        assert!(plain.contains("Its body."), "{plain}");
        assert_eq!(authored, plain);
        assert_eq!(authored_diagnostics, plain_diagnostics);
        let _ = std::fs::remove_file(&second);
    }

    /// `create` with a range, `image` and `consolidate` record when they were
    /// written, not where their span ends. The time is outside the identity
    /// core: the id is the one a chunk stamped at its end has, and an exact
    /// retry adds one observation to it.
    #[test]
    fn writers_record_the_time_of_writing_and_keep_the_id() {
        let pile = TestPile::new();
        let memory = Memory::with_storage(pile.storage.clone());
        let range = parse_time_range("2025-04-01T00:00:00..2025-04-02T00:00:00").unwrap();
        let id_at = |content: memory_model::ChunkDraftContent, (from, to): (Epoch, Epoch)| {
            let end = clock::point(to).unwrap();
            let (_, id) = memory_model::chunk_fragment(memory_model::ChunkDraft {
                content,
                start_at: clock::point(from).unwrap(),
                end_at: end,
                tags: BTreeSet::new(),
                references: BTreeSet::new(),
                about_exec_result: None,
                about_archive_message: None,
                observed_at: BTreeSet::from([end]),
                aliases: BTreeSet::new(),
                corrects: None,
            })
            .unwrap();
            id
        };
        let text = |words: &str| memory_model::ChunkDraftContent::Text(words.to_owned());

        let before = clock::now().unwrap();
        let told = memory.create("an old night", Some(range), &[]).unwrap().id;
        let seen = memory.image(b"a picture", range).unwrap().id;
        memory
            .consolidate_start(
                "tester",
                parse_tai_timestamp("2025-04-01T00:00:00").unwrap(),
            )
            .unwrap();
        let combed = memory
            .consolidate("tester", range.1, "a day, combed")
            .unwrap()
            .id;
        let after = clock::now().unwrap();

        assert_eq!(told, id_at(text("an old night"), range));
        assert_eq!(
            seen,
            id_at(
                memory_model::ChunkDraftContent::Image(b"a picture".to_vec()),
                range
            )
        );
        assert_eq!(combed, id_at(text("a day, combed"), range));
        let loaded = pile.storage().load().unwrap();
        for id in [told, seen, combed] {
            let [at] = written_at(&loaded, id)[..] else {
                panic!("one write, one observation");
            };
            assert!(before <= at && at <= after, "{at} is not the writing");
        }

        let first = written_at(&loaded, told)[0];
        let chunks = all_chunk_ids(&loaded.memory.facts);
        assert_eq!(
            memory.create("an old night", Some(range), &[]).unwrap().id,
            told
        );
        let loaded = pile.storage().load().unwrap();
        let times = written_at(&loaded, told);
        assert_eq!(times.len(), 2, "a retry adds its own observation");
        assert_eq!(all_chunk_ids(&loaded.memory.facts), chunks, "and no chunk");
        assert_eq!(times.iter().min(), Some(&first), "the earliest stays");

        // A rangeless memory ends at the moment it was written, as before.
        let now = memory.create("just now", None, &[]).unwrap();
        let loaded = pile.storage().load().unwrap();
        assert_eq!(written_at(&loaded, now.id), vec![now.end]);
    }

    /// A respan is as old as its source: it carries each observation as it
    /// stands and adds none, so a repeat is byte-identical; a source without
    /// one gives none.
    #[test]
    fn a_respan_carries_the_time_of_writing_and_adds_none() {
        let pile = TestPile::new();
        let storage = pile.storage();
        let mut draft = text_draft("moved", "2025-05-01T00:00:00", "2025-05-02T00:00:00");
        draft.observed_at =
            BTreeSet::from([point("2025-05-03T07:00:00"), point("2025-05-04T08:00:00")]);
        let old = publish_chunk(storage, draft);
        let mut silent = text_draft("undated", "2025-06-01T00:00:00", "2025-06-02T00:00:00");
        silent.observed_at.clear();
        let silent = publish_chunk(storage, silent);
        let instant = publish_chunk(
            storage,
            text_draft("an instant", "2025-07-01T00:00:00", "2025-07-01T00:00:00"),
        );

        let memory = Memory::with_storage(pile.storage.clone());
        let range = parse_time_range("2025-05-01T12:00:00..2025-05-02T12:00:00").unwrap();
        let moved = memory.respan(&format!("{old:x}"), range).unwrap().memory.id;
        let undated = memory
            .respan(&format!("{silent:x}"), range)
            .unwrap()
            .memory
            .id;
        run_text(|out| respan_instants(storage, false, out));

        let loaded = storage.load().unwrap();
        let facts = &loaded.memory.facts;
        let expected = text_draft("moved", "2025-05-01T12:00:00", "2025-05-02T12:00:00");
        assert_eq!(
            moved,
            memory_model::chunk_fragment(expected).unwrap().1,
            "the id is the one any other time of writing gives"
        );
        assert_eq!(written_at(&loaded, moved), written_at(&loaded, old));
        assert_eq!(written_at(&loaded, moved).len(), 2);
        assert!(written_at(&loaded, undated).is_empty());
        let lengthened = find!(
            id: Id,
            pattern!(facts, [{ ?id @ metadata::supersedes: instant }])
        )
        .next()
        .expect("the instant was respanned");
        assert_eq!(
            written_at(&loaded, lengthened),
            written_at(&loaded, instant)
        );

        let repeat = || respan_fragment(&loaded, old, range).unwrap();
        assert_eq!(repeat(), repeat());
        assert_eq!(repeat().1, moved);
    }

    fn text_draft(summary: &str, start: &str, end: &str) -> memory_model::ChunkDraft {
        memory_model::ChunkDraft {
            content: memory_model::ChunkDraftContent::Text(summary.to_owned()),
            start_at: point(start),
            end_at: point(end),
            tags: BTreeSet::new(),
            references: BTreeSet::new(),
            about_exec_result: None,
            about_archive_message: None,
            observed_at: BTreeSet::from([point(end)]),
            aliases: BTreeSet::new(),
            corrects: None,
        }
    }

    #[test]
    fn typed_memory_and_comb_reopen_without_a_retired_key() -> Result<()> {
        use triblespace::core::{signing::SCHEME_ML_DSA_44, signing_key_file};
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("journal.pile");
        std::fs::File::create(&path)?;
        let key = dir.path().join("self.key");
        signing_key_file::init_typed(&key, SCHEME_ML_DSA_44)?;
        let owner = crate::storage::Storage::shared_local(path, Some(key));
        let storage = MemoryStorage { storage: &owner };
        let chunk = publish_chunk(
            storage,
            text_draft(
                "primrose in bloom",
                "2026-04-01T00:00:00",
                "2026-04-01T01:00:00",
            ),
        );
        assert_eq!(crate::memory::index::index(&owner)?, [1; 2]);
        publish_chunk(
            storage,
            text_draft(
                "violet orchard",
                "2026-04-02T00:00:00",
                "2026-04-02T01:00:00",
            ),
        );
        let marker = genid();
        storage.publish_comb(entity! { &marker @ metadata::tag: &chunk })?;
        owner.close()?;

        let loaded = storage.load_comb()?;
        assert!(all_chunk_ids(&loaded.memory.memory.facts).contains(&chunk));
        assert_eq!(
            find!(id: Id, pattern!(&loaded.comb.facts, [{ ?id @ metadata::tag: &chunk }]))
                .collect::<Vec<_>>(),
            vec![marker.id]
        );
        // Search can rebuild over the frozen facts. Check both stored
        // covers explicitly so that fallback cannot hide a missed update.
        storage.load_with(|source, snapshot, label| {
            assert!(crate::memory::index::open_word(snapshot, source)?.is_some());
            assert!(crate::memory::index::open_trigram(snapshot, source)?.is_some());
            Ok((
                MemoryStorage::attach_collection(source, snapshot, label)?,
                (),
            ))
        })?;
        let hits = search_hits(storage, "primrose")?.hits;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].chunk, format!("{chunk:x}"));
        owner.close()
    }

    #[test]
    fn authored_memory_advances_the_view_a_reader_prepares() {
        let fixture = TestPile::new();
        let (succinct, rank9) = fixture
            .storage
            .with_pile(|pile, signer| {
                let source = open_configured(pile, MEMORY_SCOPE_ID, signer.verifying_key())?;
                let succinct = pile.attach(source, simple_to_succinct())?;
                Ok((succinct, pile.attach(source, raw_to_rank9(succinct))?))
            })
            .unwrap();
        let observe = || {
            fixture
                .storage
                .with_pile(|pile, signer| {
                    let snapshot = pollster::block_on(async {
                        drop(pile.maintain_attached(succinct, signer).await?);
                        pile.maintain_attached(rank9, signer).await
                    })?;
                    Ok(snapshot.read_facts(rank9)?)
                })
                .unwrap()
        };
        let first = publish_chunk(
            fixture.storage(),
            text_draft(
                "first eager memory",
                "2026-09-01T00:00:00",
                "2026-09-01T01:00:00",
            ),
        );
        let old_facts = observe();
        assert!(all_chunk_ids(&old_facts).contains(&first));
        let second = publish_chunk(
            fixture.storage(),
            text_draft(
                "second eager memory",
                "2026-09-01T01:00:00",
                "2026-09-01T02:00:00",
            ),
        );
        let facts = observe();
        assert_eq!(
            all_chunk_ids(&facts).into_iter().collect::<BTreeSet<_>>(),
            BTreeSet::from([first, second])
        );
        assert_eq!(all_chunk_ids(&old_facts), vec![first]);
    }

    #[test]
    fn memory_reads_and_creates_report_an_unavailable_selected_root_member() {
        let fixture = TestPile::new();
        let storage = fixture.storage();
        let memory = Memory::with_storage(fixture.storage.clone());
        let warm = publish_chunk(
            storage,
            text_draft(
                "already resident history",
                "2026-09-01T00:00:00",
                "2026-09-01T01:00:00",
            ),
        );
        let loaded = storage.load().unwrap();
        assert_eq!(
            resolve_chunk_id(&loaded, &format!("{warm:x}")).unwrap(),
            warm
        );
        let mut shown = String::new();
        memory
            .show(
                &format!("{warm:x}"),
                &mut Out::new(&mut |part| {
                    match part {
                        crate::out::Part::Text { text } => shown.push_str(&text),
                        other => panic!("expected journal text, got {other:?}"),
                    }
                    Ok(())
                }),
            )
            .unwrap();
        assert_eq!(shown, "already resident history\n");
        let range = parse_time_range("2026-09-15T05:50:00Z..2026-09-15T06:10:00Z").unwrap();
        let plain = memory
            .create("a new journal entry", Some(range), &[])
            .unwrap();
        let linked = memory
            .create(&format!("[earlier](memory:{warm:x})"), Some(range), &[])
            .unwrap();
        let loaded = storage.load().unwrap();
        assert_eq!(
            resolve_chunk_id(&loaded, &format!("{:x}", plain.id)).unwrap(),
            plain.id
        );
        assert_eq!(
            chunk_references(&loaded.memory.facts, linked.id),
            vec![warm]
        );
        let unknown = ufoid();
        let error = memory
            .create(
                &format!("[missing](memory:{:x})", unknown.id),
                Some(range),
                &[],
            )
            .unwrap_err();
        assert!(format!("{error:#}").contains("hard reference"));
        assert!(format!("{error:#}").contains("no chunk id matches"));

        let (source, cold) = fixture
            .storage
            .with_pile(|pile, signer| {
                let source = open_configured(pile, MEMORY_SCOPE_ID, signer.verifying_key())?;
                let (fragment, _) = memory_model::chunk_fragment(text_draft(
                    "unavailable historical member",
                    "2026-08-01T00:00:00",
                    "2026-08-01T01:00:00",
                ))?;
                let mut remote = MemoryRepo::default();
                let arriving = remote.commit(source, signer, fragment)?;
                let cold = Handle::<blobencodings::SimpleArchive>::from_hash(arriving.data());
                // Only the genuine signed record arrives, not its archive or
                // attachments. A warm view no longer covers this observation.
                pile.insert(CollectionRecord::Commit(arriving))?;
                let snapshot = pile.snapshot()?;
                assert!(source.admitted(&snapshot)?.contains(cold));
                assert!(!snapshot.contains_blob(cold)?);
                Ok((source, cold))
            })
            .unwrap();

        let selectors = BTreeSet::from([CollectionRecordSelector::Collection(source.handle())]);
        let before = fixture
            .storage
            .with_pile(|pile, _| Ok(pile.snapshot()?.select_records(&selectors)?))
            .unwrap();
        // A lookup answers from the foundations it could read (0f6f19e2): the
        // resident memory is still shown, and the omission is reported beside
        // it rather than refusing the whole view.
        shown.clear();
        let mut notes = Vec::new();
        memory
            .show(
                &format!("{warm:x}"),
                &mut Out::new(&mut |part| {
                    match part {
                        crate::out::Part::Text { text } => shown.push_str(&text),
                        crate::out::Part::Note { text } => notes.push(text),
                        other => panic!("expected journal text or a note, got {other:?}"),
                    }
                    Ok(())
                }),
            )
            .unwrap();
        assert_eq!(shown, "already resident history\n");
        // The omission travels with the answer as a note, so every frontend
        // (MCP included) sees that this view is incomplete.
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(
            notes[0].starts_with("1 foundation(s) of Memory could not be loaded"),
            "{notes:?}"
        );
        assert!(notes[0].contains(&hex::encode(cold.raw)), "{notes:?}");
        // Raw answer bytes stay separate from the same frontend-neutral
        // incomplete-view evidence; there is no fabricated terminal newline.
        let mut raw_parts = Vec::new();
        memory
            .raw(
                warm,
                &mut Out::new(&mut |part| {
                    raw_parts.push(part);
                    Ok(())
                }),
            )
            .unwrap();
        assert_eq!(
            raw_parts,
            vec![
                crate::out::Part::Note {
                    text: notes[0].clone()
                },
                crate::out::Part::Text {
                    text: "already resident history".into()
                },
            ]
        );
        // Reading changed nothing: no record, no fetched bytes, no want.
        fixture
            .storage
            .with_pile(|pile, _| {
                let after = pile.snapshot()?;
                assert_eq!(after.select_records(&selectors)?, before);
                assert!(!after.contains_blob(cold)?);
                assert_eq!(after.wants()?.count(), 0);
                Ok(())
            })
            .unwrap();
        // Journaling goes on while the foundation is away (2026-11-26): an
        // entry without links reads nothing, and a link to a resident memory
        // resolves against what is here.
        let later = memory
            .create("a later journal entry", Some(range), &[])
            .unwrap();
        let relinked = memory
            .create(
                &format!("[earlier again](memory:{warm:x})"),
                Some(range),
                &[],
            )
            .unwrap();
        let (loaded, unread) = storage.load_read().unwrap();
        assert_eq!(unread.members().collect::<Vec<_>>(), vec![cold]);
        assert_eq!(
            resolve_chunk_id(&loaded, &format!("{:x}", later.id)).unwrap(),
            later.id
        );
        assert_eq!(
            chunk_references(&loaded.memory.facts, relinked.id),
            vec![warm]
        );
        // A link that names nothing here fails, and says what could not be
        // loaded, since the target may be there.
        let error = memory
            .create(
                &format!("[missing](memory:{:x})", unknown.id),
                Some(range),
                &[],
            )
            .unwrap_err();
        let rendered = format!("{error:#}");
        assert!(rendered.contains("no chunk id matches"), "{rendered}");
        assert!(rendered.contains("could not be loaded"), "{rendered}");
        assert!(rendered.contains(&hex::encode(cold.raw)), "{rendered}");
        // The cover a wake reads keeps the resident journal and names the gap.
        let report = memory.context(&CoverOpts::plain(100_000)).unwrap();
        assert!(report.text.contains("already resident history"));
        assert!(
            report
                .diagnostics
                .iter()
                .any(|line| line.contains(&hex::encode(cold.raw))),
            "{:?}",
            report.diagnostics
        );
        // Only a write that supersedes what it saw still refuses.
        let incomplete = storage.load().err().expect("strict Memory view");
        let incomplete = incomplete
            .downcast_ref::<crate::storage::IncompleteAttachedRead>()
            .unwrap();
        assert_eq!(incomplete.unread.collection(), source);
        assert_eq!(incomplete.unread.members().collect::<Vec<_>>(), vec![cold]);
    }

    /// A stored read never parses the source, so a malformed raw foundation
    /// is pending to it like any other the index does not reach: the noted
    /// read names it and the strict read refuses it as unread. Malformed
    /// bytes in the selected attachment are a fault every read fails on.
    #[test]
    fn memory_names_a_raw_malformed_foundation_but_rejects_a_malformed_attachment() {
        let fixture = TestPile::new();
        let storage = fixture.storage();
        let memory = Memory::with_storage(fixture.storage.clone());
        let warm = publish_chunk(
            storage,
            text_draft(
                "resident before the fault",
                "2026-09-01T00:00:00",
                "2026-09-01T01:00:00",
            ),
        );
        let pending =
            crate::storage::residual_fixture::malformed_in(&fixture.storage, MEMORY_SCOPE_ID);
        let (_, unread) = storage.load_read().unwrap();
        assert_eq!(
            unread
                .members()
                .map(|handle| hex::encode(handle.raw))
                .collect::<Vec<_>>(),
            [pending.clone()]
        );
        let refused = storage
            .load()
            .err()
            .expect("a strict read refuses the pending foundation");
        assert!(
            crate::storage::residual_fixture::refuses_incomplete(&refused, &pending),
            "{refused:#}"
        );
        memory
            .show(&format!("{warm:x}"), &mut Out::new(&mut |_| Ok(())))
            .unwrap();

        crate::storage::residual_fixture::malformed_attachment_in(
            &fixture.storage,
            MEMORY_SCOPE_ID,
        );
        let error = memory
            .show(&format!("{warm:x}"), &mut Out::new(&mut |_| Ok(())))
            .unwrap_err();
        assert!(
            crate::storage::residual_fixture::is_fault(&error),
            "a fault is not an unread gap: {error:#}"
        );
        assert!(memory.context(&CoverOpts::plain(100_000)).is_err());
        assert!(storage.load_read().is_err());
    }

    /// What the resident maintainer does between a write and a read: carry
    /// each source and attach it into everything attached to it. The test is
    /// the maintainer here; reads never do this.
    fn maintainer_pass(fixture: &TestPile, scopes: &[Id]) {
        fixture
            .storage
            .with_store(|store, signer, runtime| {
                for &scope in scopes {
                    let source = open_configured(store, scope, signer.verifying_key())?;
                    runtime.block_on(crate::storage::maintain_downstream(store, source, signer))?;
                }
                Ok(())
            })
            .unwrap();
    }

    /// Reads do no upkeep. A memory committed with no upkeep, as one synced
    /// from another host arrives, is the read's named lag: the noted read
    /// answers without it, the strict read refuses naming it, and neither
    /// writes a byte. After the maintainer's pass both read it.
    #[test]
    fn memory_reads_write_nothing_name_their_lag_and_recover_after_upkeep() {
        let fixture = TestPile::new();
        let storage = fixture.storage();
        let warm = publish_chunk(
            storage,
            text_draft(
                "indexed by its writer",
                "2026-09-01T00:00:00",
                "2026-09-01T01:00:00",
            ),
        );
        let cold = ufoid();
        fixture
            .storage
            .with_pile(|pile, signer| {
                let source = open_configured(pile, MEMORY_SCOPE_ID, signer.verifying_key())?;
                pile.commit(source, signer, entity! { &cold @ metadata::tag: &cold })?;
                Ok(())
            })
            .unwrap();
        let tagged = |loaded: &LoadedMemory| {
            find!(id: Id, pattern!(&loaded.memory.facts, [{ ?id @ metadata::tag: &cold }])).count()
        };
        let bytes = || std::fs::metadata(&fixture.pile).unwrap().len();
        let before = bytes();

        let (loaded, unread) = storage.load_read().unwrap();
        assert_eq!(unread.len(), 1, "the unattached commit is the lag");
        assert_eq!(
            resolve_chunk_id(&loaded, &format!("{warm:x}")).unwrap(),
            warm
        );
        assert_eq!(tagged(&loaded), 0);
        let refused = storage.load().err().expect("a strict read refuses its lag");
        let incomplete = refused
            .downcast_ref::<crate::storage::IncompleteAttachedRead>()
            .unwrap_or_else(|| panic!("{refused:#}"));
        assert_eq!(incomplete.unread.len(), 1);
        assert_eq!(
            storage.load_read().unwrap().1.len(),
            1,
            "a read caught nothing up"
        );
        assert_eq!(bytes(), before, "a read wrote to the pile");

        maintainer_pass(&fixture, &[MEMORY_SCOPE_ID]);
        let (loaded, unread) = storage.load_read().unwrap();
        assert!(unread.is_empty());
        assert_eq!(tagged(&loaded), 1);
        assert_eq!(tagged(&storage.load().unwrap()), 1);
    }

    /// The Comb is read through its stored Rank9 index, not unioned, and
    /// strictly: a cursor commit the index does not reach refuses the read,
    /// writes nothing, and is read once the maintainer has carried it.
    #[test]
    fn the_comb_is_read_through_its_stored_index() {
        let fixture = TestPile::new();
        let storage = fixture.storage();
        let marker = ufoid();
        fixture
            .storage
            .with_pile(|pile, signer| {
                // Name Memory too, so the read below opens what exists.
                open_configured(pile, MEMORY_SCOPE_ID, signer.verifying_key())?;
                let source = open_configured(pile, DEFAULT_COMB_SCOPE_ID, signer.verifying_key())?;
                pile.commit(source, signer, entity! { &marker @ metadata::tag: &marker })?;
                Ok(())
            })
            .unwrap();
        let bytes = || std::fs::metadata(&fixture.pile).unwrap().len();
        let before = bytes();
        let refused = match storage.load_comb() {
            Ok(_) => panic!("a cursor read must refuse a Comb its index does not reach"),
            Err(error) => error,
        };
        let incomplete = refused
            .downcast_ref::<crate::storage::IncompleteAttachedRead>()
            .unwrap_or_else(|| panic!("{refused:#}"));
        assert_eq!(incomplete.unread.len(), 1);
        assert_eq!(bytes(), before, "a cursor read wrote to the pile");

        maintainer_pass(&fixture, &[DEFAULT_COMB_SCOPE_ID]);
        let comb = storage.load_comb().unwrap();
        assert_eq!(
            find!(id: Id, pattern!(&comb.comb.facts, [{ ?id @ metadata::tag: &marker }])).count(),
            1
        );
    }

    #[test]
    fn memory_auxiliary_views_report_unavailable_selected_root_members() {
        let fixture = TestPile::new();
        let storage = fixture.storage();
        let warm = publish_chunk(
            storage,
            text_draft(
                "resident auxiliary view test",
                "2026-09-01T00:00:00",
                "2026-09-01T01:00:00",
            ),
        );
        let marker = ufoid();
        let scopes = [
            MEMORY_SCOPE_ID,
            DEFAULT_COMB_SCOPE_ID,
            cognition_schema::DEFAULT_SCOPE_ID,
            archive_schema::DEFAULT_SCOPE_ID,
        ];
        let sources = fixture
            .storage
            .with_pile(|pile, signer| {
                scopes
                    .into_iter()
                    .map(|scope| {
                        let source = open_configured(pile, scope, signer.verifying_key())?;
                        pile.commit(source, signer, entity! { &marker @ metadata::tag: &marker })?;
                        Ok(source)
                    })
                    .collect::<Result<Vec<_>>>()
            })
            .unwrap();
        maintainer_pass(&fixture, &scopes);
        let context = storage.load().unwrap();
        let comb = storage.load_comb().unwrap();
        let provenance = storage.load_provenance().unwrap();
        for loaded in [&context, &comb.memory, &provenance.memory] {
            assert_eq!(
                resolve_chunk_id(loaded, &format!("{warm:x}")).unwrap(),
                warm
            );
        }
        assert_eq!(
            find!(id: Id, pattern!(&comb.comb.facts, [{ ?id @ metadata::tag: &marker }]))
                .collect::<Vec<_>>(),
            vec![*marker],
        );
        for facts in [&provenance.cognition.facts, &provenance.archive.facts] {
            assert_eq!(
                find!(id: Id, pattern!(facts, [{ ?id @ metadata::tag: &marker }]))
                    .collect::<Vec<_>>(),
                vec![*marker],
            );
        }

        let (cold, before) = fixture
            .storage
            .with_pile(|pile, signer| {
                let mut cold = Vec::new();
                let mut remote = MemoryRepo::default();
                for source in &sources {
                    let unrelated = ufoid();
                    let arriving = remote.commit(
                        *source,
                        signer,
                        entity! { &unrelated @ metadata::tag: &unrelated },
                    )?;
                    pile.insert(CollectionRecord::Commit(arriving))?;
                    cold.push(Handle::<blobencodings::SimpleArchive>::from_hash(
                        arriving.data(),
                    ));
                }
                let snapshot = pile.snapshot()?;
                for (source, handle) in sources.iter().zip(&cold) {
                    assert!(source.admitted(&snapshot)?.contains(*handle));
                    assert!(!snapshot.contains_blob(*handle)?);
                }
                let records = snapshot.records()?.collect::<Result<Vec<_>, _>>()?;
                Ok((cold, records))
            })
            .unwrap();
        // Provenance reads what is here and names each collection's gap.
        let provenance = storage.load_provenance().unwrap();
        assert_eq!(
            resolve_chunk_id(&provenance.memory, &format!("{warm:x}")).unwrap(),
            warm
        );
        assert_eq!(provenance.unread.len(), 3, "{:?}", provenance.unread);
        for ((note, label), handle) in provenance
            .unread
            .iter()
            .zip(["Memory", "Cognition", "Archive"])
            .zip([cold[0], cold[2], cold[3]])
        {
            assert!(
                note.contains(&format!("of {label} could not be loaded")),
                "{note}"
            );
            assert!(note.contains(&hex::encode(handle.raw)), "{note}");
        }
        for error in [
            storage.load().err().expect("incomplete memory view"),
            storage.load_comb().err().expect("incomplete comb view"),
        ] {
            let incomplete = error
                .downcast_ref::<crate::storage::IncompleteAttachedRead>()
                .unwrap();
            // Every operation first needs the Memory facts, so its missing
            // selected foundation must be reported, not a partial warm view.
            assert_eq!(incomplete.unread.collection(), sources[0]);
            assert_eq!(
                incomplete.unread.members().collect::<Vec<_>>(),
                vec![cold[0]]
            );
        }
        fixture
            .storage
            .with_pile(|pile, _| {
                let snapshot = pile.snapshot()?;
                assert_eq!(snapshot.records()?.collect::<Result<Vec<_>, _>>()?, before);
                for handle in cold {
                    assert!(!snapshot.contains_blob(handle)?);
                }
                assert_eq!(snapshot.wants()?.count(), 0);
                Ok(())
            })
            .unwrap();
    }
    #[test]
    fn replay_batch_never_splits_one_start_coordinate() {
        let ids: Vec<Id> = (1u8..=5).map(|byte| Id::new([byte; 16]).unwrap()).collect();
        let batch = vec![
            (10, 11, ids[0]),
            (20, 24, ids[1]),
            (20, 23, ids[2]),
            (20, 22, ids[3]),
            (30, 31, ids[4]),
        ];
        assert_eq!(replay_take_count(&batch, 0), 0);
        assert_eq!(replay_take_count(&batch, 1), 1);
        assert_eq!(replay_take_count(&batch, 2), 4);
        assert_eq!(replay_take_count(&batch, 3), 4);
        assert_eq!(replay_take_count(&batch, 5), 5);
        assert_eq!(replay_take_count(&batch, 99), 5);
    }

    #[test]
    fn historical_aliases_resolve_to_their_exact_episode() {
        let pile = TestPile::new();
        let storage = pile.storage();
        let alias = Id::new([0x71; 16]).unwrap();
        let mut draft = text_draft(
            "migrated revision",
            "2026-03-01T00:00:00",
            "2026-03-01T01:00:00",
        );
        draft.aliases.insert(alias);
        let intrinsic = publish_chunk(storage, draft);
        let loaded = storage.load().unwrap();
        assert_eq!(
            resolve_chunk_id(&loaded, &format!("{alias:x}")).unwrap(),
            intrinsic
        );
        assert_eq!(
            resolve_chunk_id(&loaded, &format!("{alias:x}")[..12]).unwrap(),
            intrinsic
        );
    }

    /// An exact id names its own chunk, also when another chunk carries that
    /// id as a historical alias. A shorter prefix of both stays ambiguous.
    #[test]
    fn an_exact_id_names_its_own_chunk_before_any_alias() {
        let pile = TestPile::new();
        let storage = pile.storage();
        let draft = || {
            text_draft(
                "one text, two chunks",
                "2026-03-01T00:00:00",
                "2026-03-01T01:00:00",
            )
        };
        let own = publish_chunk(storage, draft());
        let mut twin = draft();
        twin.start_at = point("2026-03-01T00:30:00");
        twin.aliases.insert(own);
        let twin = publish_chunk(storage, twin);
        let loaded = storage.load().unwrap();
        assert_eq!(resolve_chunk_id(&loaded, &format!("{own:x}")).unwrap(), own);
        assert_eq!(
            resolve_chunk_id(&loaded, &format!("{twin:x}")).unwrap(),
            twin
        );
        assert!(resolve_chunk_id(&loaded, &format!("{own:x}")[..31]).is_err());
    }

    #[test]
    fn lexical_search_is_rebuilt_from_the_frozen_memory_view() {
        let pile = TestPile::new();
        let storage = pile.storage();
        let matching = publish_chunk(
            storage,
            text_draft(
                "cobalt narwhal migration",
                "2026-04-01T00:00:00",
                "2026-04-01T01:00:00",
            ),
        );
        let unrelated = publish_chunk(
            storage,
            text_draft(
                "violet orchard",
                "2026-04-02T00:00:00",
                "2026-04-02T01:00:00",
            ),
        );
        let loaded = storage.load().unwrap();
        let scores = crate::memory_cover::lexical_relevance_scores(
            &loaded.memory.facts,
            &loaded.memory.reader,
            "cobalt narwhal",
            &crate::memory_cover::all_chunk_ids(&loaded.memory.facts),
        )
        .unwrap();
        assert!(scores.get(&matching).copied().unwrap_or_default() > 0.0);
        assert_eq!(scores.get(&unrelated), None);
    }

    /// A fresh cover-state dir under the system temp dir, removed on drop —
    /// the tests never touch the real `~/.cache/faculties/cover/`.
    struct TestStateDir(PathBuf);

    impl TestStateDir {
        fn new() -> Self {
            Self(std::env::temp_dir().join(format!("faculties-memory-cover-state-{}", ufoid().id)))
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestStateDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Walk `cover continue` steps until the final chunk, returning the
    /// emitted chunk texts in order.
    fn walk_chunks(dir: &Path) -> Vec<String> {
        let mut out = Vec::new();
        loop {
            match cover_advance(dir).expect("advance cover") {
                CoverStep::Chunk { text, complete, .. } => {
                    out.push(text);
                    if complete {
                        return out;
                    }
                }
                CoverStep::AlreadyComplete { .. } => return out,
            }
        }
    }

    #[test]
    fn cover_chunks_reassemble_byte_for_byte() {
        let state = TestStateDir::new();
        // Multi-byte characters spread across chunk boundaries: 7-char chunks
        // land inside the em-dashes unless slicing is character-aware.
        let cover = "memory context — 3 chunk(s)\n\nalpha — beta\ngamma — delta\n";
        let (chunks, total) =
            cover_write_state(state.path(), cover, 7, "t".to_string()).expect("write cover state");
        assert_eq!(total, cover.chars().count());
        assert_eq!(chunks, cover_chunk_count(total, 7));

        let emitted = walk_chunks(state.path());
        assert_eq!(emitted.len(), chunks);
        assert_eq!(emitted.concat(), cover, "reassembly must be byte-for-byte");
        // Every chunk but the last is exactly chunk_chars characters.
        for text in &emitted[..emitted.len() - 1] {
            assert_eq!(text.chars().count(), 7);
        }
    }

    #[test]
    fn cover_status_flips_and_reset_rearms() {
        let state = TestStateDir::new();
        cover_write_state(state.path(), "0123456789", 4, "t".to_string()).expect("write");

        // Fresh cover: incomplete, nothing loaded (exit code 1 in the CLI).
        let (line, complete) = cover_status_line(state.path()).expect("status");
        assert_eq!(line, "complete=false loaded=0/3 chars=0/10");
        assert!(!complete);

        // First chunk: 1/3, chars 0..4, not yet complete.
        match cover_advance(state.path()).expect("advance") {
            CoverStep::Chunk {
                index,
                chunks,
                start_char,
                end_char,
                text,
                complete,
            } => {
                assert_eq!((index, chunks, start_char, end_char), (1, 3, 0, 4));
                assert_eq!(text, "0123");
                assert!(!complete);
            }
            CoverStep::AlreadyComplete { .. } => panic!("expected a chunk"),
        }
        let (line, complete) = cover_status_line(state.path()).expect("status");
        assert_eq!(line, "complete=false loaded=1/3 chars=4/10");
        assert!(!complete);

        // Drain the rest: status flips to complete (exit code 0 in the CLI).
        walk_chunks(state.path());
        let (line, complete) = cover_status_line(state.path()).expect("status");
        assert_eq!(line, "complete=true loaded=3/3 chars=10/10");
        assert!(complete);

        // A further continue is the idempotent nothing-to-do marker.
        match cover_advance(state.path()).expect("advance") {
            CoverStep::AlreadyComplete { chunks } => assert_eq!(chunks, 3),
            CoverStep::Chunk { .. } => panic!("expected AlreadyComplete"),
        }

        // Reset re-arms the cursor without touching the stored cover.
        let pending = cover_reset_cursor(state.path()).expect("reset");
        assert_eq!(pending, 3);
        let (line, complete) = cover_status_line(state.path()).expect("status");
        assert_eq!(line, "complete=false loaded=0/3 chars=0/10");
        assert!(!complete);
        assert_eq!(walk_chunks(state.path()).concat(), "0123456789");
    }

    #[test]
    fn cover_missing_state_semantics() {
        let state = TestStateDir::new();
        // Status on a never-started session reads incomplete (hook blocks)…
        let (line, complete) = cover_status_line(state.path()).expect("status");
        assert_eq!(line, "complete=false loaded=0/0 chars=0/0");
        assert!(!complete);
        // …while continue and reset refuse outright: there is nothing to read.
        assert!(cover_advance(state.path()).is_err());
        assert!(cover_reset_cursor(state.path()).is_err());
    }

    #[test]
    fn cover_start_generates_the_context_cover_from_a_pile() {
        let pile = TestPile::new();
        let storage = pile.storage();
        // Seed a coarse apex over two fine day-chunks: enough space lets the
        // density sampler recall both scales without making either mandatory.
        let apex = (
            parse_tai_timestamp("2026-01-01T00:00:00").unwrap(),
            parse_tai_timestamp("2026-01-03T00:00:00").unwrap(),
        );
        let loaded = storage.load().expect("load empty collections");
        create_chunk(
            storage,
            &loaded,
            "apex: two days of cover-cursor work",
            apex,
            &[],
            apex.1,
        )
        .expect("create apex");
        let day1 = (
            parse_tai_timestamp("2026-01-01T00:00:00").unwrap(),
            parse_tai_timestamp("2026-01-02T00:00:00").unwrap(),
        );
        let loaded = storage.load().expect("reload after apex");
        create_chunk(
            storage,
            &loaded,
            "day one: built the state machine",
            day1,
            &[],
            day1.1,
        )
        .expect("create day one");
        let day2 = (
            parse_tai_timestamp("2026-01-02T00:00:00").unwrap(),
            parse_tai_timestamp("2026-01-03T00:00:00").unwrap(),
        );
        let loaded = storage.load().expect("reload after day one");
        create_chunk(
            storage,
            &loaded,
            "day two: wired the hooks",
            day2,
            &[],
            day2.1,
        )
        .expect("create day two");

        // The exact text `memory context --chars 10000` would print.
        let loaded = storage.load().expect("load seeded collections");
        let cover =
            build_context_cover(&loaded, 10_000, 0, None, None, None, DEFAULT_SIM_THRESHOLD)
                .expect("build context cover");
        // The status header now goes to stderr, not into the returned/ingested
        // cover text (prefix-stability + ranges-are-the-drill-key de-noise).
        assert!(!cover.contains("memory context — "));
        assert!(cover.contains("day one: built the state machine"));
        assert!(cover.contains("day two: wired the hooks"));

        // Store + walk exactly as `cover start` / `cover continue` do.
        let state = TestStateDir::new();
        let (chunks, total) =
            cover_write_state(state.path(), &cover, 50, "t".to_string()).expect("write");
        assert_eq!(total, cover.chars().count());
        let emitted = walk_chunks(state.path());
        assert_eq!(emitted.len(), chunks);
        assert_eq!(
            emitted.concat(),
            cover,
            "chunk reassembly must equal the stored cover"
        );
    }

    fn seed_cover_cost_fixture(pile: &TestPile) -> LoadedMemory {
        let storage = pile.storage();
        publish_chunk(
            storage,
            text_draft("root", "2026-05-01T00:00:00", "2026-05-03T00:00:00"),
        );
        publish_chunk(
            storage,
            text_draft("one", "2026-05-01T00:00:00", "2026-05-02T00:00:00"),
        );
        publish_chunk(
            storage,
            text_draft("two", "2026-05-02T00:00:00", "2026-05-03T00:00:00"),
        );
        storage.load().expect("load cost fixture")
    }

    #[test]
    fn render_report_preserves_legacy_cover_bytes_at_charged_boundaries() {
        let pile = TestPile::new();
        let loaded = seed_cover_cost_fixture(&pile);
        for budget in [0, 47, 48, 139, 145, 1000] {
            for overhead in [0, 2, 50] {
                let mut options = CoverOpts::plain(budget);
                options.chunk_overhead = overhead;
                let report = crate::memory_cover::render_cover_report(
                    &loaded.memory.facts,
                    &loaded.memory.reader,
                    &options,
                    &mut |_| Ok(None),
                )
                .unwrap();
                let old_entrypoint = crate::memory_cover::render_cover(
                    &loaded.memory.facts,
                    &loaded.memory.reader,
                    &options,
                    &mut |_| Ok(None),
                )
                .unwrap();
                assert_eq!(report.text, old_entrypoint);
                assert!(!report.text.contains("memory context —"));
                assert_eq!(report.diagnostics.len(), 1);
            }
        }
    }

    #[test]
    fn chunk_overhead_can_keep_an_otherwise_affordable_split_coarse() {
        let pile = TestPile::new();
        let loaded = seed_cover_cost_fixture(&pile);

        // Rendered costs include 43 framing characters: root=47 and each
        // child=46. This budget admits all three.
        let cover = |overhead| {
            build_context_cover(
                &loaded,
                1_200,
                overhead,
                None,
                None,
                None,
                DEFAULT_SIM_THRESHOLD,
            )
            .expect("recollection")
        };
        let intrinsic = cover(0);
        assert!(["root", "one", "two"]
            .iter()
            .all(|text| intrinsic.contains(text)));

        // Charging 250 per selected chunk leaves the same budget room for
        // fewer of them, and the rendered text of those is unchanged.
        let charged = cover(250);
        let kept = rendered_ranges(&charged).len();
        assert!(kept >= 1 && kept < 3, "{charged}");
        assert!(!charged.contains("250"));
    }

    #[test]
    fn chunk_overhead_is_charged_once_per_selected_chunk() {
        let pile = TestPile::new();
        let loaded = seed_cover_cost_fixture(&pile);

        // The cheapest memory costs 46 + one overhead(2) = 48, and no slot of
        // a 48 character budget is that wide.
        let below_first =
            build_context_cover(&loaded, 48, 2, None, None, None, DEFAULT_SIM_THRESHOLD)
                .expect("an empty in-budget recollection");
        assert!(below_first.is_empty());

        // The root plus both children cost 49 + 48 + 48 = 145.
        let mut options = CoverOpts::plain(1_200);
        options.chunk_overhead = 2;
        let report = crate::memory_cover::render_cover_report(
            &loaded.memory.facts,
            &loaded.memory.reader,
            &options,
            &mut |_| Ok(None),
        )
        .unwrap();
        assert_eq!(report.entries.len(), 3);
        assert!(
            report.diagnostics[0].contains("~145 of 1200 characters"),
            "{:?}",
            report.diagnostics
        );
    }

    fn rendered_ranges(cover: &str) -> Vec<&str> {
        cover
            .lines()
            .map(str::trim)
            .filter(|line| line.starts_with("2026-") && line.contains(".."))
            .collect()
    }

    /// Context may recall a different account of the exact same moment, but it
    /// must not turn the moment into a different autobiography. This exercises
    /// both halves of that invariant end-to-end:
    ///
    /// - exact-span alternatives collapse to one structural position;
    /// - choosing a differently-sized, query-relevant alternative leaves every
    ///   selected temporal range unchanged across binding and non-binding
    ///   budgets.
    #[test]
    fn about_only_selects_within_equal_span_positions() {
        let pile = TestPile::new();
        let storage = pile.storage();
        let write = |summary: &str, start: &str, end: &str| {
            publish_chunk(storage, text_draft(summary, start, end))
        };

        write("root", "2026-06-01T00:00:00", "2026-06-05T00:00:00");
        let amber = "amber ".repeat(3);
        let cobalt = "cobalt ".repeat(10);
        let amber_id = write(&amber, "2026-06-01T00:00:00", "2026-06-03T00:00:00");
        // One account was written with the retired lens. It is an ordinary
        // alternative for the same moment, both for plain recall and for
        // situated selection.
        let cobalt_id = publish_legacy_lens_chunk(
            storage,
            &cobalt,
            "2026-06-01T00:00:00",
            "2026-06-03T00:00:00",
            "colours",
        );
        write(
            &"recent ".repeat(10),
            "2026-06-03T00:00:00",
            "2026-06-05T00:00:00",
        );
        for (summary, start, end) in [
            (
                "old-left ".repeat(14),
                "2026-06-01T00:00:00",
                "2026-06-02T00:00:00",
            ),
            (
                "old-right ".repeat(14),
                "2026-06-02T00:00:00",
                "2026-06-03T00:00:00",
            ),
            (
                "new-left ".repeat(14),
                "2026-06-03T00:00:00",
                "2026-06-04T00:00:00",
            ),
            (
                "new-right ".repeat(14),
                "2026-06-04T00:00:00",
                "2026-06-05T00:00:00",
            ),
        ] {
            write(&summary, start, end);
        }

        let loaded = storage.load().expect("load cover fixture");
        let (query, contextual_summary, plain_summary) = if amber_id < cobalt_id {
            ("cobalt", cobalt.as_str(), amber.as_str())
        } else {
            ("amber", amber.as_str(), cobalt.as_str())
        };
        let render = |about| {
            build_context_cover(&loaded, 10_000, 0, about, None, None, DEFAULT_SIM_THRESHOLD)
                .expect("render cover")
        };

        // With enough room the equal-span position is recalled. The plain
        // projection deterministically selects the least-id account and
        // context substitutes the relevant account without moving the range.
        let plain = render(None);
        let contextual = render(Some(query));
        assert_eq!(rendered_ranges(&plain), rendered_ranges(&contextual));
        assert!(plain.contains(plain_summary.trim_end()));
        assert!(!plain.contains(contextual_summary.trim_end()));
        assert!(contextual.contains(contextual_summary.trim_end()));
        assert!(!contextual.contains(plain_summary.trim_end()));
    }

    /// Provenance reads an Archive projection's own source time, falls back
    /// to its projected block's time only when the projection has none, and
    /// answers only tagged projections inside the inclusive range, in time
    /// order.
    #[test]
    fn archive_projections_in_range_prefer_source_time() {
        use triblespace::core::trible::Trible;
        let id = |byte: u8| Id::new([byte; 16]).unwrap();
        let tag = metadata::tag.id();
        let kind: Inline<inlineencodings::GenId> =
            archive_schema::source_projection::KIND.to_inline();
        let source = archive_schema::source_projection::source_timestamp.id();
        let projects = archive_schema::source_projection::projects_to.id();
        let stamped = archive_schema::block::timestamp.id();
        let early = point("2026-10-31T10:00:00");
        let late = point("2026-10-31T10:30:00");
        let outside = point("2026-10-31T12:00:00");
        let mut facts = TribleSet::new();
        for (entity, attribute, value) in [
            // 1: own time in range, block 11 outside: its own time.
            (1, source, late),
            (11, stamped, outside),
            // 2 and 5: no own time, block 12 in range: the block's time.
            (12, stamped, early),
            // 3: own time outside, block 13 inside: excluded.
            (3, source, outside),
            (13, stamped, early),
            // 4: untagged, own time in range: excluded.
            (4, source, early),
        ] {
            facts.insert(&Trible::force(&id(entity), &attribute, &value));
        }
        for (projection, block) in [(1, 11), (2, 12), (3, 13), (5, 12)] {
            let block: Inline<inlineencodings::GenId> = id(block).to_inline();
            facts.insert(&Trible::force(&id(projection), &projects, &block));
        }
        for projection in [1, 2, 3, 5] {
            facts.insert(&Trible::force(&id(projection), &tag, &kind));
        }
        let start = parse_tai_timestamp("2026-10-31T09:00:00").unwrap();
        let end = parse_tai_timestamp("2026-10-31T11:00:00").unwrap();
        let mut found = find_archive_in_range(&facts, start, end);
        // Equal times have no defined order between them.
        found[..2].sort_by_key(|(id, _)| *id);
        assert_eq!(found, [(id(2), early), (id(5), early), (id(1), late)]);
    }

    #[test]
    fn pending_visual_impressions_and_read_image_bytes_roundtrip_with_active_mldsa_key() {
        use triblespace::core::{signing::SCHEME_ML_DSA_44, signing_key_file};

        let dir = tempfile::tempdir().unwrap();
        let pile = dir.path().join("self.pile");
        std::fs::File::create(&pile).unwrap();
        let key = dir.path().join("self.key");
        signing_key_file::init_typed(&key, SCHEME_ML_DSA_44).unwrap();
        let storage = crate::storage::Storage::shared_local(pile, Some(key));
        let mem = Memory::with_storage(storage.clone());

        let img1_bytes = b"\x89PNG\r\n\x1a\nfake-png-1".to_vec();
        let img2_bytes = b"\x89PNG\r\n\x1a\nfake-png-2".to_vec();
        let r1 = (
            parse_tai_timestamp("2026-06-30T15:31:00").unwrap(),
            parse_tai_timestamp("2026-06-30T15:31:00").unwrap(),
        );
        let r2 = (
            parse_tai_timestamp("2026-07-01T10:00:00").unwrap(),
            parse_tai_timestamp("2026-07-01T10:00:03").unwrap(),
        );
        let wordless = mem.image(&img1_bytes, r1).unwrap();
        let cued = mem
            .create_by_with_image(
                "orange mug beside the lamp",
                Some(r2),
                &[],
                None,
                Some(&img2_bytes),
            )
            .unwrap();
        let withdrawn = mem.image(b"\x89PNG\r\n\x1a\nwithdrawn", r2).unwrap();
        mem.correct(
            &format!("{:x}", withdrawn.id),
            CorrectionAction::Withdraw,
            None,
        )
        .unwrap();

        let model_root = Id::new([0x42; 16]).unwrap();
        let (pending, diags) = mem.pending_visual_impressions(model_root).unwrap();
        assert!(diags.is_empty(), "unexpected diagnostics: {diags:?}");
        assert_eq!(pending.len(), 2);
        assert_eq!(pending[0].chunk_id, cued.id);
        assert_eq!(
            pending[0].summary.as_deref(),
            Some("orange mug beside the lamp")
        );
        assert_eq!(mem.read_image_bytes(pending[0].image).unwrap(), img2_bytes);
        assert_eq!(pending[1].chunk_id, wordless.id);
        assert_eq!(pending[1].summary, None);
        assert_eq!(mem.read_image_bytes(pending[1].image).unwrap(), img1_bytes);

        mem.attach_visual_impression(
            cued.id,
            model_root,
            &vec![0xAB; 1296],
            Some(pending[0].image),
            "nvfp4-hybrid-allvis-v1",
            memory_model::VisualImpressionOrigin::Backfill,
        )
        .unwrap();
        let (pending_after, _) = mem.pending_visual_impressions(model_root).unwrap();
        assert_eq!(pending_after.len(), 1);
        assert_eq!(pending_after[0].chunk_id, wordless.id);

        mem.attach_visual_impression(
            wordless.id,
            model_root,
            &vec![0xCD; 1296],
            Some(pending[1].image),
            "nvfp4-spatial-v1",
            memory_model::VisualImpressionOrigin::Backfill,
        )
        .unwrap();
        let (pending_done, _) = mem.pending_visual_impressions(model_root).unwrap();
        assert!(pending_done.is_empty());

        storage.close().unwrap();
    }
}
