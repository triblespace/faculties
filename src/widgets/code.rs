//! Read-only GORBIE-embeddable Code browser backed directly by stored Code facts.
//!
//! Reads scans, units, source blobs, occurrences, compiler-checked (`rustc-v1`)
//! and syntactic (`rust-nav-v1` / `rust-nav-v2`) bindings on demand against one
//! frozen [`DatasetView`], sharing the exact resolution and conflict-honesty
//! logic of [`crate::code::navigate`] with zero shadow catalog.
//!
//! ```ignore
//! let mut panel = CodeViewer::default();
//! panel.render(ctx, code_ws);
//! ```

use std::collections::BTreeSet;

use GORBIE::prelude::CardCtx;
use GORBIE::themes::colorhash;

use triblespace::core::id::Id;

use crate::code::navigate::{
    definition_in_view, references_in_view, scans_in_view, unit_source_and_tokens,
    units_in_scan_view, Answer, Bound, Definition, References, ScanOverview, Selection, TokenKind,
    UnitEntry, UnitToken, EVIDENCE, EVIDENCE_RUSTC, EVIDENCE_V2,
};
use crate::schemas::code::{RESOLVER_RUSTC_V1, RESOLVER_RUST_NAV_V2};
use crate::widgets::storage::{DatasetRevision, DatasetView};

/// Maximum files rendered as quick chips when no filter is active.
const MAX_VISIBLE_UNITS: usize = 40;
/// Files longer than this open in a focused window around the active line until expanded.
const WINDOW_THRESHOLD_LINES: usize = 160;
const WINDOW_RADIUS_LINES: usize = 60;

// ── Palette (RAL-aligned, contrast & red-color-deficiency aware) ────────

fn color_muted(ui: &egui::Ui) -> egui::Color32 {
    if ui.visuals().dark_mode {
        egui::Color32::from_rgb(0x9a, 0x9a, 0x9a)
    } else {
        egui::Color32::from_rgb(0x66, 0x66, 0x66)
    }
}

fn color_frame(ui: &egui::Ui) -> egui::Color32 {
    if ui.visuals().dark_mode {
        egui::Color32::from_rgb(0x2f, 0x37, 0x3b)
    } else {
        egui::Color32::from_rgb(0xd8, 0xd8, 0xd0)
    }
}

fn color_surface_alt(ui: &egui::Ui) -> egui::Color32 {
    if ui.visuals().dark_mode {
        egui::Color32::from_rgb(0x24, 0x26, 0x28)
    } else {
        egui::Color32::from_rgb(0xf2, 0xf4, 0xe8)
    }
}

/// RAL 2005 luminous orange — compiler-checked (`rustc-v1`) accent & active focus.
fn color_rustc_accent(ui: &egui::Ui) -> egui::Color32 {
    if ui.visuals().dark_mode {
        egui::Color32::from_rgb(0xff, 0x62, 0x38)
    } else {
        egui::Color32::from_rgb(0xd9, 0x2d, 0x00)
    }
}

/// RAL 5012 light blue — syntactic (`rust-nav-v1`/`v2`) accent.
fn color_syntactic_accent(ui: &egui::Ui) -> egui::Color32 {
    if ui.visuals().dark_mode {
        egui::Color32::from_rgb(0x63, 0xb0, 0xe8)
    } else {
        egui::Color32::from_rgb(0x1f, 0x6a, 0xa5)
    }
}

/// Soft highlight tint for the jumped-to target line.
fn color_line_highlight(ui: &egui::Ui) -> egui::Color32 {
    if ui.visuals().dark_mode {
        egui::Color32::from_rgb(0x3a, 0x2b, 0x22)
    } else {
        egui::Color32::from_rgb(0xff, 0xf1, 0xdc)
    }
}

/// Chip background for active navigation / selection pills.
fn color_active_chip(ui: &egui::Ui) -> egui::Color32 {
    if ui.visuals().dark_mode {
        egui::Color32::from_rgb(0xff, 0x45, 0x18)
    } else {
        egui::Color32::from_rgb(0x1c, 0x1c, 0x1c)
    }
}

// ── Lightweight revision-keyed display state (not a row catalog) ────────

#[derive(Clone, Debug, Eq, PartialEq)]
struct NavSpot {
    scan: Id,
    path: String,
    selection: Option<Selection>,
    highlight_line: Option<u64>,
}

struct OpenUnit {
    revision: DatasetRevision,
    scan: Id,
    path: String,
    source: String,
    tokens: Vec<UnitToken>,
    compiler_count: usize,
    syntactic_count: usize,
    decl_count: usize,
}

struct InspectedSpot {
    revision: DatasetRevision,
    scan: Id,
    selection: Selection,
    definition: Result<Definition, String>,
    references: Option<Result<References, String>>,
}

/// Interactive, compiler-backed Code browser widget.
pub struct CodeViewer {
    cached_revision: Option<DatasetRevision>,
    scans: Vec<ScanOverview>,
    selected_repo: Option<String>,
    selected_scan: Option<Id>,
    units_for_scan: Option<(DatasetRevision, Id)>,
    units: Vec<UnitEntry>,
    selected_path: Option<String>,
    unit_filter: String,
    open_unit: Option<OpenUnit>,
    selected_spot: Option<Selection>,
    highlight_line: Option<u64>,
    inspected: Option<InspectedSpot>,
    show_full_file: bool,
    history: Vec<NavSpot>,
    forward: Vec<NavSpot>,
    diagnostic: Option<String>,
}

impl Default for CodeViewer {
    fn default() -> Self {
        Self {
            cached_revision: None,
            scans: Vec::new(),
            selected_repo: None,
            selected_scan: None,
            units_for_scan: None,
            units: Vec::new(),
            selected_path: None,
            unit_filter: String::new(),
            open_unit: None,
            selected_spot: None,
            highlight_line: None,
            inspected: None,
            show_full_file: false,
            history: Vec::new(),
            forward: Vec::new(),
            diagnostic: None,
        }
    }
}

