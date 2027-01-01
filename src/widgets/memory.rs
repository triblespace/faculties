//! Read-only GORBIE-embeddable viewer for the `memory` faculty.
//!
//! Memory chunks are immutable episodes. This widget projects the maintained
//! Memory collection and shows the most-recent N chunks as cards. Multiple
//! tellings of the same moment coexist; presentation order does not choose a
//! current truth.
//!
//! Each card:
//! - colored header with the time range (start → end), span chip,
//!   and a `· N REFS` count when present;
//! - paper body with a compact preview of the summary text; when either
//!   preview clips it, a collapsed "FULL TEXT" section holds the complete
//!   original text, opened per telling and kept in this panel, so a new
//!   workspace selection (a new panel) starts collapsed;
//! - footer line with the opaque chunk id and provenance markers
//!   (`☞ exec` / `☞ msg`) when the chunk is anchored to an exec
//!   result or archived message.
//!
//! v1 limits: no archive-message blob resolution (only the link is shown), no
//! time-range filter.
//!
//! ```ignore
//! let mut panel = MemoryViewer::default();
//! panel.render(ctx, memory_ws);
//! ```

use std::collections::{BTreeSet, HashSet};

use chrono::{DateTime, Datelike, NaiveDate, TimeZone, Timelike, Utc};
use hifitime::Epoch;

use GORBIE::prelude::CardCtx;
use GORBIE::themes::{blend, colorhash};

use crate::memory::{self};
use crate::memory_cover::{chunk_about_archive_message, chunk_about_exec_result, chunk_references};
use crate::schemas::memory::{ctx, KIND_CHUNK_ID};
use crate::widgets::storage::{DatasetRevision, DatasetView};
use triblespace::core::id::Id;
use triblespace::core::metadata;
use triblespace::prelude::*;

/// How many of the most-recent chunks to keep in the rendered snapshot.
/// Bounded so the widget stays responsive when a long-running agent
/// has accumulated thousands of chunks — older ones are still in the
/// pile, but the CLI is the right tool for time-range archeology.
const MAX_CHUNKS: usize = 40;

// ── Palette ──────────────────────────────────────────────────────────

fn color_muted(ui: &egui::Ui) -> egui::Color32 {
    if ui.visuals().dark_mode {
        egui::Color32::from_rgb(0x9a, 0x9a, 0x9a)
    } else {
        egui::Color32::from_rgb(0x6a, 0x6a, 0x6a)
    }
}

fn color_frame(ui: &egui::Ui) -> egui::Color32 {
    if ui.visuals().dark_mode {
        egui::Color32::from_rgb(0x29, 0x32, 0x36)
    } else {
        egui::Color32::from_rgb(0xec, 0xec, 0xec)
    }
}

fn chunk_color(id: Id) -> egui::Color32 {
    colorhash::ral_categorical(id.as_ref())
}

// ── Row struct ───────────────────────────────────────────────────────

#[derive(Clone, Debug)]
struct ChunkRow {
    id: Id,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    summary: String,
    /// The stored text this telling was read from; `None` for an image
    /// memory. Two tellings under one chunk id differ here.
    summary_handle: Option<memory::TextHandle>,
    reference_count: usize,
    about_exec_result: Option<Id>,
    about_archive_message: Option<Id>,
}

impl ChunkRow {
    fn span_seconds(&self) -> i64 {
        (self.end - self.start).num_seconds().max(0)
    }

    /// Which telling a card shows: the chunk and the text it was read from.
    fn telling(&self) -> Telling {
        (self.id, self.summary_handle)
    }
}

type Telling = (Id, Option<memory::TextHandle>);

struct MemorySnapshot {
    cached_revision: DatasetRevision,
    chunks: Vec<ChunkRow>,
    /// Total chunk count regardless of MAX_CHUNKS clamp — surfaced in
    /// the section header so the user can tell when they're seeing a
    /// truncated window.
    total: usize,
}

// ── Snapshot ─────────────────────────────────────────────────────────

