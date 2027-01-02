//! Full-featured GORBIE-embeddable knowledge viewer.
//!
//! Renders the maintained Knowledge revision collection from a triblespace pile. The widget holds only
//! UI state plus cached query results; the host passes a knowledge dataset
//! (and optionally a files dataset) at render time:
//!
//! ```ignore
//! let mut viewer = KnowledgeViewer::default();
//! // Inside a GORBIE card, with `knowledge_view` and optional `files_view`:
//! viewer.render(ctx, knowledge_view, files_view);
//! ```
//!
//! Features:
//! - Search bar at the top
//! - A force-directed graph of current entry-frontier revisions + links
//!   derived from immutable content, laid out by the shared solver in
//!   `GORBIE::graph`
//! - Floating knowledge-page cards that open when the user clicks a node, a
//!   `wiki:<hex>` link in typst content, or a file entry
//! - Fork-visible revision cards without inventing a scalar latest state
//! - `files:` link handling — resolves the shared file selector language to a
//!   file blob (against the optional files dataset),
//!   writes it to `$TMPDIR/faculties-files/`, and opens it via the platform
//!   `open` command.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use super::storage::WidgetReader as PileSnapshot;
use triblespace::core::blob::Blob;
use triblespace::core::id::Id;
use triblespace::core::inline::encodings::hash::Handle;
use triblespace::core::inline::Inline;
use triblespace::core::metadata;
use triblespace::core::query::TriblePattern;
use triblespace::core::repo::BlobStoreGet;
use triblespace::prelude::blobencodings::{RawBytes, UTF8String};
use GORBIE::graph::{self, GraphViewport, KeyedLayout, LayoutParams};
use GORBIE::prelude::CardCtx;
use GORBIE::themes::colorhash;

use crate::knowledge::{EntryRecord, RevisionRecord};
use crate::schemas::wiki::{extract_link_targets, TAG_ARCHIVED_ID};
use crate::widgets::storage::{DatasetRevision, DatasetView};

/// How close, in screen points, the pointer must come to a graph node to
/// hover or click it. Independent of the drawn dot, which stays a pixel or
/// two wide, so a small dot is still easy to hit.
const NODE_HIT_RADIUS: f32 = 9.0;

/// Handle to a long-string blob living in a pile.
type TextHandle = Inline<Handle<UTF8String>>;

/// Handle to a file-bytes blob living in a pile.
type FileHandle = crate::files::ContentHandle;

/// Format an Id as a lowercase hex string.
fn fmt_id(id: Id) -> String {
    format!("{id:x}")
}

fn resolved_file_name(resolved: &crate::files::ResolvedFile) -> String {
    resolved
        .unique_name()
        .map(crate::files::leaf_name)
        .unwrap_or_else(|| crate::files::content_hash_hex(resolved.content))
}

/// Deterministic per-entry color via GORBIE's colorhash palette.
/// The caller passes the entry's canonical root-set representative strictly as
/// a UI key; storage identity remains the complete root set.
fn frag_color(id: Id) -> egui::Color32 {
    colorhash::ral_categorical(id.as_ref())
}

// ── cached knowledge query state ──────────────────────────────────────────

/// One visible revision head in a logical Knowledge entry.
///
/// `entry_key` is only a deterministic UI/color key (a legacy fragment
/// selector when present, otherwise the first root). The entry's real identity
/// remains its complete component in the revision read model; no scalar anchor
/// is smuggled back into storage semantics.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct VisibleHead {
    entry_key: Id,
    revision_id: Id,
    archived: bool,
    fork_width: usize,
}

/// The dataset revisions for which presentation caches were built.
struct KnowledgeLive {
    cached_revision: DatasetRevision,
    files_cached_revision: Option<DatasetRevision>,
}

impl KnowledgeLive {
    /// Confirm that the maintained supersession order needed for frontiers is
    /// attached to this exact immutable dataset view.
    fn refresh(knowledge: DatasetView<'_>, files: Option<DatasetView<'_>>) -> Result<Self, String> {
        knowledge
            .latest_index(metadata::supersedes.id())
            .ok_or_else(|| "maintained Knowledge supersession index missing".to_owned())?;
        Ok(KnowledgeLive {
            cached_revision: knowledge.revision,
            files_cached_revision: files.map(|files| files.revision),
        })
    }

    fn text(reader: &PileSnapshot, h: TextHandle) -> String {
        crate::knowledge::read_text(reader, h).unwrap_or_else(|_| {
            "This page is not available on this device yet. Wait for sync, then Refresh.".to_owned()
        })
    }

    // ── maintained revision/entry projection ─────────────────────────

    fn entry_key(entry: &EntryRecord) -> Option<Id> {
        entry
            .roots
            .first()
            .or_else(|| entry.members.first())
            .copied()
    }

    fn revision<P: TriblePattern>(facts: &P, revision: Id) -> Option<RevisionRecord> {
        crate::knowledge::revision_records(facts, revision)
            .into_iter()
            .min_by_key(|row| (row.title, row.content, row.author, row.native))
    }

    fn title<P: TriblePattern>(facts: &P, knowledge_reader: &PileSnapshot, revision: Id) -> String {
        Self::revision(facts, revision)
            .map(|row| Self::text(knowledge_reader, row.title))
            .unwrap_or_default()
    }

    fn content<P: TriblePattern>(
        facts: &P,
        knowledge_reader: &PileSnapshot,
        revision: Id,
    ) -> String {
        Self::revision(facts, revision)
            .map(|row| Self::text(knowledge_reader, row.content))
            .unwrap_or_default()
    }

    /// Complete frontiers of every entry which has at least one live head.
    ///
    /// An archived/live fork keeps both heads visible: hiding the archived
    /// side would falsely present a resolved state. Entries whose complete
    /// frontier is archived are absent from the default graph.
    fn projected_heads<P: TriblePattern>(
        facts: &P,
        latest: &triblespace::core::collection::latest::LatestIndex,
    ) -> Vec<VisibleHead> {
        let mut heads = Vec::new();
        for entry in crate::knowledge::entries(facts, latest) {
            if entry
                .frontier
                .iter()
                .all(|revision| revision.tags.contains(&TAG_ARCHIVED_ID))
            {
                continue;
            }
            let Some(entry_key) = Self::entry_key(&entry) else {
                continue;
            };
            let fork_width = entry.frontier.len();
            for revision in entry.frontier {
                heads.push(VisibleHead {
                    entry_key,
                    revision_id: revision.id,
                    archived: revision.tags.contains(&TAG_ARCHIVED_ID),
                    fork_width,
                });
            }
        }
        heads
    }

    fn visible_heads(knowledge: DatasetView<'_>) -> Vec<VisibleHead> {
        let Some(order) = knowledge.latest_index(metadata::supersedes.id()) else {
            return Vec::new();
        };
        let mut heads = Self::projected_heads(knowledge.facts, order);
        heads.sort_by(|left, right| {
            Self::title(knowledge.facts, knowledge.reader, left.revision_id)
                .to_lowercase()
                .cmp(
                    &Self::title(knowledge.facts, knowledge.reader, right.revision_id)
                        .to_lowercase(),
                )
                .then_with(|| left.entry_key.cmp(&right.entry_key))
                .then_with(|| left.revision_id.cmp(&right.revision_id))
        });
        heads
    }

    /// Resolve one full selector. A selector is a revision id or nothing.
    fn resolve_selector<P: TriblePattern>(facts: &P, selector: Id) -> Vec<Id> {
        if !crate::knowledge::revision_records(facts, selector).is_empty() {
            vec![selector]
        } else {
            Vec::new()
        }
    }

    /// Resolve a selector as a live entry reference. Unlike an immutable
    /// revision link, this deliberately follows the selected revision's
    /// connected component to its complete current frontier.
    fn resolve_entry_selector_with_order<P: TriblePattern>(
        facts: &P,
        latest: &triblespace::core::collection::latest::LatestIndex,
        selector: Id,
    ) -> Vec<Id> {
        let mut heads = BTreeSet::new();
        for revision in Self::resolve_selector(facts, selector) {
            if let Some(entry) = crate::knowledge::entry(facts, latest, revision) {
                heads.extend(entry.frontier.iter().map(|head| head.id));
            }
        }
        heads.into_iter().collect()
    }

    fn resolve_entry_selector(knowledge: DatasetView<'_>, selector: Id) -> Vec<Id> {
        knowledge
            .latest_index(metadata::supersedes.id())
            .map(|order| Self::resolve_entry_selector_with_order(knowledge.facts, order, selector))
            .unwrap_or_default()
    }

    /// Resolve links parsed from immutable revision content.
    fn links<P: TriblePattern>(
        facts: &P,
        knowledge_reader: &PileSnapshot,
        revision: Id,
    ) -> Vec<Id> {
        let mut links = BTreeSet::new();
        for raw in extract_link_targets(&Self::content(facts, knowledge_reader, revision)) {
            if let Some(selector) = Id::from_hex(&raw) {
                links.extend(Self::resolve_selector(facts, selector));
            }
        }
        links.into_iter().collect()
    }