impl CodeViewer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Select a specific scan revision. Keeps the current path and cursor when present
    /// so cross-revision bindings re-evaluate immediately.
    pub fn select_scan(&mut self, scan: Id) {
        if self.selected_scan != Some(scan) {
            self.selected_scan = Some(scan);
            self.units_for_scan = None;
            self.open_unit = None;
            self.inspected = None;
        }
    }

    /// Open a repo-relative path within the active scan.
    pub fn select_path(&mut self, path: impl Into<String>) {
        let path = path.into();
        if self.selected_path.as_deref() != Some(path.as_str()) {
            self.selected_path = Some(path);
            self.selected_spot = None;
            self.highlight_line = None;
            self.open_unit = None;
            self.inspected = None;
            self.show_full_file = false;
        }
    }

    /// Inspect a specific `path:line:col` occurrence (1-based line and column).
    pub fn inspect(&mut self, selection: Selection) {
        self.selected_path = Some(selection.path.clone());
        self.highlight_line = Some(selection.line);
        self.selected_spot = Some(selection);
        self.inspected = None;
    }

    pub fn selected_scan(&self) -> Option<Id> {
        self.selected_scan
    }

    pub fn selected_path(&self) -> Option<&str> {
        self.selected_path.as_deref()
    }

    pub fn active_definition(&self) -> Option<&Definition> {
        self.inspected.as_ref()?.definition.as_ref().ok()
    }

    pub fn active_references(&self) -> Option<&References> {
        self.inspected.as_ref()?.references.as_ref()?.as_ref().ok()
    }

    /// Jump to the unique resolved declaration of the currently inspected occurrence,
    /// recording the origin on the Back stack. Returns `true` if navigation happened.
    pub fn jump_to_definition(&mut self, dataset: DatasetView<'_>) -> bool {
        self.sync(dataset);
        let Some(decl) = self
            .inspected
            .as_ref()
            .and_then(|i| i.definition.as_ref().ok())
            .and_then(|d| d.declaration())
            .cloned()
        else {
            return false;
        };
        let target = Selection {
            path: decl.site.path,
            line: decl.site.start.line,
            column: decl.site.start.column,
        };
        self.navigate_to(target);
        self.sync(dataset);
        true
    }

    /// Step back to the previous location on the Smalltalk navigation stack.
    pub fn go_back(&mut self) -> bool {
        let Some(prev) = self.history.pop() else {
            return false;
        };
        if let Some(current) = self.current_nav_spot() {
            self.forward.push(current);
        }
        self.apply_nav_spot(prev);
        true
    }

    /// Step forward on the navigation stack.
    pub fn go_forward(&mut self) -> bool {
        let Some(next) = self.forward.pop() else {
            return false;
        };
        if let Some(current) = self.current_nav_spot() {
            self.history.push(current);
        }
        self.apply_nav_spot(next);
        true
    }

    fn current_nav_spot(&self) -> Option<NavSpot> {
        Some(NavSpot {
            scan: self.selected_scan?,
            path: self.selected_path.clone()?,
            selection: self.selected_spot.clone(),
            highlight_line: self.highlight_line,
        })
    }

    fn apply_nav_spot(&mut self, spot: NavSpot) {
        if self.selected_scan != Some(spot.scan) {
            self.selected_scan = Some(spot.scan);
            self.units_for_scan = None;
        }
        self.selected_path = Some(spot.path);
        self.selected_spot = spot.selection;
        self.highlight_line = spot.highlight_line;
        self.open_unit = None;
        self.inspected = None;
        self.show_full_file = false;
    }

    fn navigate_to(&mut self, selection: Selection) {
        if let Some(current) = self.current_nav_spot() {
            let same = current.path == selection.path
                && current.selection.as_ref() == Some(&selection);
            if !same {
                self.history.push(current);
                self.forward.clear();
            }
        }
        self.selected_path = Some(selection.path.clone());
        self.highlight_line = Some(selection.line);
        self.selected_spot = Some(selection);
        self.open_unit = None;
        self.inspected = None;
        self.show_full_file = false;
    }

    /// Synchronize the lightweight display projections for the active scan, open unit,
    /// and inspected occurrence against `dataset`. Never loads unviewed files.
    pub fn sync(&mut self, dataset: DatasetView<'_>) {
        if self.cached_revision != Some(dataset.revision) {
            self.cached_revision = Some(dataset.revision);
            self.units_for_scan = None;
            self.open_unit = None;
            self.inspected = None;
            match scans_in_view(dataset.facts, dataset.reader) {
                Ok(scans) => {
                    self.scans = scans;
                    self.diagnostic = None;
                }
                Err(error) => {
                    self.scans.clear();
                    self.diagnostic = Some(format!("Code scan query failed: {error:#}"));
                }
            }
        }

        if self.scans.is_empty() {
            self.selected_repo = None;
            self.selected_scan = None;
            self.units.clear();
            self.open_unit = None;
            self.inspected = None;
            return;
        }

        // Keep selected_scan if still present; otherwise pick the best default
        // (preferring rustc-v1 coverage, then `main` ref, then newest observed).
        let active_scan_valid = self
            .selected_scan
            .is_some_and(|id| self.scans.iter().any(|s| s.summary.id == id));
        if !active_scan_valid {
            let chosen = pick_default_scan(&self.scans, self.selected_repo.as_deref());
            self.selected_scan = Some(chosen.summary.id);
            self.selected_repo = Some(chosen.summary.repo.clone());
        } else if let Some(scan_id) = self.selected_scan {
            if let Some(overview) = self.scans.iter().find(|s| s.summary.id == scan_id) {
                self.selected_repo = Some(overview.summary.repo.clone());
            }
        }

        let Some(scan_id) = self.selected_scan else {
            return;
        };
        let Some(scan_overview) = self.scans.iter().find(|s| s.summary.id == scan_id).cloned()
        else {
            return;
        };

        // Load unit path list for the active scan only.
        if self.units_for_scan != Some((dataset.revision, scan_id)) {
            match units_in_scan_view(dataset.facts, dataset.reader, scan_id) {
                Ok(units) => {
                    self.units = units;
                    self.units_for_scan = Some((dataset.revision, scan_id));
                }
                Err(error) => {
                    self.units.clear();
                    self.diagnostic = Some(format!("Code unit listing failed: {error:#}"));
                    return;
                }
            }
        }

        // Keep selected_path if present in this scan; else pick first `.rs` file or first unit.
        let path_valid = self
            .selected_path
            .as_deref()
            .is_some_and(|p| self.units.iter().any(|u| u.path == p));
        if !path_valid {
            let default_path = self
                .units
                .iter()
                .find(|u| u.path.ends_with(".rs"))
                .or_else(|| self.units.first())
                .map(|u| u.path.clone());
            self.selected_path = default_path;
            self.selected_spot = None;
            self.highlight_line = None;
            self.open_unit = None;
            self.inspected = None;
        }

        // Load source + tokens for ONLY the currently open unit.
        if let Some(path) = self.selected_path.as_deref() {
            let unit_fresh = self.open_unit.as_ref().is_some_and(|u| {
                u.revision == dataset.revision && u.scan == scan_id && u.path == path
            });
            if !unit_fresh {
                match unit_source_and_tokens(dataset.facts, dataset.reader, scan_id, path) {
                    Ok(Some((source, tokens))) => {
                        let compiler_count = tokens
                            .iter()
                            .filter(|t| t.kind == TokenKind::CompilerBound)
                            .count();
                        let syntactic_count = tokens
                            .iter()
                            .filter(|t| t.kind == TokenKind::SyntacticBound)
                            .count();
                        let decl_count = tokens
                            .iter()
                            .filter(|t| t.kind == TokenKind::Declaration)
                            .count();
                        if self.selected_spot.is_none()
                            && self.history.is_empty()
                            && self.forward.is_empty()
                        {
                            if let Some(first) = tokens
                                .iter()
                                .find(|t| t.kind == TokenKind::CompilerBound)
                            {
                                self.selected_spot = Some(Selection {
                                    path: path.to_owned(),
                                    line: first.line,
                                    column: first.start_col + 1,
                                });
                                self.highlight_line = Some(first.line);
                            }
                        }
                        self.open_unit = Some(OpenUnit {
                            revision: dataset.revision,
                            scan: scan_id,
                            path: path.to_owned(),
                            source,
                            tokens,
                            compiler_count,
                            syntactic_count,
                            decl_count,
                        });
                    }
                    Ok(None) => {
                        self.open_unit = None;
                    }
                    Err(error) => {
                        self.open_unit = None;
                        self.diagnostic = Some(format!("Read source {path} failed: {error:#}"));
                    }
                }
            }
        }

        // Evaluate definition + references for ONLY the currently selected occurrence.
        if let Some(selection) = self.selected_spot.as_ref() {
            let spot_fresh = self.inspected.as_ref().is_some_and(|i| {
                i.revision == dataset.revision
                    && i.scan == scan_id
                    && &i.selection == selection
            });
            if !spot_fresh {
                let notes = dataset.notes.to_vec();
                let def = definition_in_view(
                    dataset.facts,
                    dataset.reader,
                    scan_overview.summary.clone(),
                    selection,
                    notes.clone(),
                )
                .map_err(|e| format!("{e:#}"));
                let refs = if def
                    .as_ref()
                    .ok()
                    .and_then(|d| d.declaration())
                    .is_some()
                {
                    Some(
                        references_in_view(
                            dataset.facts,
                            dataset.reader,
                            scan_overview.summary,
                            selection,
                            notes,
                        )
                        .map_err(|e| format!("{e:#}")),
                    )
                } else {
                    None
                };
                self.inspected = Some(InspectedSpot {
                    revision: dataset.revision,
                    scan: scan_id,
                    selection: selection.clone(),
                    definition: def,
                    references: refs,
                });
            }
        } else {
            self.inspected = None;
        }
    }

    pub fn render(&mut self, ctx: &mut CardCtx<'_>, dataset: DatasetView<'_>) {
        self.sync(dataset);

        ctx.section("Code", |ctx| {
            let mut next_repo: Option<String> = None;
            let mut next_scan: Option<Id> = None;
            let mut next_path: Option<String> = None;
            let mut next_inspect: Option<Selection> = None;
            let mut jump_target: Option<Selection> = None;
            let mut do_back = false;
            let mut do_forward = false;
            let mut toggle_full_file = false;

            ctx.grid(|g| {
                if !dataset.notes.is_empty() {
                    g.full(|ctx| {
                        let ui = ctx.ui_mut();
                        for note in dataset.notes {
                            render_banner(ui, note, color_rustc_accent(ui));
                        }
                    });
                }

                if let Some(diagnostic) = &self.diagnostic {
                    g.full(|ctx| {
                        let ui = ctx.ui_mut();
                        render_banner(ui, diagnostic, ui.visuals().error_fg_color);
                    });
                }

                if self.scans.is_empty() {
                    g.full(|ctx| {
                        let ui = ctx.ui_mut();
                        ui.add_space(12.0);
                        ui.vertical_centered(|ui| {
                            ui.label(
                                egui::RichText::new("No catalogued code revisions in this workspace.")
                                    .monospace()
                                    .small()
                                    .strong()
                                    .color(color_muted(ui)),
                            );
                        });
                        ui.add_space(12.0);
                    });
                    return;
                }

                // ── 1. Navigation & Revision Picker ──────────────────────
                g.full(|ctx| {
                    let ui = ctx.ui_mut();
                    let repos: Vec<String> = self
                        .scans
                        .iter()
                        .map(|s| s.summary.repo.clone())
                        .collect::<BTreeSet<_>>()
                        .into_iter()
                        .collect();
                    let active_repo = self.selected_repo.as_deref().unwrap_or("");

                    egui::Frame::NONE
                        .fill(color_surface_alt(ui))
                        .stroke(egui::Stroke::new(1.0, color_frame(ui)))
                        .corner_radius(egui::CornerRadius::ZERO)
                        .inner_margin(egui::Margin::symmetric(10, 8))
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            ui.horizontal_wrapped(|ui| {
                                // Back / Forward Smalltalk history controls
                                if ui
                                    .add_enabled(
                                        !self.history.is_empty(),
                                        egui::Button::new(
                                            egui::RichText::new(format!(
                                                "\u{2190} Back ({})",
                                                self.history.len()
                                            ))
                                            .monospace()
                                            .small(),
                                        )
                                        .corner_radius(egui::CornerRadius::ZERO),
                                    )
                                    .clicked()
                                {
                                    do_back = true;
                                }
                                if ui
                                    .add_enabled(
                                        !self.forward.is_empty(),
                                        egui::Button::new(
                                            egui::RichText::new("\u{2192} Fwd")
                                                .monospace()
                                                .small(),
                                        )
                                        .corner_radius(egui::CornerRadius::ZERO),
                                    )
                                    .clicked()
                                {
                                    do_forward = true;
                                }

                                ui.separator();

                                // Repo selector
                                if repos.len() > 1 {
                                    ui.label(
                                        egui::RichText::new("REPO")
                                            .monospace()
                                            .small()
                                            .strong()
                                            .color(color_muted(ui)),
                                    );
                                    for repo in &repos {
                                        let active = repo == active_repo;
                                        if chip_button(ui, repo, active, color_active_chip(ui)) {
                                            next_repo = Some(repo.clone());
                                        }
                                    }
                                    ui.separator();
                                }

                                // Revision chips for the active repo
                                ui.label(
                                    egui::RichText::new(format!(
                                        "{} REVISIONS",
                                        active_repo.to_uppercase()
                                    ))
                                    .monospace()
                                    .small()
                                    .strong()
                                    .color(color_muted(ui)),
                                );
                                for scan in self
                                    .scans
                                    .iter()
                                    .filter(|s| s.summary.repo == active_repo)
                                {
                                    let active = self.selected_scan == Some(scan.summary.id);
                                    let badge = scan_badge(scan);
                                    let rev_label = format!(
                                        "{} [{}]",
                                        scan_short_label(scan),
                                        badge
                                    );
                                    let fill = if active && scan.rustc_covered {
                                        color_rustc_accent(ui)
                                    } else if active {
                                        color_active_chip(ui)
                                    } else {
                                        ui.visuals().window_fill
                                    };
                                    if chip_button(ui, &rev_label, active, fill) {
                                        next_scan = Some(scan.summary.id);
                                    }
                                }
                            });
                        });
                });

                // ── 2. Unit / File Selector ──────────────────────────────
                g.full(|ctx| {
                    let ui = ctx.ui_mut();
                    let needle = self.unit_filter.trim().to_lowercase();
                    let filtered: Vec<&UnitEntry> = if needle.is_empty() {
                        self.units.iter().collect()
                    } else {
                        self.units
                            .iter()
                            .filter(|u| u.path.to_lowercase().contains(&needle))
                            .collect()
                    };
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            egui::RichText::new(format!("FILES ({})", self.units.len()))
                                .monospace()
                                .small()
                                .strong()
                                .color(color_muted(ui)),
                        );
                        ui.add(
                            egui::TextEdit::singleline(&mut self.unit_filter)
                                .desired_width(170.0)
                                .hint_text("filter path...")
                                .font(egui::TextStyle::Monospace),
                        );
                        for unit in filtered.iter().take(MAX_VISIBLE_UNITS) {
                            let active = self.selected_path.as_deref() == Some(unit.path.as_str());
                            if chip_button(ui, &unit.path, active, color_active_chip(ui)) {
                                next_path = Some(unit.path.clone());
                            }
                        }
                        if filtered.len() > MAX_VISIBLE_UNITS {
                            ui.label(
                                egui::RichText::new(format!(
                                    "+{} more (filter to narrow)",
                                    filtered.len() - MAX_VISIBLE_UNITS
                                ))
                                .monospace()
                                .small()
                                .color(color_muted(ui)),
                            );
                        }
                    });
                });

                // ── 3. Clickable Monospace Source Card ───────────────────
                if let (Some(scan_overview), Some(open)) = (
                    self.selected_scan
                        .and_then(|id| self.scans.iter().find(|s| s.summary.id == id)),
                    self.open_unit.as_ref(),
                ) {
                    g.full(|ctx| {
                        let ui = ctx.ui_mut();
                        render_source_card(
                            ui,
                            scan_overview,
                            open,
                            self.selected_spot.as_ref(),
                            self.highlight_line,
                            self.show_full_file,
                            &mut next_inspect,
                            &mut toggle_full_file,
                        );
                    });
                }

                // ── 4. Definition & References Inspector Card ────────────
                g.full(|ctx| {
                    let ui = ctx.ui_mut();
                    render_inspector_card(
                        ui,
                        self.inspected.as_ref(),
                        &mut jump_target,
                    );
                });
            });

            // Apply UI actions after the immutable borrow ends.
            if do_back {
                self.go_back();
            } else if do_forward {
                self.go_forward();
            }
            if let Some(repo) = next_repo {
                self.selected_repo = Some(repo.clone());
                let chosen = pick_default_scan(&self.scans, Some(&repo));
                self.select_scan(chosen.summary.id);
            }
            if let Some(scan) = next_scan {
                self.select_scan(scan);
            }
            if let Some(path) = next_path {
                self.select_path(path);
            }
            if toggle_full_file {
                self.show_full_file = !self.show_full_file;
            }
            if let Some(selection) = next_inspect {
                self.inspect(selection);
            }
            if let Some(target) = jump_target {
                self.navigate_to(target);
            }
        });
    }
}