impl MemorySnapshot {
    fn refresh(dataset: DatasetView<'_>) -> Self {
        let space = dataset.facts;
        let mut chunks = Vec::new();
        for (id, start, end) in find!(
            (
                id: Id,
                start: Inline<inlineencodings::NsTAIInterval>,
                end: Inline<inlineencodings::NsTAIInterval>
            ),
            pattern!(space, [{
                ?id @ metadata::tag: &KIND_CHUNK_ID,
                ctx::start_at: ?start,
                ctx::end_at: ?end,
            }])
        ) {
            let Ok((start, _)): Result<(Epoch, Epoch), _> = start.try_from_inline() else {
                continue;
            };
            let Ok((end, _)): Result<(Epoch, Epoch), _> = end.try_from_inline() else {
                continue;
            };
            let (Some(start), Some(end)) = (epoch_to_chrono(start), epoch_to_chrono(end)) else {
                continue;
            };
            if end < start {
                continue;
            }

            let summary_handles: BTreeSet<memory::TextHandle> = find!(
                handle: memory::TextHandle,
                pattern!(space, [{ id @ ctx::summary: ?handle }])
            )
            .collect();
            let summaries = if summary_handles.is_empty() {
                vec![(None, "Image memory".to_owned())]
            } else {
                summary_handles
                    .into_iter()
                    .map(|handle| {
                        let text = memory::read_text(dataset.reader, handle)
                            .unwrap_or_else(|_| "[summary unavailable]".to_owned());
                        (Some(handle), text)
                    })
                    .collect()
            };
            for (summary_handle, summary) in summaries {
                chunks.push(ChunkRow {
                    id,
                    start,
                    end,
                    summary,
                    summary_handle,
                    reference_count: chunk_references(space, id).len(),
                    about_exec_result: chunk_about_exec_result(space, id),
                    about_archive_message: chunk_about_archive_message(space, id),
                });
            }
        }
        chunks.sort_by(|left, right| {
            (
                left.id,
                left.start,
                left.end,
                left.summary_handle,
                &left.summary,
            )
                .cmp(&(
                    right.id,
                    right.start,
                    right.end,
                    right.summary_handle,
                    &right.summary,
                ))
        });
        chunks.dedup_by(|left, right| {
            left.id == right.id
                && left.start == right.start
                && left.end == right.end
                && left.summary_handle == right.summary_handle
                && left.summary == right.summary
        });
        let total = chunks.len();

        // Newest-first is presentation only. The id tie-break makes equal
        // spans deterministic without choosing between coexisting episodes.
        chunks.sort_by(|a, b| b.start.cmp(&a.start).then_with(|| a.id.cmp(&b.id)));
        chunks.truncate(MAX_CHUNKS);

        MemorySnapshot {
            cached_revision: dataset.revision,
            chunks,
            total,
        }
    }
}

fn epoch_to_chrono(e: Epoch) -> Option<DateTime<Utc>> {
    let secs = e.to_unix_seconds();
    if !secs.is_finite() {
        return None;
    }
    let whole = secs.floor();
    if whole < i64::MIN as f64 || whole > i64::MAX as f64 {
        return None;
    }
    let nanos = ((secs - whole) * 1e9).round().clamp(0.0, 999_999_999.0) as u32;
    Utc.timestamp_opt(whole as i64, nanos).single()
}

// ── Time / span formatting ──────────────────────────────────────────

fn format_chunk_range(start: DateTime<Utc>, end: DateTime<Utc>) -> String {
    if start.date_naive() == end.date_naive() {
        format!(
            "{} {:02}:{:02} → {:02}:{:02}",
            short_date(start.date_naive()),
            start.hour(),
            start.minute(),
            end.hour(),
            end.minute(),
        )
    } else {
        format!(
            "{} {:02}:{:02} → {} {:02}:{:02}",
            short_date(start.date_naive()),
            start.hour(),
            start.minute(),
            short_date(end.date_naive()),
            end.hour(),
            end.minute(),
        )
    }
}

fn short_date(d: NaiveDate) -> String {
    let weekday = d.format("%a").to_string().to_uppercase();
    let month = d.format("%b").to_string().to_uppercase();
    format!("{weekday} {} {month}", d.day())
}