    /// Convert a link's exact revision targets into the current entry
    /// frontiers used by the graph. This changes only graph topology; opening
    /// the link still shows every exact set-valued target.
    fn graph_link_targets(knowledge: DatasetView<'_>, revision: Id) -> Vec<Id> {
        let Some(order) = knowledge.latest_index(metadata::supersedes.id()) else {
            return Vec::new();
        };
        let mut heads = BTreeSet::new();
        for target in Self::links(knowledge.facts, knowledge.reader, revision) {
            if let Some(entry) = crate::knowledge::entry(knowledge.facts, order, target) {
                heads.extend(entry.frontier.iter().map(|head| head.id));
            }
        }
        heads.into_iter().collect()
    }

    // ── file resolution ──────────────────────────────────────────────

    /// Resolve one `files:<selector>` directly against the maintained Files
    /// archive. Ambiguity is local to this explicit open action and never
    /// invalidates unrelated file rows.
    fn resolve_file(files: DatasetView<'_>, hex: &str) -> Result<(FileHandle, String), String> {
        let resolved =
            crate::files::resolve_file(files.facts, files.reader, hex).map_err(|error| {
                eprintln!("[files] resolve files:{hex}: {error:#}");
                "This file link is unavailable or ambiguous in this workspace.".to_owned()
            })?;
        let name = resolved_file_name(&resolved);
        Ok((resolved.content, name))
    }

    /// Open only the exact blob resolved against the supplied Files observation.
    fn open_file(
        files: Option<DatasetView<'_>>,
        hex: &str,
        mut before_export: impl FnMut() -> Result<(), String>,
    ) -> Result<(), String> {
        let files = files.ok_or_else(|| "This workspace has no Files view.".to_owned())?;
        let (handle, name) = Self::resolve_file(files, hex)?;
        let blob: Blob<RawBytes> = files.reader.get(handle).map_err(|_| {
            "This file is not available on this device yet. Wait for sync, then Refresh.".to_owned()
        })?;
        // Exact bytes are already resolved. The worker revalidates again
        // after the write and immediately before launching the preview.
        preview_file(
            &blob.bytes,
            &name,
            &std::env::temp_dir().join("faculties-files"),
            &mut before_export,
            |path| {
                let opener = if cfg!(target_os = "linux") {
                    "xdg-open"
                } else {
                    "open"
                };
                std::process::Command::new(opener)
                    .arg(path)
                    .spawn()
                    .map_err(|_| "Cannot open this file with the system viewer.".to_owned())?;
                Ok(())
            },
        )
    }
}