// ── Rendering helpers ───────────────────────────────────────────────────

fn pick_default_scan<'a>(scans: &'a [ScanOverview], repo: Option<&str>) -> &'a ScanOverview {
    let pool: Vec<&ScanOverview> = match repo {
        Some(r) => {
            let matching: Vec<_> = scans.iter().filter(|s| s.summary.repo == r).collect();
            if matching.is_empty() {
                scans.iter().collect()
            } else {
                matching
            }
        }
        None => scans.iter().collect(),
    };
    pool.iter()
        .copied()
        .find(|s| s.rustc_covered)
        .or_else(|| {
            pool.iter()
                .copied()
                .find(|s| s.summary.refs.iter().any(|r| r == "main"))
        })
        .unwrap_or(pool[0])
}

fn scan_badge(scan: &ScanOverview) -> &'static str {
    if scan.rustc_covered {
        "RUSTC-V1"
    } else if scan.v2_covered {
        "NAV-V2"
    } else if scan.v1_covered {
        "NAV-V1"
    } else {
        "SYNTAX"
    }
}

fn scan_short_label(scan: &ScanOverview) -> String {
    if !scan.summary.refs.is_empty() {
        scan.summary.refs.join(",")
    } else {
        scan.summary.commit.chars().take(8).collect()
    }
}