fn format_span(secs: i64) -> String {
    let s = secs.max(1);
    if s >= 86_400 {
        let d = s as f32 / 86_400.0;
        if d >= 10.0 {
            format!("{d:.0}D")
        } else {
            format!("{d:.1}D")
        }
    } else if s >= 3_600 {
        let h = s as f32 / 3_600.0;
        if h >= 10.0 {
            format!("{h:.0}H")
        } else {
            format!("{h:.1}H")
        }
    } else if s >= 60 {
        format!("{}M", s / 60)
    } else {
        format!("{s}S")
    }
}

fn id_hex(id: Id) -> String {
    format!("{id:x}")
}

/// `text` cut to `max_chars` characters (the ellipsis included), and
/// whether anything was cut.
fn clip_chars(text: &str, max_chars: usize) -> (String, bool) {
    if text.chars().count() > max_chars {
        let truncated: String = text.chars().take(max_chars.saturating_sub(1)).collect();
        (format!("{truncated}…"), true)
    } else {
        (text.to_string(), false)
    }
}

/// The compact header preview: the first line, clipped.
fn first_line(text: &str, max_chars: usize) -> (String, bool) {
    clip_chars(text.lines().next().unwrap_or("").trim_start(), max_chars)
}

const HEADER_PREVIEW_CHARS: usize = 90;
const BODY_PREVIEW_CHARS: usize = 180;

/// Whether the two compact previews leave out part of `text`, so the card
/// offers the full original.
fn preview_clips(text: &str) -> bool {
    first_line(text, HEADER_PREVIEW_CHARS).1 || body_rest(text, BODY_PREVIEW_CHARS).1
}

fn full_text_label(text: &str) -> String {
    let chars = text.chars().count();
    format!(
        "FULL TEXT · {chars} CHAR{}",
        if chars == 1 { "" } else { "S" }
    )
}

// ── Widget ───────────────────────────────────────────────────────────

pub struct MemoryViewer {
    snapshot: Option<MemorySnapshot>,
    /// Tellings whose full text is open. Kept in the panel, not in egui
    /// memory: the host builds a new panel for each workspace selection, so
    /// what was open in one workspace never opens in another.
    full_text_open: HashSet<Telling>,
}

impl Default for MemoryViewer {
    fn default() -> Self {
        Self {
            snapshot: None,
            full_text_open: HashSet::new(),
        }
    }
}

impl MemoryViewer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn render(&mut self, ctx: &mut CardCtx<'_>, dataset: DatasetView<'_>) {
        let need_refresh = match self.snapshot.as_ref() {
            None => true,
            Some(l) => l.cached_revision != dataset.revision,
        };
        if need_refresh {
            let snapshot = MemorySnapshot::refresh(dataset);
            self.full_text_open
                .retain(|key| snapshot.chunks.iter().any(|row| row.telling() == *key));
            self.snapshot = Some(snapshot);
        }

        ctx.section("Memory", |ctx| {
            let Some(snapshot) = self.snapshot.as_ref() else {
                return;
            };
            let full_text_open = &mut self.full_text_open;

            ctx.grid(|g| {
                g.full(|ctx| {
                    let ui = ctx.ui_mut();
                    let shown = snapshot.chunks.len();
                    let label = if shown < snapshot.total {
                        format!(
                            "SHOWING {shown} OF {} MEMORY CHUNKS (NEWEST FIRST)",
                            snapshot.total,
                        )
                    } else {
                        format!("{shown} MEMORY CHUNK{}", if shown == 1 { "" } else { "S" },)
                    };
                    ui.label(
                        egui::RichText::new(label)
                            .monospace()
                            .strong()
                            .small()
                            .color(color_muted(ui)),
                    );
                });

                if snapshot.chunks.is_empty() {
                    g.full(|ctx| {
                        let ui = ctx.ui_mut();
                        ui.add_space(16.0);
                        ui.vertical_centered(|ui| {
                            ui.label(
                                egui::RichText::new("\u{1F9E0}") // 🧠
                                    .size(28.0)
                                    .color(color_muted(ui)),
                            );
                            ui.add_space(4.0);
                            ui.label(
                                egui::RichText::new("No memory chunks yet.")
                                    .monospace()
                                    .small()
                                    .strong()
                                    .color(color_muted(ui)),
                            );
                        });
                        ui.add_space(16.0);
                    });
                    return;
                }

                for chunk in &snapshot.chunks {
                    g.full(|ctx| {
                        render_chunk_card(ctx.ui_mut(), chunk, full_text_open);
                    });
                }
            });
        });
    }
}