// One action owns its output until launch succeeds. Neither cancellation nor
// an unrelated workspace can reuse, overwrite or remove an earlier preview.
fn preview_file(
    bytes: &[u8],
    name: &str,
    parent: &std::path::Path,
    before_export: &mut impl FnMut() -> Result<(), String>,
    launch: impl FnOnce(&std::path::Path) -> Result<(), String>,
) -> Result<(), String> {
    before_export()?;
    std::fs::create_dir_all(parent)
        .map_err(|_| "Cannot prepare the file preview folder.".to_owned())?;
    let owned = parent.join(format!("{:X}", triblespace::prelude::genid().id));
    before_export()?;
    std::fs::create_dir(&owned)
        .map_err(|_| "Cannot prepare the file preview folder.".to_owned())?;
    let result = (|| {
        let path = owned.join(name);
        before_export()?;
        std::fs::write(&path, bytes).map_err(|_| "Cannot write the file preview.".to_owned())?;
        before_export()?;
        launch(&path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_dir_all(owned);
    }
    result
}

// ── force-directed graph ──────────────────────────────────────────────

/// How near each revision's meaning is to a typed sentence.
///
/// The host computes the cosines (the WeMM model runs only where its build
/// does, today a GB10) and hands them in; the viewer only paints them. A
/// revision absent from `cosines` has no row yet and paints as unscored,
/// never as dissimilar.
struct SemanticColouring {
    query: String,
    cosines: HashMap<Id, f32>,
    /// The lowest and highest cosine among scored revisions. Cosines from one
    /// embedder bunch in a narrow band, so the gradient spans this range
    /// rather than [-1, 1], which would paint every node the same.
    low: f32,
    high: f32,
    note: Option<String>,
}

impl SemanticColouring {
    fn new(query: String, cosines: HashMap<Id, f32>, note: Option<String>) -> Self {
        let (low, high) = cosines
            .values()
            .fold((f32::INFINITY, f32::NEG_INFINITY), |(lo, hi), &c| {
                (lo.min(c), hi.max(c))
            });
        SemanticColouring {
            query,
            cosines,
            low,
            high,
            note,
        }
    }

    /// Where a revision sits between the least and most similar, in [0, 1].
    fn position(&self, revision: Id) -> Option<f32> {
        let cosine = *self.cosines.get(&revision)?;
        let span = self.high - self.low;
        Some(if span > f32::EPSILON {
            ((cosine - self.low) / span).clamp(0.0, 1.0)
        } else {
            1.0
        })
    }
}

/// The host's side of semantic colouring: what was asked and what came back.
#[derive(Default)]
enum Semantic {
    /// The host never said it can embed a query; no button is shown.
    #[default]
    Unsupported,
    Idle,
    /// Asked for, not yet taken by the host.
    Requested(String),
    /// Taken by the host, answer outstanding.
    Pending(String),
    Shown(SemanticColouring),
    Failed {
        query: String,
        error: String,
    },
}

/// The near end of the gradient: signal yellow, the colour a search match
/// already uses, so "near this sentence" reads like "matches this word".
fn semantic_fill(t: f32) -> egui::Color32 {
    GORBIE::themes::blend(
        egui::Color32::from_rgb(0x2a, 0x3a, 0x4a),
        GORBIE::themes::ral(1003),
        t,
    )
}

/// The \u{2248} button: colour by the typed sentence, or, with the field
/// empty and a colouring up, go back to the entry colours.
fn semantic_button(ui: &mut egui::Ui, semantic: &mut Semantic, query: &str) {
    if matches!(semantic, Semantic::Unsupported) {
        return;
    }
    let active = !matches!(semantic, Semantic::Idle);
    if query.is_empty() && active {
        if ui
            .add(GORBIE::widgets::Button::new("\u{00d7}"))
            .on_hover_text("Back to the entry colours")
            .clicked()
        {
            *semantic = Semantic::Idle;
        }
        return;
    }
    if ui
        .add_enabled(!query.is_empty(), GORBIE::widgets::Button::new("\u{2248}"))
        .on_hover_text("Colour every note by how near its meaning is to this sentence")
        .clicked()
    {
        *semantic = Semantic::Requested(query.to_string());
    }
}

struct KnowledgeGraph {
    nodes: Vec<GraphNode>,
    edges: Vec<(usize, usize)>,
    /// Positions, under the force law this file used to carry itself.
    ///
    /// The seam is narrow on purpose: the layout owns positions by index, and
    /// this widget owns everything else at the same index. There is no node
    /// payload on the other side of it, which is what lets the peer mesh and
    /// the collection lattice share the same solver without sharing a node
    /// type with Knowledge.
    layout: KeyedLayout,
}

struct GraphNode {
    revision_id: Id,
    entry_key: Id,
    archived: bool,
    label: String,
    /// Exclude graph annotations (and the empty-title ID fallback) from title searches.
    title_len: usize,
}

impl KnowledgeGraph {
    fn from_knowledge(knowledge: DatasetView<'_>) -> Self {
        let (nodes, edges) = Self::read(knowledge);
        let keys = Self::keys(&nodes);
        let pairs = Self::pairs(&edges);
        let layout = KeyedLayout::new(keys, &pairs, LayoutParams::default());
        KnowledgeGraph {
            nodes,
            edges,
            layout,
        }
    }

    /// Bring the graph up to date with a new dataset revision, carrying every
    /// node that survived.
    ///
    /// This replaces dropping the whole graph, which is what this viewer used
    /// to do: on any revision change it rebuilt from scratch, so every node was
    /// re-seeded on a fresh ring with zero velocity and the whole settle was
    /// paid again. One `knowledge create` by anyone else working the same pile
    /// teleported the layout back to a circle. Now survivors keep position
    /// *and* velocity,
    /// and the new nodes arrive where their neighbours already are, heated —
    /// so a write nudges the picture where it landed instead of resetting it.
    fn refresh(&mut self, knowledge: DatasetView<'_>) {
        let (nodes, edges) = Self::read(knowledge);
        let keys = Self::keys(&nodes);
        let pairs = Self::pairs(&edges);
        self.layout.sync(&keys, &pairs);
        self.nodes = nodes;
        self.edges = edges;
    }

    fn keys(nodes: &[GraphNode]) -> Vec<u64> {
        nodes
            .iter()
            .map(|node| graph::key_of(node.revision_id.as_ref()))
            .collect()
    }

    fn pairs(edges: &[(usize, usize)]) -> Vec<(u32, u32)> {
        edges.iter().map(|&(a, b)| (a as u32, b as u32)).collect()
    }

    fn read(knowledge: DatasetView<'_>) -> (Vec<GraphNode>, Vec<(usize, usize)>) {
        let heads = KnowledgeLive::visible_heads(knowledge);
        let mut revision_to_idx = BTreeMap::new();
        let mut nodes = Vec::new();

        for (i, head) in heads.iter().enumerate() {
            let title = KnowledgeLive::title(knowledge.facts, knowledge.reader, head.revision_id);
            revision_to_idx.insert(head.revision_id, i);
            let title_len = title.len();
            let mut label = if title.is_empty() {
                fmt_id(head.revision_id)
            } else {
                title
            };
            if head.fork_width > 1 {
                label.push_str(" [fork]");
            }
            if head.archived {
                label.push_str(" [archived]");
            }
            nodes.push(GraphNode {
                title_len,
                revision_id: head.revision_id,
                entry_key: head.entry_key,
                archived: head.archived,
                label,
            });
        }

        let mut seen = HashSet::new();
        let mut edges = Vec::new();
        let mut unresolved = 0usize;
        for head in &heads {
            let from = revision_to_idx[&head.revision_id];
            for target in KnowledgeLive::graph_link_targets(knowledge, head.revision_id) {
                if let Some(&to) = revision_to_idx.get(&target) {
                    if from != to && seen.insert((from, to)) {
                        edges.push((from, to));
                    }
                } else {
                    unresolved += 1;
                }
            }
        }
        if unresolved > 0 {
            eprintln!(
                "[knowledge] graph: {unresolved} link targets are outside the visible frontier"
            );
        }

        (nodes, edges)
    }

    /// Advance the layout one step.
    ///
    /// The force law this calls is the one this file used to carry: it moved
    /// down into `GORBIE::graph` so the peer mesh and the collection lattice
    /// could use the same physics, and `LayoutParams::default()` is that law
    /// constant for constant.
    fn step(&mut self) -> GORBIE::graph::LayoutStats {
        self.layout.layout_mut().step()
    }

    fn node_count(&self) -> usize {
        self.nodes.len()
    }

    fn positions(&self) -> &[[f32; 2]] {
        self.layout.layout().positions()
    }

    /// Paint the force-directed graph and return the clicked revision, if any.
    fn show(
        &self,
        ui: &mut egui::Ui,
        search: &mut GORBIE::search::SearchSession,
        semantic: Option<&SemanticColouring>,
    ) -> Option<Id> {
        // Bounded viewport height. Inside the notebook's auto_shrink
        // ScrollArea `ui.available_height()` is f32::INFINITY, and
        // allocating a vec2(x, INF) rect here doesn't just swallow
        // clicks below — it advances the layout cursor to y=INFINITY,
        // so any widget rendered after the knowledge section (goals,
        // messages, timeline, etc.) lands off-screen and the whole
        // notebook appears blank. Cap at a sane fixed max.
        const GRAPH_MAX_HEIGHT: f32 = 900.0;
        let available = ui.available_size();
        let h = available.y.max(400.0).min(GRAPH_MAX_HEIGHT);
        // egui's drag sense is z-aware (only the topmost widget under
        // the pointer claims the drag), so a float being dragged over
        // the graph viewport doesn't trigger a pan. Earlier 0.34
        // versions hit a `hit_test.rs:365` panic with click_and_drag
        // adjacent to clickers; the upstream fix in 0.34.x lets us
        // use the proper sense again.
        let (response, painter) =
            ui.allocate_painter(egui::vec2(available.x, h), egui::Sense::click_and_drag());
        let rect = response.rect;

        // Pan, zoom and the two hard-won details that make them work inside a
        // notebook's ScrollArea now live in `GORBIE::graph::viewport`, where
        // the mesh and the lattice get them too.
        let view_id = ui.id().with("knowledge_graph_view");
        let mut view = GraphViewport::load(ui, view_id);
        view.interact(ui, &response, rect);
        // Frame the graph until the reader takes the framing over. This viewer
        // has never done it, and at its live size it opened entirely
        // off-screen: the old ring seed was 200 + 5n world units, which is
        // 17 110 at three thousand nodes against a visible half-width of 7 680
        // at the old zoom floor. The reader had to find the graph by dragging.
        const LABEL_MARGIN: f32 = 40.0;
        view.fit_unless_touched(rect, self.layout.layout().stats().bounds, LABEL_MARGIN);
        view.store(ui, view_id);
        let zoom = view.zoom();
        let positions = self.positions();
        let to_screen = |world: [f32; 2]| view.to_screen(rect, world);

        let edge_color = ui.visuals().weak_text_color();
        let node_match_fill = GORBIE::themes::ral(1003);
        let needle_lower = search.query().to_lowercase();
        let label_color = ui.visuals().text_color();
        let font_id = egui::TextStyle::Small.resolve(ui.style());

        // Detail follows how far apart nodes sit on screen, as in the mesh and
        // the lattice. Framed whole, a few thousand marks of a fixed symbol
        // size overlap into one blot and hide the layout's structure; as
        // small dots with faint links the clusters show (JP, 2026-11-14).
        // The pitch is the typical spacing: the layout's area per node.
        let detail = {
            let [x0, y0, x1, y1] = self.layout.layout().stats().bounds;
            let area = ((x1 - x0) * (y1 - y0)).max(1.0);
            let pitch = (area / self.nodes.len().max(1) as f32).sqrt();
            view.lod(pitch)
        };
        let dotted = matches!(detail, graph::Lod::Dots | graph::Lod::Aggregate);
        let edge_stroke = if dotted {
            egui::Stroke::new(0.3_f32, edge_color.gamma_multiply(0.35))
        } else {
            egui::Stroke::new(0.5_f32, edge_color)
        };
        for &(a, b) in &self.edges {
            let p1 = to_screen(positions[a]);
            let p2 = to_screen(positions[b]);
            if !(rect.expand(50.0).contains(p1) || rect.expand(50.0).contains(p2)) {
                continue;
            }
            painter.line_segment([p1, p2], edge_stroke);
        }

        let mut clicked = None;
        // The nearest node within reach of the pointer, and its distance.
        let mut hovered: Option<(_, f32)> = None;
        let hover_pos = response.hover_pos();
        let show_labels = zoom > 0.3 && !dotted;
        // Slightly-translucent background behind each label so text
        // stays readable over crossing edges. Use a dark tint of the
        // panel fill; fall back to near-black when the theme is light.
        let panel_fill = ui.visuals().panel_fill;
        let label_bg = {
            let (r, g, b) = (panel_fill.r(), panel_fill.g(), panel_fill.b());
            egui::Color32::from_rgba_unmultiplied(r, g, b, 220)
        };
        for (index, node) in self.nodes.iter().enumerate() {
            // Search-active and the node's title matches? Report to
            // the search session BEFORE the visibility check, so
            // off-screen matches still bump the global `n / total`
            // counter. We use the revision id as the graph-node match id
            // match id to avoid colliding with text-level matches for
            // the same fragment (e.g. wiki:id in a meta row).
            let is_match =
                !needle_lower.is_empty() && node.label.to_lowercase().contains(&needle_lower);
            let _match_info = if is_match {
                let revision_bytes: &[u8] = node.revision_id.as_ref();
                let id = egui::Id::new(("knowledge_graph_node", revision_bytes));
                Some(search.report(id))
            } else {
                None
            };

            let pos = to_screen(positions[index]);
            if !rect.expand(20.0).contains(pos) {
                continue;
            }

            // Every node is a small dot at every zoom (JP, 2026-11-19: zooming
            // in made them suddenly big again). Unlinked notes a little
            // smaller, so the linked structure reads first; a search match
            // keeps a visible size. The degree comes from the layout's own
            // adjacency rather than from a second count kept here.
            let degree = self.layout.layout().degree(index);
            let nearness = semantic.and_then(|colouring| colouring.position(node.revision_id));
            let r = if is_match {
                3.0
            } else if let Some(t) = nearness {
                // The nearest notes grow, so the answer to the sentence can
                // be found at the framed-whole zoom where every dot is small.
                1.0 + 2.0 * t * t
            } else if degree <= 1.0 {
                1.0
            } else {
                1.5
            };
            // Matching nodes paint in RAL 1003 (signal yellow) — same
            // color GORBIE uses for word-level search underlines, so
            // the graph and the floats highlight in lock-step.
            let fill = if is_match {
                node_match_fill
            } else if let Some(t) = nearness {
                semantic_fill(t)
            } else if semantic.is_some() {
                // Colouring by meaning, but this revision has no row yet.
                egui::Color32::from_rgb(0x44, 0x44, 0x44)
            } else if node.archived {
                egui::Color32::from_rgb(0x66, 0x66, 0x66)
            } else {
                frag_color(node.entry_key)
            };
            painter.circle_filled(pos, r, fill);
            if show_labels {
                // Measure the label first so we know whether it fits
                // on the right. If painting to the right of the node
                // would clip past the viewport, flip to the left side
                // instead — keeps labels on-screen and reduces the
                // "labels all pile up at the right edge" look on
                // dense graphs.
                let galley =
                    painter.layout_no_wrap(node.label.clone(), font_id.clone(), label_color);
                let right_anchor = pos + egui::vec2(r + 4.0, 0.0);
                let right_rect = egui::Align2::LEFT_CENTER
                    .anchor_rect(egui::Rect::from_min_size(right_anchor, galley.size()));
                let label_rect = if right_rect.right() <= rect.right() - 2.0 {
                    right_rect
                } else {
                    // `Align2::RIGHT_CENTER.anchor_rect(rect)` already
                    // positions the result so its right-center sits at
                    // `rect.min`; passing `left_anchor` directly puts
                    // the label's right edge just left of the node.
                    let left_anchor = pos - egui::vec2(r + 4.0, 0.0);
                    egui::Align2::RIGHT_CENTER
                        .anchor_rect(egui::Rect::from_min_size(left_anchor, galley.size()))
                };
                painter.rect_filled(label_rect.expand2(egui::vec2(3.0, 1.0)), 2.0, label_bg);
                painter.galley(label_rect.min, galley, label_color);
            }

            if let Some(hp) = hover_pos {
                let distance = (hp - pos).length();
                if distance < NODE_HIT_RADIUS
                    && hovered.is_none_or(|(_, nearest)| distance < nearest)
                {
                    hovered = Some((node.revision_id, distance));
                }
            }
        }
        if let Some((revision, _)) = hovered {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            if response.clicked() {
                clicked = Some(revision);
            }
        }

        // Top-right overlay: node/edge counts + interaction hint.
        // Matches the timeline viewport's SPAN + zoom-hint treatment
        // so the two big viewports share a visual idiom.
        {
            let meta_label = format!(
                "{} FRAGMENTS · {} LINKS",
                self.nodes.len(),
                self.edges.len()
            );
            let hint_label = "DRAG \u{2192} PAN · PINCH/\u{2318}+SCROLL \u{2192} ZOOM";
            let meta_font = egui::FontId::monospace(10.0);
            let hint_font = egui::FontId::monospace(9.0);
            let meta_color = egui::Color32::from_rgb(0xc8, 0xc8, 0xc8);
            let hint_color = egui::Color32::from_rgb(0x7a, 0x7a, 0x7a);
            let top = rect.top() + 6.0;
            let right = rect.right() - 8.0;
            let gap = 12.0;
            let hint_galley = painter.layout_no_wrap(hint_label.to_string(), hint_font, hint_color);
            let meta_galley = painter.layout_no_wrap(meta_label, meta_font, meta_color);
            let hint_pos = egui::pos2(right - hint_galley.size().x, top);
            painter.galley(hint_pos, hint_galley, hint_color);
            let meta_pos = egui::pos2(hint_pos.x - gap - meta_galley.size().x, top);
            painter.galley(meta_pos, meta_galley, meta_color);
        }

        // Bottom-left legend while colouring by meaning: the sentence, the
        // gradient, and the cosine range it spans.
        if let Some(colouring) = semantic {
            let font = egui::FontId::monospace(9.0);
            let text_color = egui::Color32::from_rgb(0xc8, 0xc8, 0xc8);
            let left = rect.left() + 8.0;
            let bottom = rect.bottom() - 8.0;
            let mut lines = vec![format!(
                "\u{2248} \"{}\" · COSINE {:.3}\u{2013}{:.3} · {} SCORED",
                colouring.query,
                colouring.low,
                colouring.high,
                colouring.cosines.len()
            )];
            if let Some(note) = colouring.note.as_ref() {
                lines.push(note.clone());
            }
            let mut y = bottom;
            for line in lines.iter().rev() {
                let galley = painter.layout_no_wrap(line.clone(), font.clone(), text_color);
                y -= galley.size().y;
                painter.galley(egui::pos2(left, y), galley, text_color);
                y -= 2.0;
            }
            const STEPS: usize = 32;
            let (width, height) = (120.0, 4.0);
            y -= height + 2.0;
            for step in 0..STEPS {
                let x0 = left + width * step as f32 / STEPS as f32;
                let x1 = left + width * (step + 1) as f32 / STEPS as f32;
                painter.rect_filled(
                    egui::Rect::from_min_max(egui::pos2(x0, y), egui::pos2(x1, y + height)),
                    0.0,
                    semantic_fill(step as f32 / (STEPS - 1) as f32),
                );
            }
        }

        clicked
    }
}

// ── link interception ────────────────────────────────────────────────

/// A clicked URL in rendered Typst content that the viewer should
/// handle internally (rather than letting egui open it in a browser).
/// `pub(crate)` so sibling widgets can reuse the same
/// typst-render-and-intercept path instead of reimplementing it.
pub(crate) enum LinkClick {
    /// `wiki:<hex>` link — `Id` is a revision or a set-valued legacy fragment.
    Knowledge(Id),
    /// `wiki:entry:<hex>` link — follow the selected entry to its complete
    /// current frontier without imposing a last-writer-wins head.
    KnowledgeEntry(Id),
    /// `files:<selector>` link — `String` is the hex selector payload.
    File(String),
}

fn parse_knowledge_link_target(target: &str) -> Option<(Id, bool)> {
    let (kind, hex) = target
        .rsplit_once(':')
        .map_or((None, target), |(kind, hex)| (Some(kind), hex));
    let id = Id::from_hex(hex)?;
    Some((
        id,
        kind.is_some_and(|kind| kind.eq_ignore_ascii_case("entry")),
    ))
}

/// Render typst `content` into `ctx` and intercept any `wiki:` / `files:`
/// URL open commands it emitted. Returns the last click seen (or `None`).
///
/// Egui emits link clicks as `OutputCommand::OpenUrl` entries on its
/// output queue; we peek at the commands added during `ctx.typst(…)`,
/// keep the non-matching ones (so e.g. `https:` links still open the
/// browser), and pull out the `wiki:` / `files:` ones as `LinkClick`s.
pub(crate) fn render_knowledge_content(ctx: &mut CardCtx<'_>, content: &str) -> Option<LinkClick> {
    let cmd_count_before = ctx.ctx().output(|o| o.commands.len());
    ctx.typst(content);

    let mut clicked = None;
    ctx.ctx().output_mut(|o| {
        let new_commands: Vec<egui::OutputCommand> =
            o.commands.drain(cmd_count_before..).collect();
        for cmd in new_commands {
            match &cmd {
                egui::OutputCommand::OpenUrl(open_url) => {
                    if let Some(target) = open_url
                        .url
                        .strip_prefix("knowledge:")
                        .or_else(|| open_url.url.strip_prefix("wiki:"))
                    {
                        if let Some((id, follow_entry)) = parse_knowledge_link_target(target) {
                            clicked = Some(if follow_entry {
                                LinkClick::KnowledgeEntry(id)
                            } else {
                                // Other qualifiers describe the edge (for
                                // example `reviews`) but retain exact target
                                // semantics.
                                LinkClick::Knowledge(id)
                            });
                        } else {
                            eprintln!(
                                "[knowledge] link click: {target} ({} target chars) → failed to parse as Id (expected 32 hex chars)",
                                target.len()
                            );
                        }
                    } else if let Some(hex) = open_url.url.strip_prefix("files:") {
                        clicked = Some(LinkClick::File(hex.to_string()));
                    } else {
                        o.commands.push(cmd);
                    }
                }
                _ => o.commands.push(cmd),
            }
        }
    });
    clicked
}

// ── browser state (absorbed into KnowledgeViewer) ─────────────────────────

/// Only the visible slice survives between frames. Search runs on submit and
/// page changes, never during the graph's animation.
#[derive(Default)]
struct Matches {
    start: usize,
    total: usize,
    rows: Vec<(Id, String)>,
}

const PAGE_SIZE: usize = 6;

impl Matches {
    fn search(view: DatasetView<'_>, graph: &KnowledgeGraph, query: &str, start: usize) -> Self {
        let needle = query.trim().to_lowercase();
        let mut page = Self {
            start,
            ..Self::default()
        };
        if needle.is_empty() {
            return page;
        }
        // A complete revision ID is an exact citation, even for an old revision.
        if let Some(id) = Id::from_hex(&needle) {
            if KnowledgeLive::revision(view.facts, id).is_some() {
                page.rows.push((id, String::new()));
                page.total = 1;
                return page;
            }
        }

        // A short hex string can be both a word and an ID prefix. Keep every
        // distinct revision. Graph order gives current titles first, followed
        // by any non-visible prefix hits (including historical revisions).
        let mut prefixes = BTreeSet::new();
        if needle.len() < 32 && needle.bytes().all(|b| b.is_ascii_hexdigit()) {
            prefixes = crate::knowledge::revision_ids(view.facts);
            prefixes.retain(|id| fmt_id(*id).starts_with(&needle));
        }
        let mut seen = HashSet::new();
        for node in &graph.nodes {
            let id = node.revision_id;
            if (prefixes.remove(&id)
                || node.label[..node.title_len]
                    .to_lowercase()
                    .contains(&needle))
                && seen.insert(id)
            {
                page.push(id, || node.label.clone());
            }
        }
        for id in prefixes {
            page.push(id, || KnowledgeLive::title(view.facts, view.reader, id));
        }
        page
    }

    fn push(&mut self, id: Id, label: impl FnOnce() -> String) {
        if self.total >= self.start && self.rows.len() < PAGE_SIZE {
            self.rows.push((id, label()));
        }
        self.total += 1;
    }
}

/// An open canonical Knowledge revision.
struct OpenPage {
    revision_id: Id,
}

fn render_diagnostic(ui: &mut egui::Ui, message: &str) {
    let color = egui::Color32::from_rgb(0xcc, 0x0a, 0x17);
    egui::Frame::NONE
        .stroke(egui::Stroke::new(1.0, color))
        .inner_margin(egui::Margin::symmetric(8, 4))
        .show(ui, |ui| {
            ui.label(
                egui::RichText::new(format!("INVALID KNOWLEDGE SNAPSHOT · {message}"))
                    .monospace()
                    .small()
                    .strong()
                    .color(color),
            );
        });
}

// ── widget ───────────────────────────────────────────────────────────

/// GORBIE-embeddable knowledge viewer.
///
/// Holds pure UI state plus a cached query snapshot. The knowledge dataset
/// (and optionally a files dataset, for `files:` link resolution) are
/// passed in at render time; the viewer refreshes its cached fact space
/// whenever either dataset revision advances.
///
/// ```ignore
/// let mut viewer = KnowledgeViewer::default();
/// // Inside a GORBIE card, with `knowledge_view` and optional `files_view`:
/// viewer.render(ctx, knowledge_view, files_view);
/// ```
#[derive(Default)]
pub struct KnowledgeViewer {
    file_error: Option<String>,
    search_query: String,
    matches: Option<Matches>,
    /// Rebuilt when Knowledge or files dataset revision changes.
    live: Option<KnowledgeLive>,
    /// Missing maintained indexes are rendered instead of panicking.
    error: Option<((DatasetRevision, Option<DatasetRevision>), String)>,
    /// Lazily-initialized once `live` is populated (needs queries to
    /// build). Dropped whenever `live` is rebuilt.
    graph: Option<KnowledgeGraph>,
    open_pages: Vec<OpenPage>,
    /// Colouring the graph by meaning, when the host can embed a query.
    semantic: Semantic,
}

impl KnowledgeViewer {
    fn open_revision(&mut self, revision_id: Id) {
        self.open_pages
            .retain(|page| page.revision_id != revision_id);
        self.open_pages.push(OpenPage { revision_id });
    }

    fn search_bar(&mut self, ui: &mut egui::Ui, view: DatasetView<'_>) {
        use GORBIE::widgets::{Button, TextField};

        let mut submit = false;
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                submit = ui
                    .add_enabled(!self.search_query.trim().is_empty(), Button::new("GO"))
                    .on_hover_text("Find a title or revision ID prefix (Enter)")
                    .clicked();
                semantic_button(ui, &mut self.semantic, self.search_query.trim());
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    let field = ui.add(
                        TextField::singleline(&mut self.search_query).hint("Title or revision ID"),
                    );
                    if field.changed() {
                        self.matches = None;
                    }
                    submit |= field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                });
            });
        });

        let Some(graph) = &self.graph else { return };
        if submit && !self.search_query.trim().is_empty() {
            self.matches = Some(Matches::search(view, graph, &self.search_query, 0));
        }

        let Some(page) = &mut self.matches else {
            return;
        };
        let mut selected = None;
        match page.total {
            0 => {
                ui.label("No matching title or revision ID");
            }
            1 => selected = Some(page.rows[0].0),
            _ => {
                let mut start = page.start;
                ui.horizontal_wrapped(|ui| {
                    let end = start + page.rows.len();
                    let range = format!("{}–{end} of {} matches", start + 1, page.total);
                    ui.label(egui::RichText::new(range).monospace().small());
                    if ui.add_enabled(start > 0, Button::new("PREV")).clicked() {
                        start -= PAGE_SIZE;
                    }
                    if ui
                        .add_enabled(end < page.total, Button::new("NEXT"))
                        .clicked()
                    {
                        start = end;
                    }
                });
                if start != page.start {
                    *page = Matches::search(view, graph, &self.search_query, start);
                    ui.ctx().request_repaint();
                }
                for (id, title) in &page.rows {
                    ui.push_id(*id, |ui| {
                        ui.horizontal(|ui| {
                            if ui.add(Button::new("OPEN")).clicked() {
                                selected = Some(*id);
                            }
                            ui.vertical(|ui| {
                                ui.add(egui::Label::new(title).truncate())
                                    .on_hover_text(title);
                                ui.label(egui::RichText::new(fmt_id(*id)).monospace().small());
                            });
                        });
                    });
                }
            }
        }
        if let Some(id) = selected {
            self.open_revision(id);
            self.search_query.clear();
            self.matches = None;
        }
    }

    /// Build a viewer with no cached state. State will be populated on
    /// the first `render` call.
    pub fn new() -> Self {
        Self::default()
    }

    /// Offer colouring the graph by similarity to a typed sentence: a
    /// \u{2248} button beside GO. The host must then poll
    /// [`Self::take_semantic_request`] and answer with
    /// [`Self::set_semantic_scores`] or [`Self::set_semantic_error`]; the
    /// viewer never embeds anything itself.
    pub fn with_semantic_colouring(mut self) -> Self {
        self.semantic = Semantic::Idle;
        self
    }

    /// The sentence the reader asked to colour by, once. The viewer then
    /// waits for the host's answer to exactly that sentence.
    pub fn take_semantic_request(&mut self) -> Option<String> {
        match std::mem::take(&mut self.semantic) {
            Semantic::Requested(query) => {
                self.semantic = Semantic::Pending(query.clone());
                Some(query)
            }
            other => {
                self.semantic = other;
                None
            }
        }
    }

    /// Answer a request with each revision's cosine to `query`. Revisions not
    /// given paint as unscored. An answer to a sentence the reader has since
    /// replaced or cleared is dropped, so a slow embed cannot paint over a
    /// newer question.
    pub fn set_semantic_scores(
        &mut self,
        query: &str,
        cosines: impl IntoIterator<Item = (Id, f32)>,
        note: Option<String>,
    ) {
        if matches!(&self.semantic, Semantic::Pending(pending) if pending == query) {
            self.semantic = Semantic::Shown(SemanticColouring::new(
                query.to_string(),
                cosines.into_iter().collect(),
                note,
            ));
        }
    }

    /// Answer a request with why it could not be scored.
    pub fn set_semantic_error(&mut self, query: &str, error: String) {
        if matches!(&self.semantic, Semantic::Pending(pending) if pending == query) {
            self.semantic = Semantic::Failed {
                query: query.to_string(),
                error,
            };
        }
    }

    /// Render the viewer into a GORBIE card context. `knowledge_view` is the
    /// knowledge dataset; `files_view` is optional — when provided, the
    /// viewer will resolve `files:<selector>` links and open the resulting
    /// blobs via the platform `open` command.
    pub fn render(
        &mut self,
        ctx: &mut CardCtx<'_>,
        knowledge_view: DatasetView<'_>,
        files_view: Option<DatasetView<'_>>,
    ) {
        self.render_with_file_action(ctx, knowledge_view, files_view, |selector| {
            KnowledgeLive::open_file(files_view, selector, || Ok(()))
        });
    }

    /// Resolve/export from the supplied immutable clicked observation. Call on
    /// a host worker when I/O must not block its UI; `before_export` is the
    /// admission point after payload acquisition and before filesystem/open.
    pub fn open_file_with(
        files: DatasetView<'_>,
        selector: &str,
        before_export: impl FnMut() -> Result<(), String>,
    ) -> Result<(), String> {
        KnowledgeLive::open_file(Some(files), selector, before_export)
    }

    /// Hosts may queue file actions on their own worker. The action receives
    /// the clicked selector; the host must retain this exact Files observation.
    pub fn render_with_file_action(
        &mut self,
        ctx: &mut CardCtx<'_>,
        knowledge_view: DatasetView<'_>,
        files_view: Option<DatasetView<'_>>,
        mut open_file: impl FnMut(&str) -> Result<(), String>,
    ) {
        let knowledge_reader = knowledge_view.reader;
        ctx.section("Knowledge", |ctx| {
        if let Some(error) = self.file_error.as_ref() {
            render_diagnostic(ctx.ui_mut(), error);
        }
        // Refresh cached spaces if either revision changed since the last frame.
        let knowledge_revision = knowledge_view.revision;
        let files_revision = files_view.map(|view| view.revision);
        let need_refresh = match self.live.as_ref() {
            None => self
                .error
                .as_ref()
                .is_none_or(|(revisions, _)| *revisions != (knowledge_revision, files_revision)),
            Some(l) => {
                l.cached_revision != knowledge_revision
                    || l.files_cached_revision != files_revision
            }
        };
        if need_refresh {
            self.matches = None;
            match KnowledgeLive::refresh(knowledge_view, files_view) {
                Ok(live) => {
                    self.live = Some(live);
                    self.error = None;
                }
                Err(error) => {
                    self.live = None;
                    self.error = Some(((knowledge_revision, files_revision), error));
                }
            }
            // A failed refresh has no dataset to read, so the graph goes; a
            // successful one keeps it and retargets below.
            if self.error.is_some() {
                self.graph = None;
            }
        }

        if let Some((_, error)) = self.error.as_ref() {
            render_diagnostic(ctx.ui_mut(), error);
            return;
        }

        if self.live.is_none() {
            return;
        }

        // ── force-directed graph ─────────────────────────────────────
        match self.graph.as_mut() {
            None => self.graph = Some(KnowledgeGraph::from_knowledge(knowledge_view)),
            Some(graph) if need_refresh => graph.refresh(knowledge_view),
            Some(_) => {}
        }
        // Keep choices next to the field, above the tall graph. An all-archived
        // collection can still be searched by revision ID.
        self.search_bar(ctx.ui_mut(), knowledge_view);

        // Empty state when the Knowledge collection has no live entries —
        // otherwise the graph is a blank canvas.
        let graph_is_empty = self
            .graph
            .as_ref()
            .map(|g| g.node_count() == 0)
            .unwrap_or(true);
        if graph_is_empty {
            let ui = ctx.ui_mut();
            ui.add_space(16.0);
            ui.vertical_centered(|ui| {
                let muted = egui::Color32::from_rgb(0x8a, 0x8a, 0x8a);
                ui.label(egui::RichText::new("\u{1f4d6}").size(28.0).color(muted));
                ui.add_space(4.0);
                ui.label(
                    egui::RichText::new("No live entries in this Knowledge collection")
                        .monospace()
                        .small()
                        .strong()
                        .color(muted),
                );
                ui.add_space(2.0);
                ui.label(
                    egui::RichText::new(
                        "Create one via `knowledge create` and reopen the pile.",
                    )
                    .small()
                    .color(muted),
                );
            });
            ui.add_space(16.0);
        }
        if let Some(graph) = self.graph.as_mut().filter(|g| g.node_count() > 0) {
            // Advance the force layout every frame. The meta info is
            // overlaid inside the viewport itself — see KnowledgeGraph::show.
            let stats = graph.step();
            // Graph is rendered OUTSIDE the grid so it uses the full
            // section width without the grid cell's edge padding —
            // visually the force-directed view becomes edge-to-edge
            // like the timeline viewport.
            let mut search = ctx.search();
            let colouring = match &self.semantic {
                Semantic::Shown(colouring) => Some(colouring),
                _ => None,
            };
            let clicked_node = graph.show(ctx.ui_mut(), &mut search, colouring);
            // The host answers from its own worker; look again until it has.
            if matches!(self.semantic, Semantic::Requested(_) | Semantic::Pending(_)) {
                ctx.ctx()
                    .request_repaint_after(std::time::Duration::from_millis(200));
            }
            if let Some(revision_id) = clicked_node {
                if !self
                    .open_pages
                    .iter()
                    .any(|page| page.revision_id == revision_id)
                {
                    self.open_pages.push(OpenPage { revision_id });
                }
            }
            // Repaint only while something is moving. This ran unconditionally
            // every frame, so a settled graph burned a core at display rate
            // forever; `quiet` is a repaint gate and deliberately not a claim
            // that the layout converged.
            if !stats.quiet {
                ctx.ctx().request_repaint();
            }
        }

        match &self.semantic {
            Semantic::Requested(query) | Semantic::Pending(query) => {
                ctx.ui_mut().label(
                    egui::RichText::new(format!("\u{2248} embedding \"{query}\"\u{2026}"))
                        .monospace()
                        .small()
                        .weak(),
                );
            }
            Semantic::Failed { query, error } => {
                render_diagnostic(
                    ctx.ui_mut(),
                    &format!("could not colour by \"{query}\": {error}"),
                );
            }
            _ => {}
        }

        // ── floating knowledge page cards ─────────────────────────────────
        let open_snapshot: Vec<Id> = self
            .open_pages
            .iter()
            .map(|page| page.revision_id)
            .collect();
        let mut to_close: Vec<Id> = Vec::new();
        let mut to_open_from_link: Vec<(Id, bool)> = Vec::new();
        let mut to_open_file: Vec<String> = Vec::new();

        for revision_id in open_snapshot {
            let revision_bytes: &[u8] = revision_id.as_ref();
            let mut revision_key = [0u8; 16];
            revision_key.copy_from_slice(revision_bytes);

            let revision = KnowledgeLive::revision(knowledge_view.facts, revision_id);
            let entry = revision.as_ref().and_then(|_| {
                knowledge_view
                    .latest_index(metadata::supersedes.id())
                    .and_then(|order| crate::knowledge::entry(knowledge_view.facts, order, revision_id))
            });
            let title = KnowledgeLive::title(knowledge_view.facts, knowledge_reader, revision_id);
            let content = KnowledgeLive::content(knowledge_view.facts, knowledge_reader, revision_id);
            let entry_key = entry
                .as_ref()
                .and_then(KnowledgeLive::entry_key)
                .unwrap_or(revision_id);
            let color = frag_color(entry_key);
            let frontier_position = entry.as_ref().and_then(|entry| {
                entry
                    .frontier
                    .iter()
                    .position(|head| head.id == revision_id)
            });
            let state_label = match (entry.as_ref(), frontier_position) {
                (Some(entry), Some(index)) if entry.frontier.len() > 1 => {
                    format!("FORK HEAD {}/{}", index + 1, entry.frontier.len())
                }
                (Some(_), Some(_)) => "HEAD".to_owned(),
                (Some(_), None) => "HISTORICAL".to_owned(),
                (None, _) => "MISSING".to_owned(),
            };
            let archived = revision
                .as_ref()
                .is_some_and(|row| row.tags.contains(&TAG_ARCHIVED_ID));

            ctx.push_id(revision_key, |ctx| {
                let resp = ctx.float(|ctx| {
                    ctx.grid(|g| {
                        if revision.is_none() {
                            g.full(|ctx| {
                                ctx.add(
                                    egui::Label::new(
                                        egui::RichText::new("Link target not found").heading(),
                                    )
                                    .wrap(),
                                );
                            });
                            g.full(|ctx| {
                                ctx.label(
                                    egui::RichText::new(format!("knowledge:{revision_id:x}"))
                                        .monospace()
                                        .small()
                                        .color(color),
                                );
                            });
                            g.full(|ctx| { ctx.separator(); });
                            g.full(|ctx| {
                                ctx.label(
                                    "This link points to an ID that doesn't exist in Knowledge. \
                                     The target may have been deleted, or the link may contain a typo.",
                                );
                            });
                            return;
                        }

                        // Heading row: identity-colored dot swatch + title.
                        g.full(|ctx| {
                            ctx.ui_mut().horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 8.0;
                                let (dot_rect, _) = ui.allocate_exact_size(
                                    egui::vec2(10.0, 10.0),
                                    egui::Sense::hover(),
                                );
                                ui.painter().circle_filled(
                                    dot_rect.center(),
                                    5.0,
                                    color,
                                );
                                ui.add(
                                    egui::Label::new(egui::RichText::new(&title).heading())
                                        .wrap(),
                                );
                            });
                        });

                        // A revision DAG has no honest scalar "latest" or
                        // prev/next order. Show the exact revision and its
                        // causal/frontier role instead of reintroducing a
                        // timestamp winner through navigation chrome.
                        g.place(8, |ctx| {
                            ctx.label(
                                egui::RichText::new(format!("knowledge:{revision_id:x}"))
                                    .monospace()
                                    .small()
                                    .color(color),
                            );
                        });
                        g.place(4, |ctx| {
                            ctx.ui_mut().with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let mut label = state_label.clone();
                                    if archived {
                                        label.push_str(" · ARCHIVED");
                                    }
                                    ui.label(
                                        egui::RichText::new(label)
                                            .monospace()
                                            .small()
                                            .strong(),
                                    );
                                },
                            );
                        });

                        g.full(|ctx| { ctx.separator(); });

                        g.full(|ctx| {
                            let displayed = crate::knowledge::content_with_original_sources(
                                knowledge_view.facts, revision_id, content.clone(),
                            );
                            match render_knowledge_content(ctx, &displayed) {
                                Some(LinkClick::Knowledge(id)) => {
                                    to_open_from_link.push((id, false))
                                }
                                Some(LinkClick::KnowledgeEntry(id)) => {
                                    to_open_from_link.push((id, true))
                                }
                                Some(LinkClick::File(hex)) => to_open_file.push(hex),
                                None => {}
                            }
                        });
                    });
                });
                if resp.closed {
                    to_close.push(revision_id);
                }
            });
        }

        for id in to_close {
            self.open_pages.retain(|page| page.revision_id != id);
        }
        for (selector, follow_entry) in to_open_from_link {
            let mut revisions = if follow_entry {
                KnowledgeLive::resolve_entry_selector(knowledge_view, selector)
            } else {
                KnowledgeLive::resolve_selector(knowledge_view.facts, selector)
            };
            if revisions.is_empty() {
                revisions.push(selector);
            }
            for revision_id in revisions {
                self.open_revision(revision_id);
            }
        }
        for hex in to_open_file {
            self.file_error = open_file(&hex).err();
        }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::knowledge::{self, RevisionDraft};
    use crate::schemas::files::file as file_attrs;
    use crate::schemas::wiki::{attrs, KIND_VERSION_ID};
    use ed25519_dalek::SigningKey;
    use hifitime::Epoch;
    use triblespace::core::metadata;
    use triblespace::macros::{find, pattern};
    use triblespace::prelude::*;

    fn semantic_id(byte: u8) -> Id {
        Id::new([byte; 16]).expect("non-nil id")
    }

    #[test]
    fn semantic_colouring_spans_the_scored_range_and_leaves_unscored_alone() {
        let colouring = SemanticColouring::new(
            "fp4".into(),
            [
                (semantic_id(1), 0.20),
                (semantic_id(2), 0.30),
                (semantic_id(3), 0.25),
            ]
            .into_iter()
            .collect(),
            None,
        );
        assert_eq!(colouring.position(semantic_id(1)), Some(0.0));
        assert_eq!(colouring.position(semantic_id(2)), Some(1.0));
        let middle = colouring.position(semantic_id(3)).unwrap();
        assert!((middle - 0.5).abs() < 1e-5, "{middle}");
        assert_eq!(colouring.position(semantic_id(4)), None);
    }

    #[test]
    fn a_semantic_answer_to_a_replaced_sentence_is_dropped() {
        let mut viewer = KnowledgeViewer::new();
        assert_eq!(viewer.take_semantic_request(), None);
        let mut viewer = viewer.with_semantic_colouring();
        viewer.semantic = Semantic::Requested("old".into());
        assert_eq!(viewer.take_semantic_request().as_deref(), Some("old"));
        assert_eq!(viewer.take_semantic_request(), None, "asked once");
        viewer.semantic = Semantic::Requested("new".into());
        assert_eq!(viewer.take_semantic_request().as_deref(), Some("new"));
        viewer.set_semantic_scores("old", [(semantic_id(1), 0.9)], None);
        assert!(matches!(viewer.semantic, Semantic::Pending(ref q) if q == "new"));
        viewer.set_semantic_scores("new", [(semantic_id(1), 0.9)], None);
        assert!(matches!(viewer.semantic, Semantic::Shown(ref c) if c.query == "new"));
    }

    fn at(seconds: f64) -> knowledge::IntervalValue {
        let instant = Epoch::from_tai_seconds(seconds);
        (instant, instant).try_to_inline().unwrap()
    }

    fn revision(
        output: &mut Fragment,
        author: Id,
        title: &str,
        tags: &[Id],
        parents: &[Id],
        seconds: f64,
    ) -> Id {
        let (fragment, revision) = knowledge::revision_record(RevisionDraft {
            title: title.to_owned(),
            content: format!("content for {title}"),
            tags: tags.iter().copied().collect(),
            predecessors: parents.iter().copied().collect(),
            author,
            authored_at: at(seconds),
        })
        .unwrap();
        *output += fragment;
        revision
    }

    #[test]
    fn cancellation_after_writing_a_knowledge_file_never_launches_or_removes_an_older_preview() {
        let directory = tempfile::tempdir().unwrap();
        let parent = directory.path().join("exports");
        let previous = parent.join("previous");
        std::fs::create_dir_all(&previous).unwrap();
        std::fs::write(previous.join("old"), b"keep").unwrap();
        let mut checks = 0;
        let result = preview_file(
            b"new file",
            "file.txt",
            &parent,
            &mut || {
                checks += 1;
                if checks == 4 {
                    let owned = std::fs::read_dir(&parent)
                        .unwrap()
                        .map(|entry| entry.unwrap().path())
                        .find(|path| *path != previous)
                        .unwrap();
                    assert_eq!(std::fs::read(owned.join("file.txt")).unwrap(), b"new file");
                    return Err("workspace changed during write".into());
                }
                Ok(())
            },
            |_| panic!("a cancelled preview must not launch"),
        );
        assert!(result.is_err());
        assert_eq!(checks, 4);
        assert_eq!(std::fs::read_dir(&parent).unwrap().count(), 1);
        assert_eq!(std::fs::read(previous.join("old")).unwrap(), b"keep");
    }

    #[test]
    fn successful_knowledge_preview_keeps_its_owned_bytes_for_the_external_viewer() {
        let directory = tempfile::tempdir().unwrap();
        let mut launched = None;
        preview_file(
            b"retained",
            "file.txt",
            directory.path(),
            &mut || Ok(()),
            |path| {
                launched = Some(path.to_owned());
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(std::fs::read(launched.unwrap()).unwrap(), b"retained");
    }

    fn observe(change: Fragment) -> crate::widgets::storage::WorkspaceObservation {
        use crate::schemas::wiki::DEFAULT_SCOPE_ID;
        use crate::storage::CollectionRoutes;
        use crate::widgets::storage::WorkspaceObservation;
        use triblespace::core::repo::pile::Pile;

        let file = tempfile::NamedTempFile::new().unwrap();
        let signer = SigningKey::from_bytes(&[61; 32]);
        let mut pile = Pile::open_as(file.path(), signer.verifying_key()).unwrap();
        knowledge::commit_collection(&mut pile, &signer, change).unwrap();
        knowledge::carry_for_tests(&mut pile, &signer);
        let source =
            crate::collection_names::open(&mut pile, DEFAULT_SCOPE_ID, signer.verifying_key())
                .unwrap();
        let routes = CollectionRoutes::from([(DEFAULT_SCOPE_ID, source.handle())]);
        let observation =
            pollster::block_on(WorkspaceObservation::observe(&mut pile, &signer, &routes)).unwrap();
        pile.close().unwrap();
        observation
    }

    #[test]
    fn hex_words_and_ambiguous_prefixes_keep_every_revision_once() {
        let mut fragment = Fragment::empty();
        let first = semantic_id(0xfa);
        let second = semantic_id(0xfb);
        let third = semantic_id(0x10);
        let old = semantic_id(0xf0);
        for (id, name) in [
            (first, "Face"),
            (second, "Face"),
            (third, "Cafe"),
            (old, "Old"),
        ] {
            let title = fragment.put::<UTF8String, _>(name.to_owned());
            let content = fragment.put::<UTF8String, _>(fmt_id(id));
            fragment += entity! { ExclusiveId::force_ref(&id) @
                metadata::tag: &KIND_VERSION_ID,
                attrs::title: title,
                attrs::content: content,
                metadata::created_at: at(1.0),
                metadata::supersedes?: (id == first).then_some(old),
            };
        }
        let observation = observe(fragment);
        let view = observation
            .loaded_context()
            .dataset(crate::widgets::SourceKey::Knowledge)
            .unwrap();
        let graph = KnowledgeGraph::from_knowledge(view);
        let ids = |q: &str| {
            Matches::search(view, &graph, q, 0)
                .rows
                .into_iter()
                .map(|(id, _)| id)
                .collect::<Vec<_>>()
        };
        assert_eq!(ids("FaCe"), [first, second]);
        assert_eq!(ids("CAFE"), [third]);
        assert_eq!(ids("F"), [third, first, second, old]);
        assert_eq!(ids("f0"), [old]);
        assert_eq!(ids(&fmt_id(old)), [old]);
        assert!(ids("old").is_empty());
        assert!(ids("deed").is_empty());
    }

    /// Exercise the dashboard's render path with actual pointer and keyboard
    /// events. Inspect both what was painted and every page the widget opened.
    #[test]
    fn choose_one_later_match_and_discard_results_on_refresh() {
        use egui::{epaint::Shape, Event, Key, Pos2, Rect};
        use std::{cell::RefCell, rc::Rc};

        let signer = SigningKey::from_bytes(&[7; 32]);
        let (mut fragment, author) = knowledge::author_record(&signer.verifying_key());
        for i in 0..PAGE_SIZE {
            revision(&mut fragment, author, &format!("Guide {i}"), &[], &[], 1.0);
        }
        // Two separate entries with the same title on the last page.
        let prior = revision(&mut fragment, author, "Draft", &[], &[], 1.0);
        let same = revision(&mut fragment, author, "Guide Z", &[], &[prior], 2.0);
        let last = revision(&mut fragment, author, "Guide Z", &[], &[], 2.0);
        let source = Rc::new(RefCell::new(observe(fragment)));
        let opened = Rc::new(RefCell::new(Vec::new()));
        let ctx = egui::Context::default();
        let data = source.clone();
        let pages = opened.clone();
        let mut notebook = GORBIE::NotebookConfig::new("Knowledge search")
            .without_editor()
            .embedded(&ctx, move |nb| {
                let (data, pages) = (data.clone(), pages.clone());
                nb.state(
                    "knowledge",
                    KnowledgeViewer::default,
                    move |card, viewer| {
                        let observation = data.borrow();
                        let view = observation
                            .loaded_context()
                            .dataset(crate::widgets::SourceKey::Knowledge)
                            .unwrap();
                        viewer.render_with_file_action(card, view, None, |_| {
                            panic!("unexpected file")
                        });
                        *pages.borrow_mut() =
                            viewer.open_pages.iter().map(|p| p.revision_id).collect();
                    },
                );
            });
        ctx.global_style_mut(|s| s.animation_time = 0.0);
        let mut time = 0.0;
        let mut frame = |events| {
            time += 0.1;
            let output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(800.0, 1600.0))),
                    time: Some(time),
                    events,
                    ..Default::default()
                },
                |ui| notebook.show(ui, None),
            );
            fn visit(shape: &Shape, painted: &mut Vec<(String, Pos2)>) {
                match shape {
                    Shape::Text(t) => painted.push((
                        t.galley.text().to_owned(),
                        t.pos + t.galley.rect.center().to_vec2(),
                    )),
                    Shape::Vec(group) => group.iter().for_each(|s| visit(s, painted)),
                    _ => {}
                }
            }
            let mut painted = Vec::new();
            for shape in output.shapes {
                visit(&shape.shape, &mut painted);
            }
            painted
        };
        let click = |frame: &mut dyn FnMut(Vec<Event>) -> Vec<(String, Pos2)>, label: &str| {
            let painted = frame(vec![]);
            let pos = painted
                .iter()
                .find(|(t, _)| t == label)
                .unwrap_or_else(|| panic!("missing {label} in {painted:?}"))
                .1;
            for pressed in [true, false] {
                frame(vec![
                    Event::PointerMoved(pos),
                    Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: Default::default(),
                    },
                ]);
            }
        };
        let enter = || Event::Key {
            key: Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Default::default(),
        };

        frame(vec![]);
        click(&mut frame, "Title or revision ID");
        frame(vec![Event::Text("guide".into()), enter()]);
        let first = frame(vec![]);
        assert!(
            first.iter().any(|(t, _)| t == "1–6 of 8 matches"),
            "{first:?}"
        );
        assert_eq!(first.iter().filter(|(t, _)| t == "OPEN").count(), PAGE_SIZE);
        assert!(opened.borrow().is_empty());
        click(&mut frame, "NEXT");
        let later = frame(vec![]);
        assert!(
            later.iter().any(|(t, _)| t == "7–8 of 8 matches"),
            "{later:?}"
        );
        let ids: Vec<_> = later.iter().filter_map(|(t, _)| Id::from_hex(t)).collect();
        assert_eq!(ids.len(), 2);
        assert!(ids.contains(&same) && ids.contains(&last));
        eprintln!("Knowledge chooser at 800 pt, second page: {later:?}");
        click(&mut frame, "PREV");
        click(&mut frame, "NEXT");
        assert!(opened.borrow().is_empty());
        click(&mut frame, "OPEN");
        frame(vec![]);
        assert_eq!(*opened.borrow(), [ids[0]]);
        eprintln!(
            "Only open revision after first OPEN on page two: {:?}",
            opened.borrow()
        );

        click(&mut frame, "Title or revision ID");
        frame(vec![Event::Text("guide".into())]);
        click(&mut frame, "GO");
        assert!(frame(vec![]).iter().any(|(t, _)| t == "NEXT"));
        let (mut fresh, author) = knowledge::author_record(&signer.verifying_key());
        let only = revision(&mut fresh, author, "Only guide", &[], &[], 3.0);
        *source.borrow_mut() = observe(fresh);
        assert!(!frame(vec![])
            .iter()
            .any(|(t, _)| t == "NEXT" || t == "OPEN"));
        click(&mut frame, "guide");
        frame(vec![enter()]);
        assert_eq!(*opened.borrow(), [ids[0], only]);
    }

    #[test]
    fn canonical_projection_keeps_every_fork_head_visible() {
        let signer = SigningKey::from_bytes(&[7; 32]);
        let (mut fragment, author) = knowledge::author_record(&signer.verifying_key());

        let base = revision(&mut fragment, author, "base", &[], &[], 1.0);
        let left = revision(&mut fragment, author, "left", &[], &[base], 2.0);
        let right = revision(&mut fragment, author, "right", &[], &[base], 3.0);
        let independent = revision(&mut fragment, author, "independent", &[], &[], 4.0);
        let archived_root = revision(&mut fragment, author, "archived root", &[], &[], 5.0);
        let live = revision(&mut fragment, author, "live", &[], &[archived_root], 6.0);
        let archived = revision(
            &mut fragment,
            author,
            "archived",
            &[TAG_ARCHIVED_ID],
            &[archived_root],
            7.0,
        );

        let derived = triblespace::core::collection::latest::derive_element(
            &fragment.facts().clone().to_blob(),
            metadata::supersedes.id(),
        )
        .unwrap();
        let order = triblespace::core::collection::latest::LatestIndex::decode(&derived).unwrap();
        let projected = KnowledgeLive::projected_heads(fragment.facts(), &order);
        let by_revision: BTreeMap<_, _> = projected
            .iter()
            .map(|head| (head.revision_id, *head))
            .collect();

        assert_eq!(projected.len(), 5);
        assert_eq!(
            projected
                .iter()
                .map(|head| head.entry_key)
                .collect::<BTreeSet<_>>()
                .len(),
            3,
            "independent roots remain distinct entries"
        );
        assert_eq!(by_revision[&left].fork_width, 2);
        assert_eq!(by_revision[&right].fork_width, 2);
        assert_eq!(by_revision[&live].fork_width, 2);
        assert_eq!(by_revision[&archived].fork_width, 2);
        assert!(by_revision[&archived].archived);
        assert!(!by_revision[&live].archived);
        assert!(by_revision.contains_key(&independent));
        assert_eq!(
            KnowledgeLive::resolve_selector(fragment.facts(), left),
            vec![left],
            "an intrinsic revision selector stays exact"
        );

        assert_eq!(
            KnowledgeLive::resolve_entry_selector_with_order(fragment.facts(), &order, base),
            vec![left, right],
            "an entry-qualified root selector follows the complete frontier"
        );
    }

    #[test]
    fn typed_knowledge_links_distinguish_live_entries_from_exact_edges() {
        let id = Id::new([0xab; 16]).unwrap();
        let hex = format!("{id:x}");
        assert_eq!(parse_knowledge_link_target(&hex), Some((id, false)));
        assert_eq!(
            parse_knowledge_link_target(&format!("reviews:{hex}")),
            Some((id, false)),
            "ordinary typed edges still cite an exact revision"
        );
        assert_eq!(
            parse_knowledge_link_target(&format!("entry:{hex}")),
            Some((id, true)),
            "entry is the one explicit follow-frontier link kind"
        );
    }

    /// A legacy anchor id names nothing. Its facts stay in the store — the
    /// fixture writes them — but the viewer resolves revisions only, so an
    /// anchor click opens no pane instead of silently opening today's text.
    #[test]
    fn a_legacy_anchor_selector_resolves_to_nothing() {
        let fragment_id = Id::new([0xa1; 16]).unwrap();
        let first = Id::new([0xb1; 16]).unwrap();
        let second = Id::new([0xb2; 16]).unwrap();
        let mut fragment = Fragment::empty();
        let title = fragment.put::<UTF8String, _>("legacy title".to_owned());
        let content = fragment.put::<UTF8String, _>("legacy content".to_owned());
        fragment += entity! { ExclusiveId::force_ref(&first) @
            metadata::tag: &KIND_VERSION_ID,
            attrs::fragment: fragment_id,
            attrs::title: title,
            attrs::content: content,
            metadata::created_at: at(1.0),
        };
        fragment += entity! { ExclusiveId::force_ref(&second) @
            metadata::tag: &KIND_VERSION_ID,
            attrs::fragment: fragment_id,
            attrs::title: title,
            attrs::content: content,
            metadata::created_at: at(2.0),
        };

        assert_eq!(
            KnowledgeLive::resolve_selector(fragment.facts(), first),
            vec![first],
            "a revision id still resolves to itself"
        );
        assert_eq!(
            KnowledgeLive::resolve_selector(fragment.facts(), second),
            vec![second]
        );
        assert!(
            KnowledgeLive::resolve_selector(fragment.facts(), fragment_id).is_empty(),
            "an anchor id resolves to nothing"
        );
    }

    #[test]
    fn shared_file_bytes_use_the_digest_instead_of_a_name_winner() {
        let first = crate::files::stage(b"shared".to_vec(), "alpha.txt", "text/plain").unwrap();
        let content = find!(
            value: crate::files::ContentHandle,
            pattern!(&first, [{ _?file @ file_attrs::content: ?value }])
        )
        .next()
        .unwrap();
        let second = crate::files::stage(b"shared".to_vec(), "beta.txt", "text/plain").unwrap();
        let mut fragment = first;
        fragment += second;
        let mut blobs = fragment.blobs().clone();
        let reader = blobs.snapshot().unwrap();
        let resolved = crate::files::resolve_file(
            fragment.facts(),
            &reader,
            &crate::files::content_hash_hex(content),
        )
        .unwrap();

        assert_eq!(resolved.names, ["alpha.txt", "beta.txt"]);
        assert_eq!(
            resolved_file_name(&resolved),
            crate::files::content_hash_hex(content)
        );
    }
}