fn chip_button(ui: &mut egui::Ui, label: &str, active: bool, active_fill: egui::Color32) -> bool {
    let (fill, text_color) = if active {
        (active_fill, colorhash::text_color_on(active_fill))
    } else {
        (ui.visuals().window_fill, ui.visuals().text_color())
    };
    let response = ui.add(
        egui::Button::new(
            egui::RichText::new(label)
                .monospace()
                .small()
                .strong()
                .color(text_color),
        )
        .fill(fill)
        .stroke(egui::Stroke::new(1.0, color_frame(ui)))
        .corner_radius(egui::CornerRadius::ZERO),
    );
    response.clicked()
}

fn render_banner(ui: &mut egui::Ui, text: &str, accent: egui::Color32) {
    egui::Frame::NONE
        .fill(color_surface_alt(ui))
        .stroke(egui::Stroke::new(1.0, accent))
        .corner_radius(egui::CornerRadius::ZERO)
        .inner_margin(egui::Margin::symmetric(8, 4))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label(
                egui::RichText::new(text)
                    .monospace()
                    .small()
                    .color(accent),
            );
        });
}

#[allow(clippy::too_many_arguments)]
fn render_source_card(
    ui: &mut egui::Ui,
    scan: &ScanOverview,
    open: &OpenUnit,
    selected_spot: Option<&Selection>,
    highlight_line: Option<u64>,
    show_full_file: bool,
    next_inspect: &mut Option<Selection>,
    toggle_full_file: &mut bool,
) {
    let header_fill = if scan.rustc_covered {
        color_rustc_accent(ui)
    } else {
        color_active_chip(ui)
    };
    let header_text = colorhash::text_color_on(header_fill);

    egui::Frame::NONE
        .fill(ui.visuals().window_fill)
        .stroke(egui::Stroke::new(1.0, color_frame(ui)))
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

            // Header bar
            egui::Frame::NONE
                .fill(header_fill)
                .corner_radius(egui::CornerRadius::ZERO)
                .inner_margin(egui::Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            egui::RichText::new(format!(
                                "{} @ {}  \u{00b7}  {}",
                                scan.summary.repo,
                                scan_short_label(scan),
                                open.path
                            ))
                            .monospace()
                            .strong()
                            .color(header_text),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(
                                egui::RichText::new(format!(
                                    "[{}]  {} rustc \u{00b7} {} syn \u{00b7} {} decl",
                                    scan_badge(scan),
                                    open.compiler_count,
                                    open.syntactic_count,
                                    open.decl_count
                                ))
                                .monospace()
                                .small()
                                .color(header_text),
                            );
                        });
                    });
                });

            // Legend bar (shape + label + luminance, never color alone)
            egui::Frame::NONE
                .fill(color_surface_alt(ui))
                .corner_radius(egui::CornerRadius::ZERO)
                .inner_margin(egui::Margin::symmetric(10, 4))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            egui::RichText::new("RUSTC-V1")
                                .monospace()
                                .small()
                                .strong()
                                .underline()
                                .color(color_rustc_accent(ui)),
                        );
                        ui.label(
                            egui::RichText::new("compiler-checked")
                                .monospace()
                                .small()
                                .color(color_muted(ui)),
                        );
                        ui.separator();
                        ui.label(
                            egui::RichText::new("NAV")
                                .monospace()
                                .small()
                                .underline()
                                .color(color_syntactic_accent(ui)),
                        );
                        ui.label(
                            egui::RichText::new("syntactic")
                                .monospace()
                                .small()
                                .color(color_muted(ui)),
                        );
                        ui.separator();
                        ui.label(
                            egui::RichText::new("DECL")
                                .monospace()
                                .small()
                                .strong(),
                        );
                        ui.label(
                            egui::RichText::new("definition  \u{00b7}  click any token to inspect")
                                .monospace()
                                .small()
                                .color(color_muted(ui)),
                        );
                    });
                });

            // Source lines
            let lines: Vec<&str> = open.source.lines().collect();
            let total_lines = lines.len();
            let (start_idx, end_idx) = if !show_full_file && total_lines > WINDOW_THRESHOLD_LINES {
                let anchor = highlight_line
                    .map(|l| l.saturating_sub(1) as usize)
                    .unwrap_or(0)
                    .min(total_lines.saturating_sub(1));
                let lo = anchor.saturating_sub(WINDOW_RADIUS_LINES);
                let hi = (anchor + WINDOW_RADIUS_LINES).min(total_lines);
                (lo, hi)
            } else {
                (0, total_lines)
            };

            egui::Frame::NONE
                .corner_radius(egui::CornerRadius::ZERO)
                .inner_margin(egui::Margin::symmetric(8, 8))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 2.0;

                    if start_idx > 0 || end_idx < total_lines {
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new(format!(
                                    "Showing lines {}\u{2013}{} of {}",
                                    start_idx + 1,
                                    end_idx,
                                    total_lines
                                ))
                                .monospace()
                                .small()
                                .color(color_muted(ui)),
                            );
                            if ui
                                .small_button("Show full file")
                                .clicked()
                            {
                                *toggle_full_file = true;
                            }
                        });
                    } else if show_full_file && total_lines > WINDOW_THRESHOLD_LINES {
                        if ui.small_button("Focus around active line").clicked() {
                            *toggle_full_file = true;
                        }
                    }

                    for (idx, line_text) in lines.iter().enumerate().take(end_idx).skip(start_idx) {
                        let line_no = (idx + 1) as u64;
                        let is_highlighted = highlight_line == Some(line_no);
                        let line_tokens: Vec<&UnitToken> = open
                            .tokens
                            .iter()
                            .filter(|t| t.line == line_no)
                            .collect();

                        let row_fill = if is_highlighted {
                            color_line_highlight(ui)
                        } else {
                            egui::Color32::TRANSPARENT
                        };

                        egui::Frame::NONE
                            .fill(row_fill)
                            .corner_radius(egui::CornerRadius::ZERO)
                            .inner_margin(egui::Margin::symmetric(2, 1))
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 0.0;
                                    let marker = if is_highlighted { "\u{258c}" } else { " " };
                                    ui.label(
                                        egui::RichText::new(marker)
                                            .monospace()
                                            .color(color_rustc_accent(ui)),
                                    );
                                    ui.label(
                                        egui::RichText::new(format!("{line_no:>4}  "))
                                            .monospace()
                                            .color(color_muted(ui)),
                                    );
                                    render_clickable_line(
                                        ui,
                                        &open.path,
                                        line_no,
                                        line_text,
                                        &line_tokens,
                                        selected_spot,
                                        next_inspect,
                                    );
                                });
                            });
                    }
                });
        });
}