// ── Chunk card ───────────────────────────────────────────────────────

fn render_chunk_card(ui: &mut egui::Ui, chunk: &ChunkRow, full_text_open: &mut HashSet<Telling>) {
    let bubble_fill = ui.visuals().window_fill;
    let accent = chunk_color(chunk.id);
    let text_on_accent = colorhash::text_color_on(accent);
    let body_text = colorhash::text_color_on(bubble_fill);
    let body_muted = blend(body_text, bubble_fill, 0.22);

    egui::Frame::NONE
        .fill(bubble_fill)
        .stroke(egui::Stroke::new(1.0_f32, color_frame(ui)))
        .shadow(egui::epaint::Shadow {
            offset: [2, 2],
            blur: 0,
            spread: 0,
            color: egui::Color32::from_black_alpha(48),
        })
        .corner_radius(egui::CornerRadius::ZERO)
        .inner_margin(egui::Margin::ZERO)
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 0.0;

            // ── Header: time range + span + reference count ──
            egui::Frame::NONE
                .fill(accent)
                .corner_radius(egui::CornerRadius::ZERO)
                .inner_margin(egui::Margin {
                    left: 10,
                    right: 10,
                    top: 6,
                    bottom: 6,
                })
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 2.0;

                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new(format_chunk_range(chunk.start, chunk.end))
                                .monospace()
                                .strong()
                                .color(text_on_accent),
                        );
                        ui.label(
                            egui::RichText::new(format!("· {}", format_span(chunk.span_seconds())))
                                .monospace()
                                .small()
                                .strong()
                                .color(text_on_accent),
                        );
                        if chunk.reference_count > 0 {
                            ui.label(
                                egui::RichText::new(format!(
                                    "· {} REF{}",
                                    chunk.reference_count,
                                    if chunk.reference_count == 1 { "" } else { "S" }
                                ))
                                .monospace()
                                .small()
                                .color(text_on_accent),
                            );
                        }
                    });

                    // First line of the summary as the card subtitle —
                    // a quick "what is this chunk about" before the
                    // body unrolls the full text.
                    let (preview, _) = first_line(&chunk.summary, HEADER_PREVIEW_CHARS);
                    if !preview.is_empty() {
                        ui.label(
                            egui::RichText::new(preview)
                                .size(14.0)
                                .color(text_on_accent),
                        );
                    }
                });

            // ── Body: summary text + provenance footer ──
            egui::Frame::NONE
                .fill(bubble_fill)
                .corner_radius(egui::CornerRadius::ZERO)
                .inner_margin(egui::Margin {
                    left: 10,
                    right: 10,
                    top: 6,
                    bottom: 8,
                })
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 4.0;

                    // Show the body text after the first-line preview
                    // already in the header — so the body shows the
                    // SECOND line onwards, truncated at ~180 chars
                    // (≈3 lines at this width).
                    let (rest, _) = body_rest(&chunk.summary, BODY_PREVIEW_CHARS);
                    if !rest.is_empty() {
                        ui.label(egui::RichText::new(rest).size(13.0).color(body_text));
                    }

                    // When either preview clipped, the complete original
                    // text is one click away, collapsed by default.
                    if preview_clips(&chunk.summary) {
                        let telling = chunk.telling();
                        let mut open = full_text_open.contains(&telling);
                        // The panel owns disclosure. Do not retain a second,
                        // animated copy in the shared egui context.
                        if ui
                            .toggle_value(
                                &mut open,
                                egui::RichText::new(full_text_label(&chunk.summary))
                                    .monospace()
                                    .small()
                                    .strong(),
                            )
                            .changed()
                        {
                            if open {
                                full_text_open.insert(telling);
                            } else {
                                full_text_open.remove(&telling);
                            }
                        }
                        if open {
                            ui.label(
                                egui::RichText::new(chunk.summary.as_str())
                                    .size(13.0)
                                    .color(body_text),
                            );
                        }
                    }

                    // Provenance row — small mono chips for any
                    // anchored exec-result / archive-message ids.
                    let has_provenance =
                        chunk.about_exec_result.is_some() || chunk.about_archive_message.is_some();
                    if has_provenance {
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(4.0, 4.0);
                            if let Some(eid) = chunk.about_exec_result {
                                render_provenance_chip(ui, "EXEC", eid);
                            }
                            if let Some(mid) = chunk.about_archive_message {
                                render_provenance_chip(ui, "MSG", mid);
                            }
                        });
                    }

                    // Canonical chunk id at the bottom — quiet but
                    // always reachable for cross-referencing with
                    // `memory <id-prefix>` on the CLI.
                    ui.label(
                        egui::RichText::new(id_hex(chunk.id))
                            .monospace()
                            .small()
                            .color(body_muted),
                    );
                });
        });
}