fn render_clickable_line(
    ui: &mut egui::Ui,
    path: &str,
    line_no: u64,
    line_text: &str,
    tokens: &[&UnitToken],
    selected_spot: Option<&Selection>,
    next_inspect: &mut Option<Selection>,
) {
    let chars: Vec<char> = line_text.chars().collect();
    let len = chars.len();
    let mut cursor = 0usize;

    for token in tokens {
        let start = (token.start_col as usize).min(len);
        let end = (token.end_col as usize).min(len);
        if end <= start || start < cursor {
            continue;
        }
        if start > cursor {
            let prefix: String = chars[cursor..start].iter().collect();
            ui.label(egui::RichText::new(prefix).monospace());
        }
        let slice: String = chars[start..end].iter().collect();
        let col_1 = token.start_col + 1;
        let is_selected = selected_spot.is_some_and(|s| {
            s.path == path && s.line == line_no && s.column >= col_1 && s.column < token.end_col + 1
        });

        let mut rich = egui::RichText::new(slice).monospace();
        if is_selected {
            let bg = color_active_chip(ui);
            rich = rich
                .strong()
                .background_color(bg)
                .color(colorhash::text_color_on(bg));
        } else {
            match token.kind {
                TokenKind::CompilerBound => {
                    rich = rich.strong().underline().color(color_rustc_accent(ui));
                }
                TokenKind::SyntacticBound => {
                    rich = rich.underline().color(color_syntactic_accent(ui));
                }
                TokenKind::Declaration => {
                    rich = rich.strong();
                }
                TokenKind::Unresolved => {
                    rich = rich.color(color_muted(ui));
                }
            }
        }

        let kind_label = match token.kind {
            TokenKind::CompilerBound => "compiler-checked (rustc-v1)",
            TokenKind::SyntacticBound => "syntactic (rust-nav)",
            TokenKind::Declaration => "declaration",
            TokenKind::Unresolved => "unresolved occurrence",
        };
        let response = ui
            .add(egui::Label::new(rich).sense(egui::Sense::click()))
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(format!(
                "{} ({}) \u{00b7} {} \u{2014} click to inspect",
                token.spelling, token.role, kind_label
            ));
        if response.clicked() {
            *next_inspect = Some(Selection {
                path: path.to_owned(),
                line: line_no,
                column: col_1,
            });
        }
        cursor = end;
    }

    if cursor < len {
        let suffix: String = chars[cursor..].iter().collect();
        ui.label(egui::RichText::new(suffix).monospace());
    }
}

fn render_inspector_card(
    ui: &mut egui::Ui,
    inspected: Option<&InspectedSpot>,
    jump_target: &mut Option<Selection>,
) {
    egui::Frame::NONE
        .fill(ui.visuals().window_fill)
        .stroke(egui::Stroke::new(1.0, color_frame(ui)))
        .shadow(egui::epaint::Shadow {
            offset: [2, 2],
            blur: 0,
            spread: 0,
            color: egui::Color32::from_black_alpha(48),
        })
        .corner_radius(egui::CornerRadius::ZERO)
        .inner_margin(egui::Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 6.0;

            let Some(inspected) = inspected else {
                ui.label(
                    egui::RichText::new(
                        "INSPECTOR \u{00b7} Click any highlighted token in the source above to resolve its definition and callers in this revision.",
                    )
                    .monospace()
                    .small()
                    .color(color_muted(ui)),
                );
                return;
            };

            match &inspected.definition {
                Err(error) => {
                    ui.label(
                        egui::RichText::new(format!(
                            "INSPECTOR \u{00b7} {}:{}:{}",
                            inspected.selection.path,
                            inspected.selection.line,
                            inspected.selection.column
                        ))
                        .monospace()
                        .small()
                        .strong(),
                    );
                    render_banner(ui, error, ui.visuals().error_fg_color);
                }
                Ok(def) => {
                    let (badge_text, badge_color) = resolution_badge(ui, def);
                    ui.horizontal_wrapped(|ui| {
                        let spot_label = if let Some(spot) = &def.spot {
                            format!(
                                "{}  `{}` ({})",
                                spot.site.label(),
                                spot.spelling,
                                spot.role
                            )
                        } else {
                            format!(
                                "{}:{}:{}",
                                def.selection.path, def.selection.line, def.selection.column
                            )
                        };
                        ui.label(egui::RichText::new(spot_label).monospace().strong());
                        egui::Frame::NONE
                            .fill(badge_color)
                            .corner_radius(egui::CornerRadius::ZERO)
                            .inner_margin(egui::Margin::symmetric(6, 2))
                            .show(ui, |ui| {
                                ui.label(
                                    egui::RichText::new(badge_text)
                                        .monospace()
                                        .small()
                                        .strong()
                                        .color(colorhash::text_color_on(badge_color)),
                                );
                            });
                    });

                    if def.answers.is_empty() {
                        ui.label(
                            egui::RichText::new("No stored binding at this position in this revision.")
                                .monospace()
                                .small()
                                .color(color_muted(ui)),
                        );
                    } else {
                        for answer in &def.answers {
                            render_answer_row(ui, answer, jump_target);
                        }
                    }

                    if let Some(cat) = &def.catalogued {
                        ui.label(
                            egui::RichText::new(format!(
                                "Catalogued {} item {} (lines {}\u{2013}{})",
                                cat.kind.as_deref().unwrap_or("declaration"),
                                short_id(cat.item),
                                cat.line,
                                cat.end_line
                            ))
                            .monospace()
                            .small()
                            .color(color_muted(ui)),
                        );
                    }

                    // References / callers section
                    if let Some(refs_res) = &inspected.references {
                        ui.separator();
                        match refs_res {
                            Err(error) => {
                                render_banner(ui, error, ui.visuals().error_fg_color);
                            }
                            Ok(refs) => {
                                ui.label(
                                    egui::RichText::new(format!(
                                        "REFERENCES IN THIS REVISION ({})  \u{00b7}  {} elsewhere  \u{00b7}  {} unbound",
                                        refs.references.len(),
                                        refs.elsewhere.len(),
                                        refs.unbound.iter().map(|(_, s)| s.len()).sum::<usize>()
                                    ))
                                    .monospace()
                                    .small()
                                    .strong()
                                    .color(color_muted(ui)),
                                );
                                for reference in &refs.references {
                                    ui.horizontal_wrapped(|ui| {
                                        let loc = reference.spot.site.label();
                                        let label = match &reference.within {
                                            Some(within) => format!(
                                                "{loc}  in {within}  ({})",
                                                reference.spot.role
                                            ),
                                            None => format!("{loc}  ({})", reference.spot.role),
                                        };
                                        if ui
                                            .add(
                                                egui::Button::new(
                                                    egui::RichText::new(label)
                                                        .monospace()
                                                        .small(),
                                                )
                                                .corner_radius(egui::CornerRadius::ZERO),
                                            )
                                            .clicked()
                                        {
                                            *jump_target = Some(Selection {
                                                path: reference.spot.site.path.clone(),
                                                line: reference.spot.site.start.line,
                                                column: reference.spot.site.start.column,
                                            });
                                        }
                                    });
                                }
                            }
                        }
                    }

                    let evidence = if def.rustc_covered {
                        EVIDENCE_RUSTC
                    } else if def.v2_covered {
                        EVIDENCE_V2
                    } else {
                        EVIDENCE
                    };
                    ui.label(
                        egui::RichText::new(format!("Evidence: {evidence}"))
                            .monospace()
                            .small()
                            .color(color_muted(ui)),
                    );
                }
            }
        });
}

fn resolution_badge(ui: &egui::Ui, def: &Definition) -> (String, egui::Color32) {
    if def.answers.is_empty() {
        return ("NO BINDING".to_owned(), color_muted(ui));
    }
    if def.answers.len() > 1 && def.declaration().is_none() {
        return (
            format!("CONFLICTING ({})", def.answers.len()),
            ui.visuals().error_fg_color,
        );
    }
    match &def.answers[0] {
        Answer {
            bound: Bound::Declaration(_) | Bound::External(_),
            resolver: Some(r),
            ..
        } if *r == RESOLVER_RUSTC_V1 => (
            "COMPILER-CHECKED \u{00b7} rustc-v1".to_owned(),
            color_rustc_accent(ui),
        ),
        Answer {
            bound: Bound::Declaration(_),
            resolver: Some(r),
            ..
        } if *r == RESOLVER_RUST_NAV_V2 => (
            "SYNTACTIC \u{00b7} rust-nav-v2".to_owned(),
            color_syntactic_accent(ui),
        ),
        Answer {
            bound: Bound::Declaration(_) | Bound::External(_),
            ..
        } => (
            "SYNTACTIC \u{00b7} rust-nav-v1".to_owned(),
            color_syntactic_accent(ui),
        ),
        Answer {
            bound: Bound::Unresolved(reason),
            ..
        } => (format!("UNRESOLVED ({reason})"), color_muted(ui)),
    }
}