fn render_provenance_chip(ui: &mut egui::Ui, label: &str, id: Id) {
    let fill = colorhash::ral_categorical(label.as_bytes());
    let text = colorhash::text_color_on(fill);
    egui::Frame::NONE
        .fill(fill)
        .corner_radius(egui::CornerRadius::ZERO)
        .inner_margin(egui::Margin::symmetric(5, 1))
        .show(ui, |ui| {
            ui.label(
                egui::RichText::new(format!("\u{261E} {label} {}", id_hex(id))) // ☞
                    .monospace()
                    .small()
                    .strong()
                    .color(text),
            );
        });
}

/// Return the rest of `text` after the first newline, truncated to
/// `max_chars` with an ellipsis, and whether it was truncated. Empty when
/// the chunk's summary is just a single line — that line is already in the
/// header preview.
fn body_rest(text: &str, max_chars: usize) -> (String, bool) {
    let after_first = text.split_once('\n').map(|(_, rest)| rest).unwrap_or("");
    clip_chars(after_first.trim_start_matches(['\n', ' ']), max_chars)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::BTreeSet;

    use crate::memory_cover::all_chunk_ids;
    use triblespace::prelude::{Fragment, TryToInline};

    fn point(seconds: f64) -> memory::IntervalValue {
        let at = Epoch::from_tai_seconds(seconds);
        (at, at).try_to_inline().unwrap()
    }

    fn chunk(summary: &str) -> (Fragment, Id) {
        memory::chunk_fragment(memory::ChunkDraft {
            content: memory::ChunkDraftContent::Text(summary.to_owned()),
            start_at: point(10.0),
            end_at: point(20.0),
            tags: BTreeSet::new(),
            references: BTreeSet::new(),
            about_exec_result: None,
            about_archive_message: None,
            observed_at: BTreeSet::new(),
            aliases: BTreeSet::new(),
            corrects: None,
        })
        .unwrap()
    }

    #[test]
    fn multiple_tellings_of_one_span_coexist() {
        let (mut fragment, first) = chunk("first telling");
        let (second_fragment, second) = chunk("second telling");
        fragment += second_fragment;

        let mut ids = all_chunk_ids(fragment.facts());
        ids.sort_unstable();
        let mut expected = vec![first, second];
        expected.sort_unstable();
        assert_eq!(ids, expected);
    }

    #[test]
    fn previews_say_when_they_clip_counting_characters_not_bytes() {
        let wide = "ä🌧".repeat(45); // 90 characters, 270 bytes
        assert!(!preview_clips(&wide), "exactly the header allowance");
        assert!(preview_clips(&format!("{wide}!")), "one character over");
        let (preview, clipped) = first_line(&format!("{wide}!"), HEADER_PREVIEW_CHARS);
        assert!(clipped);
        assert_eq!(preview.chars().count(), HEADER_PREVIEW_CHARS);
        assert!(preview.ends_with('…'));

        let rest = "ü".repeat(BODY_PREVIEW_CHARS);
        assert!(!preview_clips(&format!("kurz\n{rest}")));
        assert!(preview_clips(&format!("kurz\n{rest}ü")));
        assert!(!preview_clips("one line"));
        assert!(!preview_clips("Image memory"));
        assert_eq!(full_text_label("ä"), "FULL TEXT · 1 CHAR");
        assert_eq!(full_text_label("äö"), "FULL TEXT · 2 CHARS");
    }

    mod rendered {
        use std::cell::{Cell, RefCell};
        use std::rc::Rc;
        use std::time::{Duration, Instant};

        use ed25519_dalek::SigningKey;
        use egui::epaint::Shape;
        use egui::{Pos2, Rect};
        use triblespace::core::collection::{
            AdmissionPolicy, Collection, CollectionPolicy, CollectionStoreExt,
        };
        use triblespace::core::repo::pile::Pile;
        use triblespace::prelude::*;

        use super::super::*;
        use super::chunk;
        use crate::storage::CollectionRoutes;
        use crate::viewer::{compose_hosted, Host, HostAction, Target};
        use crate::widgets::storage::{WidgetContext, WorkspaceObservation};

        /// A host whose workspace selection can change between frames, as
        /// the app's does: each selection brings its own generation.
        #[derive(Clone)]
        struct SwitchingHost {
            observation: Rc<RefCell<Rc<WorkspaceObservation>>>,
            generation: Rc<Cell<u64>>,
        }

        impl Host for SwitchingHost {
            fn with_context(
                &self,
                ctx: &mut CardCtx<'_>,
                render: impl FnOnce(
                    &mut CardCtx<'_>,
                    WidgetContext<'_>,
                    u64,
                    &mut dyn FnMut(HostAction) -> Result<(), String>,
                ),
            ) {
                ctx.set_default_section_open(true);
                let observation = self.observation.borrow().clone();
                render(
                    ctx,
                    observation.loaded_context(),
                    self.generation.get(),
                    &mut |_| panic!("memory is read-only"),
                );
            }
        }

        fn texts(shape: &Shape, out: &mut Vec<(String, Pos2)>) {
            match shape {
                Shape::Text(text) => out.push((
                    text.galley.text().to_owned(),
                    text.pos + text.galley.size() * 0.5,
                )),
                Shape::Vec(shapes) => shapes.iter().for_each(|shape| texts(shape, out)),
                _ => {}
            }
        }

        fn observe(
            pile: &mut Pile,
            signer: &SigningKey,
            collection: Collection<blobencodings::SimpleArchive>,
        ) -> Rc<WorkspaceObservation> {
            pollster::block_on(crate::storage::ensure_downstream(pile, collection, signer))
                .unwrap();
            let routes = CollectionRoutes::from([(
                crate::schemas::memory::DEFAULT_SCOPE_ID,
                collection.handle(),
            )]);
            Rc::new(
                pollster::block_on(WorkspaceObservation::observe(pile, signer, &routes)).unwrap(),
            )
        }

        #[test]
        fn clipped_tellings_open_their_whole_text_one_at_a_time_and_per_workspace() {
            // One long, multiline, non-ASCII telling; one chunk id carrying
            // two distinct tellings; one short telling. All share one span.
            let long = format!(
                "{}\nzweite Zeile: der Regen über der Weser\n{}\n終わり — the end",
                "Grüße aus Bremen 🌧️, ".repeat(6),
                "lange dritte Zeile, ".repeat(12),
            );
            let twin_one = format!("twin one {}", "α".repeat(100));
            let twin_two = format!("twin two {}", "β".repeat(120));
            let short = "a short telling";
            let (long_fragment, long_id) = chunk(&long);
            let (mut twins, twin_id) = chunk(&twin_one);
            let second: memory::TextHandle = twins.put(twin_two.clone());
            twins += entity! { ExclusiveId::force_ref(&twin_id) @ ctx::summary: second };
            let (short_fragment, _) = chunk(short);

            let file = tempfile::NamedTempFile::new().unwrap();
            let signer = SigningKey::from_bytes(&[23; 32]);
            let mut pile = Pile::open_as(file.path(), signer.verifying_key()).unwrap();
            let open = || CollectionPolicy::new(AdmissionPolicy::Open, AdmissionPolicy::Open);
            let first = pile.collection("memory workspace one", open()).unwrap();
            let other = pile.collection("memory workspace two", open()).unwrap();
            let mut all = long_fragment.clone();
            all += twins;
            all += short_fragment;
            pile.commit(first, &signer, all).unwrap();
            // The other workspace holds the same telling: same id, same text.
            pile.commit(other, &signer, long_fragment).unwrap();
            let one = observe(&mut pile, &signer, first);
            let two = observe(&mut pile, &signer, other);

            let host = SwitchingHost {
                observation: Rc::new(RefCell::new(one.clone())),
                generation: Rc::new(Cell::new(0)),
            };
            let ctx = egui::Context::default();
            ctx.style_mut(|style| style.animation_time = 0.0);
            let notebook_host = host.clone();
            let mut notebook = GORBIE::NotebookConfig::new("memory full text")
                .without_editor()
                .embedded(&ctx, move |nb| {
                    compose_hosted(nb, Target::Memory, notebook_host.clone());
                });
            let mut frame = |events: Vec<egui::Event>| {
                let output = ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(
                            Pos2::ZERO,
                            egui::vec2(1_200.0, 2_400.0),
                        )),
                        events,
                        ..Default::default()
                    },
                    |ui| notebook.show(ui, None),
                );
                let mut shown = Vec::new();
                for shape in &output.shapes {
                    texts(&shape.shape, &mut shown);
                }
                shown
            };
            // Render until the cards are laid out (the first frames size them).
            let settle = |frame: &mut dyn FnMut(Vec<egui::Event>) -> Vec<(String, Pos2)>,
                          wanted: &str| {
                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    let shown = frame(vec![]);
                    if shown.iter().any(|(text, _)| text == wanted) {
                        return shown;
                    }
                    assert!(Instant::now() < deadline, "missing {wanted:?} in {shown:?}");
                    std::thread::sleep(Duration::from_millis(10));
                }
            };
            let click = |frame: &mut dyn FnMut(Vec<egui::Event>) -> Vec<(String, Pos2)>,
                         at: Pos2| {
                for pressed in [true, false] {
                    frame(vec![
                        egui::Event::PointerMoved(at),
                        egui::Event::PointerButton {
                            pos: at,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::default(),
                        },
                    ]);
                }
                frame(vec![egui::Event::PointerGone]);
                frame(vec![])
            };
            let has = |shown: &[(String, Pos2)], wanted: &str| {
                shown.iter().any(|(text, _)| text == wanted)
            };
            let at = |shown: &[(String, Pos2)], wanted: &str| {
                shown
                    .iter()
                    .find(|(text, _)| text == wanted)
                    .map(|(_, pos)| *pos)
                    .unwrap_or_else(|| panic!("no {wanted:?} in {shown:?}"))
            };

            let long_header = full_text_label(&long);
            let shown = settle(&mut frame, &long_header);
            // Compact previews stay; clipped tellings offer their whole text,
            // collapsed; the short telling needs no offer.
            let (long_preview, clipped) = first_line(&long, HEADER_PREVIEW_CHARS);
            assert!(clipped);
            assert!(has(&shown, &long_preview));
            assert!(has(&shown, &full_text_label(&twin_one)));
            assert!(has(&shown, &full_text_label(&twin_two)));
            assert!(!has(&shown, &full_text_label(short)));
            assert!(has(&shown, short));
            for whole in [&long, &twin_one, &twin_two] {
                assert!(!has(&shown, whole), "collapsed by default");
            }

            let shown = click(&mut frame, at(&shown, &long_header));
            assert!(
                has(&shown, &long),
                "the complete original text, byte for byte"
            );
            assert!(!has(&shown, &twin_one) && !has(&shown, &twin_two));

            // Two tellings under one chunk id open independently.
            let shown = click(&mut frame, at(&shown, &full_text_label(&twin_one)));
            assert!(has(&shown, &twin_one));
            assert!(
                !has(&shown, &twin_two),
                "the other telling of the same id stays closed"
            );
            assert!(has(&shown, &long));

            // And close again.
            let shown = click(&mut frame, at(&shown, &full_text_label(&twin_one)));
            assert!(!has(&shown, &twin_one));
            assert!(has(&shown, &long));

            // Another workspace holding the same telling starts collapsed.
            *host.observation.borrow_mut() = two;
            host.generation.set(1);
            let shown = settle(&mut frame, &long_header);
            assert!(
                !has(&shown, &long),
                "opening in one workspace opens nothing in another"
            );
            assert!(
                !has(&shown, &full_text_label(&twin_one)),
                "only this workspace's chunks"
            );
            drop(frame);
            drop(notebook);
            drop(host);
            drop(one);
            pile.close().unwrap();
        }
    }
}