fn render_answer_row(
    ui: &mut egui::Ui,
    answer: &Answer,
    jump_target: &mut Option<Selection>,
) {
    match &answer.bound {
        Bound::Declaration(decl) => {
            ui.horizontal_wrapped(|ui| {
                let name = decl.name.as_deref().unwrap_or("<anonymous>");
                ui.label(
                    egui::RichText::new(format!(
                        "\u{2192} {} {}  at  {}",
                        decl.kind,
                        name,
                        decl.site.label()
                    ))
                    .monospace()
                    .strong(),
                );
                let fill = if answer.resolver == Some(RESOLVER_RUSTC_V1) {
                    color_rustc_accent(ui)
                } else {
                    color_syntactic_accent(ui)
                };
                if chip_button(ui, "Jump to definition \u{2192}", true, fill) {
                    *jump_target = Some(Selection {
                        path: decl.site.path.clone(),
                        line: decl.site.start.line,
                        column: decl.site.start.column,
                    });
                }
            });
        }
        Bound::External(ext) => {
            ui.label(
                egui::RichText::new(format!(
                    "\u{2192} external {} {}  (crate {})",
                    ext.kind, ext.qualified, ext.crate_name
                ))
                .monospace()
                .strong(),
            );
        }
        Bound::Unresolved(reason) => {
            ui.label(
                egui::RichText::new(format!("Unresolved: {reason}"))
                    .monospace()
                    .small()
                    .color(color_muted(ui)),
            );
        }
    }
}

fn short_id(id: Id) -> String {
    format!("{id:x}").chars().take(8).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::code::navigate::store::{CompilerResolution, CompilerSite, CompilerTarget};
    use crate::code::operations::{Code, IngestOptions};
    use crate::code::{self, bytes_handle, scan_core, text_handle, unit_core};
    use crate::storage::Storage;
    use crate::widgets::{SourceKey, StorageState};
    use tempfile::TempDir;

    fn run_git(dir: &std::path::Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .args(args)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn init_repo() -> (TempDir, std::path::PathBuf, String, String, String, Vec<u8>, Vec<u8>) {
        let dir = TempDir::new().unwrap();
        let repo = dir.path().join("demo");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        run_git(&repo, &["init", "-b", "main"]);
        run_git(&repo, &["config", "user.name", "Test"]);
        run_git(&repo, &["config", "user.email", "test@example.com"]);

        let lib_rs = "pub mod provider;\npub mod caller;\n";
        let caller_rs = "use crate::provider::{Boxed, Carrier};\n\npub fn invoke(b: Boxed) -> u32 {\n    let x = b.take();\n    x.play()\n}\n";
        let prov_r1 = "pub struct Alpha;\nimpl Alpha {\n    pub fn play(&self) -> u32 { 1 }\n}\npub struct Beta;\nimpl Beta {\n    pub fn play(&self) -> u32 { 2 }\n}\npub struct Boxed;\npub trait Carrier {\n    type Output<K>;\n    fn take(&self) -> Self::Output<u8>;\n}\nimpl Carrier for Boxed {\n    type Output<K> = Alpha;\n    fn take(&self) -> Self::Output<u8> { Alpha }\n}\n";
        std::fs::write(repo.join("src/lib.rs"), lib_rs).unwrap();
        std::fs::write(repo.join("src/caller.rs"), caller_rs).unwrap();
        std::fs::write(repo.join("src/provider.rs"), prov_r1).unwrap();
        run_git(&repo, &["add", "."]);
        run_git(&repo, &["commit", "-m", "R1"]);
        let r1 = run_git(&repo, &["rev-parse", "HEAD"]);

        let prov_r2 = prov_r1.replace(
            "type Output<K> = Alpha;\n    fn take(&self) -> Self::Output<u8> { Alpha }",
            "type Output<K> = Beta;\n    fn take(&self) -> Self::Output<u8> { Beta }",
        );
        std::fs::write(repo.join("src/provider.rs"), &prov_r2).unwrap();
        run_git(&repo, &["add", "."]);
        run_git(&repo, &["commit", "-m", "R2"]);
        let r2 = run_git(&repo, &["rev-parse", "HEAD"]);

        let prov_r3 = format!("// uncovered\n{prov_r2}");
        std::fs::write(repo.join("src/provider.rs"), prov_r3).unwrap();
        run_git(&repo, &["add", "."]);
        run_git(&repo, &["commit", "-m", "R3"]);
        let r3 = run_git(&repo, &["rev-parse", "HEAD"]);

        (dir, repo, r1, r2, r3, prov_r1.as_bytes().to_vec(), prov_r2.as_bytes().to_vec())
    }

    fn unit_id(path: &str, bytes: &[u8]) -> Id {
        unit_core(text_handle("demo"), text_handle(path), bytes_handle(bytes))
            .root()
            .unwrap()
    }

    fn scan_id(commit: &str) -> Id {
        scan_core(text_handle("demo"), text_handle(commit))
            .root()
            .unwrap()
    }

    fn ingest_three_revisions() -> (TempDir, Storage, Id, Id, Id) {
        let (dir, repo, r1, r2, r3, prov1_bytes, prov2_bytes) = init_repo();
        let pile = dir.path().join("code.pile");
        let key = dir.path().join("code.key");
        std::fs::File::create(&pile).unwrap();
        crate::test_support::initialize_open_collection_fixture(&pile, Some(&key));
        let storage = Storage::new(pile, Some(key));
        let code = Code::with_storage(storage.clone());

        let caller_bytes = std::fs::read(repo.join("src/caller.rs")).unwrap();
        let caller_u = unit_id("src/caller.rs", &caller_bytes);
        let prov1_u = unit_id("src/provider.rs", &prov1_bytes);
        let prov2_u = unit_id("src/provider.rs", &prov2_bytes);

        let play_site = CompilerSite {
            unit: caller_u,
            range: (5, 6, 5, 10),
            role: "method".into(),
            spelling: "play".into(),
        };

        code.ingest(
            &[repo.clone()],
            &IngestOptions {
                commit: Some(r1.clone()),
                refs: vec!["r1".into()],
                ..Default::default()
            },
        )
        .unwrap();
        let scan1 = scan_id(&r1);
        code.record_compiler_bindings(
            scan1,
            &[CompilerResolution {
                site: play_site.clone(),
                target: CompilerTarget {
                    unit: prov1_u,
                    range: (3, 11, 3, 15),
                    kind: "method".into(),
                    name: "play".into(),
                    qualified: Some("provider::Alpha::play".into()),
                },
            }],
        )
        .unwrap();

        code.ingest(
            &[repo.clone()],
            &IngestOptions {
                commit: Some(r2.clone()),
                refs: vec!["r2".into()],
                ..Default::default()
            },
        )
        .unwrap();
        let scan2 = scan_id(&r2);
        code.record_compiler_bindings(
            scan2,
            &[CompilerResolution {
                site: play_site,
                target: CompilerTarget {
                    unit: prov2_u,
                    range: (7, 11, 7, 15),
                    kind: "method".into(),
                    name: "play".into(),
                    qualified: Some("provider::Beta::play".into()),
                },
            }],
        )
        .unwrap();

        code.ingest(
            &[repo.clone()],
            &IngestOptions {
                commit: Some(r3.clone()),
                refs: vec!["r3".into()],
                ..Default::default()
            },
        )
        .unwrap();
        let scan3 = scan_id(&r3);

        // Keep compiler import helper referenced cleanly.
        let _ = code::text_handle("demo");

        (dir, storage, scan1, scan2, scan3)
    }

    #[test]
    fn compiler_backed_navigation_switches_live_across_revisions_and_jumps() {
        let (_dir, storage, scan1, scan2, scan3) = ingest_three_revisions();
        let mut state = StorageState::with_storage(storage, [SourceKey::Code]);
        let view = state.context().dataset(SourceKey::Code).unwrap();

        let mut viewer = CodeViewer::new();
        viewer.select_scan(scan1);
        viewer.inspect(Selection {
            path: "src/caller.rs".into(),
            line: 5,
            column: 7,
        });
        viewer.sync(view);

        // R1 resolves to provider::Alpha::play at src/provider.rs:3:12-3:16.
        let def1 = viewer.active_definition().unwrap();
        assert!(def1.rustc_covered);
        let decl1 = def1.declaration().expect("R1 resolved");
        assert_eq!(decl1.name.as_deref(), Some("provider::Alpha::play"));
        assert_eq!(decl1.site.path, "src/provider.rs");
        assert_eq!(decl1.site.start.line, 3);
        let refs1 = viewer.active_references().unwrap();
        assert!(
            refs1
                .references
                .iter()
                .any(|r| r.spot.site.path == "src/caller.rs" && r.spot.site.start.line == 5),
            "R1 references should include src/caller.rs:5"
        );

        // Jump to definition moves to src/provider.rs:3 and Back returns to src/caller.rs:5.
        assert!(viewer.jump_to_definition(view));
        assert_eq!(viewer.selected_path(), Some("src/provider.rs"));
        assert_eq!(viewer.highlight_line, Some(3));
        assert!(viewer.go_back());
        viewer.sync(view);
        assert_eq!(viewer.selected_path(), Some("src/caller.rs"));
        assert_eq!(
            viewer
                .active_definition()
                .unwrap()
                .declaration()
                .unwrap()
                .name
                .as_deref(),
            Some("provider::Alpha::play")
        );

        // Switching to R2 while keeping cursor on src/caller.rs:5:7 flips live to Beta::play!
        viewer.select_scan(scan2);
        viewer.sync(view);
        let decl2 = viewer
            .active_definition()
            .unwrap()
            .declaration()
            .expect("R2 resolved");
        assert_eq!(decl2.name.as_deref(), Some("provider::Beta::play"));
        assert_eq!(decl2.site.start.line, 7);

        // Switching to uncovered R3 flips honestly to UNRESOLVED (method) with zero leakage!
        viewer.select_scan(scan3);
        viewer.sync(view);
        let def3 = viewer.active_definition().unwrap();
        assert!(!def3.rustc_covered);
        assert!(def3.declaration().is_none());
        assert!(
            def3.answers
                .iter()
                .any(|a| matches!(&a.bound, Bound::Unresolved(r) if r == "method")),
            "expected Unresolved(method) on uncovered R3, got {:?}",
            def3.answers
        );
    }

    #[test]
    fn conflicting_compiler_bindings_render_both_answers_honestly() {
        let (dir, repo, r1, _r2, _r3, prov_bytes, _prov2_bytes) = init_repo();
        let pile = dir.path().join("conflict.pile");
        let key = dir.path().join("conflict.key");
        std::fs::File::create(&pile).unwrap();
        crate::test_support::initialize_open_collection_fixture(&pile, Some(&key));
        let storage = Storage::new(pile, Some(key));
        let code = Code::with_storage(storage.clone());

        code.ingest(
            &[repo.clone()],
            &IngestOptions {
                commit: Some(r1.clone()),
                refs: vec!["r1".into()],
                ..Default::default()
            },
        )
        .unwrap();
        let scan = scan_id(&r1);
        let caller_bytes = std::fs::read(repo.join("src/caller.rs")).unwrap();

        let caller_u = unit_id("src/caller.rs", &caller_bytes);
        let prov_u = unit_id("src/provider.rs", &prov_bytes);
        let play_site = CompilerSite {
            unit: caller_u,
            range: (5, 6, 5, 10),
            role: "method".into(),
            spelling: "play".into(),
        };

        code.record_compiler_bindings(
            scan,
            &[
                CompilerResolution {
                    site: play_site.clone(),
                    target: CompilerTarget {
                        unit: prov_u,
                        range: (3, 11, 3, 15),
                        kind: "method".into(),
                        name: "play".into(),
                        qualified: Some("provider::Alpha::play".into()),
                    },
                },
                CompilerResolution {
                    site: play_site,
                    target: CompilerTarget {
                        unit: prov_u,
                        range: (7, 11, 7, 15),
                        kind: "method".into(),
                        name: "play".into(),
                        qualified: Some("provider::Beta::play".into()),
                    },
                },
            ],
        )
        .unwrap();

        let mut state = StorageState::with_storage(storage, [SourceKey::Code]);
        let view = state.context().dataset(SourceKey::Code).unwrap();
        let mut viewer = CodeViewer::new();
        viewer.select_scan(scan);
        viewer.inspect(Selection {
            path: "src/caller.rs".into(),
            line: 5,
            column: 7,
        });
        viewer.sync(view);

        let def = viewer.active_definition().unwrap();
        assert!(def.declaration().is_none(), "conflict must not pick a winner");
        assert_eq!(def.answers.len(), 2, "both conflicting answers must stay visible");
        assert!(!viewer.jump_to_definition(view), "must not jump on conflicting answers");
    }

    #[test]
    fn empty_code_collection_syncs_and_renders_cleanly() {
        let dir = TempDir::new().unwrap();
        let pile = dir.path().join("empty.pile");
        let key = dir.path().join("empty.key");
        std::fs::File::create(&pile).unwrap();
        crate::test_support::initialize_open_collection_fixture(&pile, Some(&key));
        let storage = Storage::new(pile, Some(key));
        let mut state = StorageState::with_storage(storage, [SourceKey::Code]);
        let view = state.context().dataset(SourceKey::Code).unwrap();

        let mut viewer = CodeViewer::new();
        viewer.sync(view);
        assert!(viewer.selected_scan().is_none());
        assert!(viewer.selected_path().is_none());
        assert!(viewer.diagnostic.is_none());
    }
}
