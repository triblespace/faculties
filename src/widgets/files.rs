//! Read-only GORBIE-embeddable viewer for the `files` faculty.
//!
//! The files branch can hold tens of thousands of intrinsic file records
//! backed by content-addressed blobs — far too many to render as cards. This widget
//! instead focuses on **imports** (`KIND_IMPORT` entities), which
//! are the meaningful "I brought a file/directory in at this time"
//! moments. Each import knows its source filesystem path, when it
//! was imported, and which root file/directory entity it produced.
//!
//! Card layout:
//! - A filter field over the whole import history: a row matches when its
//!   source path, one of its tags, its import id or its root id contains
//!   the typed text (case-insensitive). × clears it.
//! - Counts (all imports, or matches of all) + most-recent import age,
//!   and NEWER / OLDER paging, [`PAGE_SIZE`] cards at a time.
//! - Per-import card: hashed accent header with the import's
//!   short timestamp, plus a "RE-IMPORT" badge when the same
//!   source path has been imported more than once anywhere in the
//!   history (not only on this page or among the matches); body shows
//!   the source path, any attached tags as chips, and the import id +
//!   root-entity id at the bottom.
//!
//! The card reads nothing while its section is collapsed. Open, it keeps
//! only the rows of the page it shows: every change of dataset revision,
//! filter or page re-reads the history from the facts instead of holding
//! a catalogue of it.
//!
//! A directory import unfolds in place. Only expanded folders read a
//! page of child names. File bodies belong to the separate OPEN action.
//!
//! ```ignore
//! let mut panel = FilesViewer::default();
//! panel.render(ctx, files_ws);
//! ```

use std::collections::{BTreeMap, BTreeSet, HashMap};

use chrono::{DateTime, Datelike, NaiveDate, TimeZone, Timelike, Utc};
use hifitime::Epoch;

use GORBIE::prelude::CardCtx;
use GORBIE::themes::{blend, colorhash};

use triblespace::core::blob::Blob;
use triblespace::core::id::Id;
use triblespace::core::metadata;
use triblespace::core::repo::BlobStoreGet;
use triblespace::prelude::blobencodings::{RawBytes, UTF8String};
use triblespace::prelude::inlineencodings::{Handle, NsTAIInterval};
use triblespace::prelude::*;

use crate::files::{ContentHandle, NameHandle};
use crate::schemas::files::{file, KIND_DIRECTORY, KIND_FILE, KIND_IMPORT};
use crate::widgets::storage::{DatasetRevision, DatasetView};

/// Import cards per page. Older imports are reached by paging or by the
/// filter, never dropped.
const PAGE_SIZE: usize = 20;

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

fn import_color(id: Id) -> egui::Color32 {
    colorhash::ral_categorical(id.as_ref())
}

// ── Row struct ───────────────────────────────────────────────────────

#[derive(Clone, Debug)]
struct ImportRow {
    id: Id,
    imported_at: DateTime<Utc>,
    source_path: String,
    root: Id,
    directory: bool,
    tags: Vec<String>,
    /// True when another import already exists for the same
    /// `source_path` — likely a re-ingest of the same artefact.
    /// Surfaced as a "RE-IMPORT" badge so the user can tell at a
    /// glance when a card is a refresh of an existing thing.
    is_reimport: bool,
}

impl ImportRow {
    fn occurrence(&self) -> egui::Id {
        egui::Id::new((self.id, self.imported_at, &self.source_path, self.root))
    }
}

/// A source path as the facts name it. Equal paths have equal handles, so
/// counting handles counts paths without reading them twice.
type PathHandle = Inline<Handle<UTF8String>>;

/// One readable combination of an import's time, source path and root.
/// Scratch within one refresh, never kept past it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Reading {
    imported_at: DateTime<Utc>,
    id: Id,
    source_path: PathHandle,
    root: Id,
}

impl Reading {
    /// Newest first. Time orders independent import observations for
    /// presentation only. Equal times fall back to the import id, then the
    /// path and root, so a tie pages the same way on every refresh and is
    /// never shown twice or skipped at a page boundary.
    fn newest_first(&self, other: &Self) -> std::cmp::Ordering {
        other
            .imported_at
            .cmp(&self.imported_at)
            .then(other.id.cmp(&self.id))
            .then(self.source_path.raw.cmp(&other.source_path.raw))
            .then(self.root.cmp(&other.root))
    }
}

/// What the rendered page was computed from.
#[derive(Clone, Debug, PartialEq, Eq)]
struct LiveKey {
    revision: DatasetRevision,
    /// Trimmed and lower-cased, as matched.
    filter: String,
    /// The page actually shown, after clamping.
    page: usize,
}

/// The one page being shown, and the counts that place it in the history.
struct FilesLive {
    key: LiveKey,
    rows: Vec<ImportRow>,
    /// Just the page painted for each visible, expanded folder in this revision.
    visible: HashMap<egui::Id, FolderPage>,
    /// Readable import rows in the whole history.
    total: usize,
    /// Rows left out because their source path's text is not here.
    unreadable_paths: usize,
    /// Distinct tags this read met whose text is not here: every import's
    /// tags when filtering, the page's otherwise. Such a tag can neither
    /// match nor show.
    unreadable_tags: usize,
    /// Rows matching the filter; `total` when there is none.
    matched: usize,
    pages: usize,
    /// Position of `rows[0]` among the matches.
    first: usize,
    /// The newest import of the whole history, filter or not.
    newest: Option<DateTime<Utc>>,
}

#[cfg(test)]
thread_local! {
    /// How often this thread rebuilt a page, so a test can see that a
    /// collapsed or unchanged card reads nothing.
    static REFRESHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

// ── Live snapshot ────────────────────────────────────────────────────

fn normalized_filter(filter: &str) -> String {
    filter.trim().to_lowercase()
}

/// The readable tags of one import, for a card on the shown page.
fn tags_of(dataset: DatasetView<'_>, id: Id, unreadable: &mut BTreeSet<[u8; 32]>) -> Vec<String> {
    find!(
        value: Inline<Handle<UTF8String>>,
        pattern!(dataset.facts, [{ id @ file::tag: ?value }])
    )
    .filter_map(|value| {
        let tag: Result<anybytes::View<str>, _> = dataset.reader.get(value);
        match tag {
            Ok(tag) => Some(tag.to_string()),
            Err(_) => {
                unreadable.insert(value.raw);
                None
            }
        }
    })
    .collect::<BTreeSet<_>>()
    .into_iter()
    .collect()
}

impl FilesLive {
    /// Read the whole history for one page. `filter` is already normalized;
    /// `page` is clamped to the pages the matches fill.
    fn refresh(dataset: DatasetView<'_>, filter: &str, page: usize) -> Self {
        #[cfg(test)]
        REFRESHES.with(|count| count.set(count.get() + 1));

        // Every readable (time, path, root) combination of an import is a
        // row, as before; a value a typed read cannot decode is skipped.
        let mut readings = find!(
            (
                id: Id,
                imported_at: Inline<NsTAIInterval>,
                source_path: PathHandle,
                root: Id
            ),
            pattern!(dataset.facts, [{
                ?id @ metadata::tag: &KIND_IMPORT,
                file::imported_at: ?imported_at,
                file::source_path: ?source_path,
                file::root: ?root,
            }])
        )
        .filter_map(|(id, imported_at, source_path, root)| {
            let interval: Result<(Epoch, Epoch), _> = imported_at.try_from_inline();
            let imported_at = epoch_to_chrono(interval.ok()?.0).ok()?;
            Some(Reading {
                imported_at,
                id,
                source_path,
                root,
            })
        })
        .collect::<Vec<_>>();
        readings.sort_by(Reading::newest_first);
        readings.dedup();

        // Per distinct path: whether its text is here, how many rows name it
        // and whether it matches. The text itself is not kept.
        let mut paths = BTreeMap::<[u8; 32], Option<(usize, bool)>>::new();
        for reading in &readings {
            paths.entry(reading.source_path.raw).or_insert_with(|| {
                let path: anybytes::View<str> = dataset.reader.get(reading.source_path).ok()?;
                Some((0, filter.is_empty() || path.to_lowercase().contains(filter)))
            });
        }
        let before = readings.len();
        readings.retain(|reading| matches!(paths.get(&reading.source_path.raw), Some(Some(_))));
        let unreadable_paths = before - readings.len();
        for reading in &readings {
            if let Some(Some((count, _))) = paths.get_mut(&reading.source_path.raw) {
                *count += 1;
            }
        }
        let total = readings.len();
        let newest = readings.first().map(|reading| reading.imported_at);

        // Imports with a matching tag: one join over every import's tags,
        // reading each distinct tag's text once.
        let mut unreadable_tags = BTreeSet::<[u8; 32]>::new();
        let tagged = if filter.is_empty() {
            BTreeSet::new()
        } else {
            let mut tag_matches = BTreeMap::<[u8; 32], bool>::new();
            find!(
                (id: Id, tag: Inline<Handle<UTF8String>>),
                pattern!(dataset.facts, [{
                    ?id @ metadata::tag: &KIND_IMPORT,
                    file::tag: ?tag,
                }])
            )
            .filter(|(_, tag)| {
                *tag_matches.entry(tag.raw).or_insert_with(|| {
                    let text: Result<anybytes::View<str>, _> = dataset.reader.get(*tag);
                    match text {
                        Ok(text) => text.to_lowercase().contains(filter),
                        Err(_) => {
                            unreadable_tags.insert(tag.raw);
                            false
                        }
                    }
                })
            })
            .map(|(id, _)| id)
            .collect::<BTreeSet<_>>()
        };

        let matching = if filter.is_empty() {
            readings.iter().collect::<Vec<_>>()
        } else {
            readings
                .iter()
                .filter(|reading| {
                    matches!(paths.get(&reading.source_path.raw), Some(Some((_, true))))
                        || tagged.contains(&reading.id)
                        || id_hex(reading.id).contains(filter)
                        || id_hex(reading.root).contains(filter)
                })
                .collect()
        };
        let matched = matching.len();
        let pages = matched.div_ceil(PAGE_SIZE).max(1);
        let page = page.min(pages - 1);
        let first = page * PAGE_SIZE;

        // Re-import is a set property of the whole history: no traversal
        // order establishes which import was "first", and neither a page nor
        // a filter changes how often a path was imported.
        let rows = matching[first..(first + PAGE_SIZE).min(matched)]
            .iter()
            .filter_map(|reading| {
                let path: anybytes::View<str> = dataset.reader.get(reading.source_path).ok()?;
                Some(ImportRow {
                    id: reading.id,
                    imported_at: reading.imported_at,
                    source_path: path.to_string(),
                    root: reading.root,
                    directory: is_directory(dataset, reading.root),
                    tags: tags_of(dataset, reading.id, &mut unreadable_tags),
                    is_reimport: matches!(
                        paths.get(&reading.source_path.raw),
                        Some(Some((count, _))) if *count > 1
                    ),
                })
            })
            .collect();

        FilesLive {
            key: LiveKey {
                revision: dataset.revision,
                filter: filter.to_owned(),
                page,
            },
            rows,
            visible: HashMap::new(),
            total,
            unreadable_paths,
            unreadable_tags: unreadable_tags.len(),
            matched,
            pages,
            first,
            newest,
        }
    }
}

fn epoch_to_chrono(e: Epoch) -> anyhow::Result<DateTime<Utc>> {
    let secs = e.to_unix_seconds();
    if !secs.is_finite() {
        anyhow::bail!("Files timestamp is not finite");
    }
    let whole = secs.floor();
    if whole < i64::MIN as f64 || whole > i64::MAX as f64 {
        anyhow::bail!("Files timestamp is outside the displayable UTC range");
    }
    let nanos = ((secs - whole) * 1e9).round().clamp(0.0, 999_999_999.0) as u32;
    Utc.timestamp_opt(whole as i64, nanos)
        .single()
        .ok_or_else(|| anyhow::anyhow!("Files timestamp is outside the displayable UTC range"))
}

fn current_utc() -> Option<DateTime<Utc>> {
    crate::clock::now()
        .ok()
        .and_then(|epoch| epoch_to_chrono(epoch).ok())
}

fn id_hex(id: Id) -> String {
    format!("{id:x}")
}

fn format_date(d: NaiveDate) -> String {
    let weekday = d.format("%a").to_string().to_uppercase();
    let month = d.format("%b").to_string().to_uppercase();
    format!("{weekday} {} {month} {}", d.day(), d.year())
}

fn format_time(t: DateTime<Utc>) -> String {
    format!("{:02}:{:02}", t.hour(), t.minute())
}

/// Shorten an arbitrarily long filesystem path so the most
/// recognisable parts (last 2 path components) remain visible at
/// the end. `/very/long/leading/path/foo/bar.pdf` →
/// `…/foo/bar.pdf`. Helpful for tmpdir scratch paths the agent
/// uses, which often look like
/// `/private/var/folders/.../files-fetch/2605.05242.pdf`.
fn shorten_path(path: &str) -> String {
    let mut parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if parts.len() <= 3 {
        return path.to_string();
    }
    let last_two: Vec<&str> = parts.split_off(parts.len() - 2);
    format!("…/{}", last_two.join("/"))
}

fn age_label(now: DateTime<Utc>, at: DateTime<Utc>) -> String {
    let dur = now - at;
    let secs = dur.num_seconds().max(0);
    if secs < 60 {
        return format!("{}S AGO", secs);
    }
    if secs < 3_600 {
        return format!("{}M AGO", secs / 60);
    }
    if secs < 86_400 {
        return format!("{}H AGO", secs / 3_600);
    }
    let days = secs / 86_400;
    if days < 7 {
        return format!("{days}D AGO");
    }
    if days < 30 {
        return format!("{}W AGO", days / 7);
    }
    if days < 365 {
        return format!("{}MO AGO", days / 30);
    }
    format!("{}Y AGO", days / 365)
}

// ── Widget ───────────────────────────────────────────────────────────

#[derive(Default)]
pub struct FilesViewer {
    live: Option<FilesLive>,
    /// The filter as typed; matched trimmed and lower-cased.
    filter: String,
    /// The requested page, clamped by each refresh.
    page: usize,
    file_error: Option<String>,
    /// Only UI state. Absence means closed. The host resets this viewer on selection.
    folders: HashMap<egui::Id, usize>,
}

impl FilesViewer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn render(&mut self, ctx: &mut CardCtx<'_>, dataset: DatasetView<'_>) {
        self.render_with_file_action(ctx, dataset, |entity| {
            Self::open_entity_with(dataset, entity, || Ok(()))
        });
    }

    /// Hosts can queue the action without extracting files during a draw.
    pub fn render_with_file_action(
        &mut self,
        ctx: &mut CardCtx<'_>,
        dataset: DatasetView<'_>,
        mut open: impl FnMut(Id) -> Result<(), String>,
    ) {
        // Defer both root and nested file actions until after rendering.
        let mut requested = None;

        // Nothing below runs while the section is collapsed: no read, no
        // page, no retained rows beyond the last page shown.
        ctx.section("Files", |ctx| {
            ctx.grid(|g| {
                g.full(|ctx| {
                    if filter_row(ctx.ui_mut(), &mut self.filter) {
                        self.page = 0;
                    }
                });

                let key = LiveKey {
                    revision: dataset.revision,
                    filter: normalized_filter(&self.filter),
                    page: self.page,
                };
                if self.live.as_ref().map(|live| &live.key) != Some(&key) {
                    self.live = Some(FilesLive::refresh(dataset, &key.filter, key.page));
                }
                let Some(live) = self.live.as_mut() else {
                    return;
                };
                self.page = live.key.page;

                let now = current_utc();
                let mut turn: Option<usize> = None;
                let mut clear = false;
                g.full(|ctx| {
                    let ui = ctx.ui_mut();
                    summary_row(ui, live, now);
                    if live.pages > 1 {
                        pager_row(ui, live, &mut turn);
                    }
                });

                if live.total == 0 || live.matched == 0 {
                    g.full(|ctx| {
                        let ui = ctx.ui_mut();
                        ui.add_space(16.0);
                        ui.vertical_centered(|ui| {
                            let message = if live.total == 0 && live.unreadable_paths == 0 {
                                "No imports yet.".to_owned()
                            } else if live.total == 0 {
                                format!(
                                    "No readable imports: {} import row{} here {} no readable source path.",
                                    live.unreadable_paths,
                                    if live.unreadable_paths == 1 { "" } else { "s" },
                                    if live.unreadable_paths == 1 { "has" } else { "have" },
                                )
                            } else {
                                format!("No imports match \u{201c}{}\u{201d}.", self.filter.trim())
                            };
                            ui.label(
                                egui::RichText::new(message)
                                    .monospace()
                                    .small()
                                    .strong()
                                    .color(color_muted(ui)),
                            );
                            if live.total > 0 {
                                ui.add_space(4.0);
                                clear = ui
                                    .add(GORBIE::widgets::Button::new("SHOW ALL"))
                                    .on_hover_text("Clear the filter")
                                    .clicked();
                            }
                        });
                        ui.add_space(16.0);
                    });
                }

                // Move pages back as they are drawn. Collapsing a parent drops
                // the cached pages below it without walking the subtree.
                let mut previous = std::mem::take(&mut live.visible);
                for import in &live.rows {
                    g.full(|ctx| {
                        let key = import.occurrence();
                        // A release after a refresh cannot activate a replacement row.
                        ctx.ui_mut().push_id((dataset.revision, key), |ui| {
                            render_import_card(ui, import, now, &mut FolderBrowser {
                                dataset,
                                pages: &mut self.folders,
                                previous: &mut previous,
                                visible: &mut live.visible,
                                requested: &mut requested,
                            });
                        });
                    });
                }

                if live.pages > 1 && !live.rows.is_empty() {
                    g.full(|ctx| pager_row(ctx.ui_mut(), live, &mut turn));
                }

                if let Some(page) = turn {
                    self.page = page;
                }
                if clear {
                    self.filter.clear();
                    self.page = 0;
                }
            });
        });

        if let Some(entity) = requested {
            self.file_error = open(entity).err();
        }
        if let Some(error) = &self.file_error {
            ctx.label(error);
        }
    }

    /// Materialize the clicked immutable tree on a worker. Revalidate before
    /// each filesystem effect and immediately before launching the preview.
    pub fn open_entity_with(
        dataset: DatasetView<'_>,
        entity: Id,
        mut before_export: impl FnMut() -> Result<(), String>,
    ) -> Result<(), String> {
        let parent = std::env::temp_dir().join("faculties-files");
        let (owned, path) = prepare_export(dataset, entity, &parent, &mut before_export)?;
        let opened = (|| {
            before_export()?;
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
        })();
        // Only this action owns this fresh root. Keep successful exports for
        // the external viewer; cancelled/failed exports never leave partial
        // trees behind or remove a previous preview's files.
        if opened.is_err() {
            let _ = std::fs::remove_dir_all(owned);
        }
        opened
    }
}

fn prepare_export(
    dataset: DatasetView<'_>,
    entity: Id,
    parent: &std::path::Path,
    before_export: &mut impl FnMut() -> Result<(), String>,
) -> Result<(std::path::PathBuf, std::path::PathBuf), String> {
    before_export()?;
    std::fs::create_dir_all(parent)
        .map_err(|_| "Cannot prepare the file preview folder.".to_owned())?;
    // Entity ids and filenames can occur in multiple workspace observations.
    // A fresh action root keeps their directory trees completely separate.
    let owned = parent.join(format!("{:X}", genid().id));
    before_export()?;
    std::fs::create_dir(&owned)
        .map_err(|_| "Cannot prepare the file preview folder.".to_owned())?;
    match extract_tree(dataset, entity, &owned, 0, before_export) {
        Ok(path) => Ok((owned, path)),
        Err(error) => {
            let _ = std::fs::remove_dir_all(&owned);
            eprintln!("[files] preview: {error}");
            Err("This file preview is unavailable. Refresh the workspace and try again.".into())
        }
    }
}

/// Recursively materialise a file/directory entity under `dest`.
/// Files write their content blob to `dest/<name>`; directories
/// create `dest/<name>/` and recurse through their `children`.
/// Returns the path of the materialised entry. Depth-capped at 32
/// as a cycle guard — the files faculty never writes cyclic trees,
/// but a corrupted pile shouldn't be able to hang the viewer.
fn extract_tree(
    dataset: DatasetView<'_>,
    entity_id: Id,
    dest: &std::path::Path,
    depth: u32,
    before_export: &mut impl FnMut() -> Result<(), String>,
) -> Result<std::path::PathBuf, String> {
    if depth > 32 {
        return Err(format!("max depth exceeded at {}", id_hex(entity_id)));
    }

    let files = find!(
        (name: NameHandle, content: ContentHandle),
        pattern!(dataset.facts, [{
            entity_id @ metadata::tag: &KIND_FILE,
            file::name: ?name,
            file::content: ?content,
        }])
    )
    .collect::<BTreeSet<_>>();
    let directories = find!(
        name: NameHandle,
        pattern!(dataset.facts, [{
            entity_id @ metadata::tag: &KIND_DIRECTORY,
            file::name: ?name,
        }])
    )
    .collect::<BTreeSet<_>>();

    match (files.first().copied(), directories.first().copied()) {
        (Some((name, content)), None) => {
            let name: anybytes::View<str> = dataset
                .reader
                .get(name)
                .map_err(|error| format!("get name for {}: {error:?}", id_hex(entity_id)))?;
            let blob: Blob<RawBytes> = dataset
                .reader
                .get(content)
                .map_err(|error| format!("get blob for {}: {error:?}", name.as_ref()))?;
            let name = crate::files::leaf_name(name.as_ref());
            let path = dest.join(&name);
            before_export()?;
            std::fs::write(&path, &*blob.bytes)
                .map_err(|error| format!("write {name}: {error}"))?;
            Ok(path)
        }
        (None, Some(name)) => {
            let name: anybytes::View<str> = dataset
                .reader
                .get(name)
                .map_err(|error| format!("get name for {}: {error:?}", id_hex(entity_id)))?;
            let name = crate::files::leaf_name(name.as_ref());
            let dir = dest.join(&name);
            before_export()?;
            std::fs::create_dir_all(&dir).map_err(|error| format!("mkdir {name}: {error}"))?;
            let children = find!(
                child: Id,
                pattern!(dataset.facts, [{ entity_id @ file::children: ?child }])
            )
            .collect::<BTreeSet<_>>();
            for child in children {
                extract_tree(dataset, child, &dir, depth + 1, before_export)?;
            }
            Ok(dir)
        }
        (None, None) => Err(format!("unknown Files node {}", id_hex(entity_id))),
        (Some(_), Some(_)) => Err(format!(
            "Files node {} is both a file and directory",
            id_hex(entity_id)
        )),
    }
}

// ── Controls ─────────────────────────────────────────────────────────

/// The filter field and its × reset. True when the filter changed.
fn filter_row(ui: &mut egui::Ui, filter: &mut String) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        // × on the right; the LCD field fills whatever is left.
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui
                .add_enabled(!filter.is_empty(), GORBIE::widgets::Button::new("\u{00d7}"))
                .on_hover_text("Clear the filter and show every import")
                .clicked()
            {
                filter.clear();
                changed = true;
            }
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                let response = ui.add(
                    GORBIE::widgets::TextField::singleline(filter).hint("FILTER PATH, TAG OR ID"),
                );
                changed |= response.changed();
            });
        });
    });
    changed
}

fn summary_row(ui: &mut egui::Ui, live: &FilesLive, now: Option<DateTime<Utc>>) {
    let plural = if live.total == 1 { "" } else { "S" };
    // When some text is not here, the count is of what could be read, and
    // says so, rather than passing for the whole history.
    let noun = if live.unreadable_paths > 0 || live.unreadable_tags > 0 {
        format!("READABLE IMPORT ROW{plural}")
    } else {
        format!("IMPORT{plural}")
    };
    let mut summary = if live.key.filter.is_empty() {
        format!("{} {noun}", live.total)
    } else {
        format!("{} OF {} {noun} MATCH", live.matched, live.total)
    };
    if live.unreadable_paths > 0 {
        summary += &format!(" · {} WITHOUT A READABLE PATH", live.unreadable_paths);
    }
    if live.unreadable_tags > 0 {
        let plural = if live.unreadable_tags == 1 { "" } else { "S" };
        summary += &format!(" · {} TAG{plural} UNREADABLE", live.unreadable_tags);
    }
    if let (true, Some(now), Some(newest)) = (live.key.filter.is_empty(), now, live.newest) {
        summary += &format!(" · NEWEST {}", age_label(now, newest));
    }
    ui.label(
        egui::RichText::new(summary)
            .monospace()
            .strong()
            .small()
            .color(color_muted(ui)),
    );
}

/// Which rows of the matches are shown, with NEWER / OLDER. A click is
/// returned in `turn` and takes effect on the next refresh.
fn pager_row(ui: &mut egui::Ui, live: &FilesLive, turn: &mut Option<usize>) {
    let page = live.key.page;
    ui.horizontal(|ui| {
        let last = live.first + live.rows.len();
        ui.label(
            egui::RichText::new(format!(
                "{}\u{2013}{last} OF {}",
                live.first + 1,
                live.matched
            ))
            .monospace()
            .small()
            .color(color_muted(ui)),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui
                .add_enabled(
                    page + 1 < live.pages,
                    GORBIE::widgets::Button::new("OLDER \u{25b6}"),
                )
                .clicked()
            {
                *turn = Some(page + 1);
            }
            if ui
                .add_enabled(page > 0, GORBIE::widgets::Button::new("\u{25c0} NEWER"))
                .clicked()
            {
                *turn = Some(page - 1);
            }
        });
    });
}

fn open_button(ui: &mut egui::Ui) -> bool {
    ui.add(
        egui::Button::new(egui::RichText::new("OPEN ↗").monospace().small().strong())
            .min_size(egui::vec2(56.0, 18.0)),
    )
    .clicked()
}

const FOLDER_PAGE: usize = 32;
const MAX_DEPTH: usize = 32;

struct FolderBrowser<'a, 'view> {
    dataset: DatasetView<'view>,
    pages: &'a mut HashMap<egui::Id, usize>,
    previous: &'a mut HashMap<egui::Id, FolderPage>,
    visible: &'a mut HashMap<egui::Id, FolderPage>,
    requested: &'a mut Option<Id>,
}

struct FolderPage {
    number: usize,
    more: bool,
    entries: Vec<FolderEntry>,
}

struct FolderEntry {
    key: egui::Id,
    id: Id,
    label: String,
    kind: EntryKind,
}

enum EntryKind {
    Directory,
    File,
    Unavailable(&'static str),
}

fn is_directory(dataset: DatasetView<'_>, id: Id) -> bool {
    exists!(pattern!(dataset.facts, [{ id @ metadata::tag: &KIND_DIRECTORY }]))
}

impl FolderBrowser<'_, '_> {
    fn folder(
        &mut self,
        ui: &mut egui::Ui,
        key: egui::Id,
        id: Id,
        label: &str,
        ancestors: &mut Vec<Id>,
    ) {
        let indent = |ui: &egui::Ui, depth: usize| {
            ((depth * 12).min(84) as f32).min((ui.available_width() - 150.0).max(0.0))
        };
        let expanded = self.pages.contains_key(&key);
        let arrow = if expanded { "▼" } else { "▶" };
        let stop = if ancestors.contains(&id) {
            Some("cycle")
        } else if ancestors.len() >= MAX_DEPTH {
            Some("depth limit")
        } else {
            None
        };
        let clicked = ui
            .push_id(key, |ui| {
                ui.horizontal(|ui| {
                    ui.add_space(indent(ui, ancestors.len()));
                    if let Some(reason) = stop {
                        ui.add(egui::Label::new(format!("({reason}) {label}")).truncate());
                        return false;
                    }
                    ui.add(egui::Button::new(format!("{arrow} {label}")).truncate())
                        .on_hover_text(format!("{label}\n{id:x}"))
                        .clicked()
                })
                .inner
            })
            .inner;
        if stop.is_some() {
            return;
        }
        if clicked {
            if expanded {
                self.pages.remove(&key);
            } else {
                self.pages.insert(key, 0);
            }
        }
        let Some(page) = self.pages.get_mut(&key) else {
            return;
        };
        let shown = self
            .previous
            .remove(&key)
            .filter(|shown| shown.number == *page)
            .unwrap_or_else(|| FolderPage::read(self.dataset, key, id, *page));
        *page = shown.number;
        let page = shown.number;
        let more = shown.more;
        if page > 0 || more {
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add_enabled(page > 0, egui::Button::new("Previous"))
                    .clicked()
                {
                    self.pages.insert(key, page - 1);
                }
                ui.label(format!("Page {}", page + 1));
                if ui.add_enabled(more, egui::Button::new("Next")).clicked() {
                    self.pages.insert(key, page + 1);
                }
            });
        }
        if shown.entries.is_empty() {
            ui.weak(if self.dataset.notes.is_empty() {
                "Empty folder"
            } else {
                "No children available in this partial view"
            });
        }
        ancestors.push(id);
        for entry in &shown.entries {
            let FolderEntry {
                key,
                id,
                label,
                kind,
            } = entry;
            if matches!(kind, EntryKind::Directory) {
                self.folder(ui, *key, *id, label, ancestors);
                continue;
            }
            ui.push_id(*key, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.add_space(indent(ui, ancestors.len()));
                    if let EntryKind::Unavailable(reason) = kind {
                        ui.weak(*reason);
                    } else if open_button(ui) {
                        *self.requested = Some(*id);
                    }
                    ui.add(egui::Label::new(label.as_str()).truncate())
                        .on_hover_text(format!("{label}\n{id:x}"));
                });
            });
        }
        ancestors.pop();
        self.visible.insert(key, shown);
    }
}

impl FolderPage {
    fn read(dataset: DatasetView<'_>, key: egui::Id, id: Id, page: usize) -> Self {
        #[cfg(test)]
        FOLDER_READS.with(|count| count.set(count.get() + 1));

        // A name join alone would silently drop children with no name.
        // Order the immediate edges before paging regardless of query order.
        // Only fetch text and kinds for this page, then sort it for display.
        let mut unnamed = find!(
            child: Id,
            pattern!(dataset.facts, [{ id @ file::children: ?child }])
        )
        .collect::<BTreeSet<_>>();
        let mut edges = find!(
            (child: Id, name: NameHandle),
            pattern!(dataset.facts, [
                { id @ file::children: ?child },
                { ?child @ file::name: ?name },
            ])
        )
        .map(|(child, name)| {
            unnamed.remove(&child);
            (child, Some(name))
        })
        .collect::<Vec<_>>();
        edges.extend(unnamed.into_iter().map(|child| (child, None)));
        edges.sort_unstable();
        edges.dedup();
        let page = page.min(edges.len().saturating_sub(1) / FOLDER_PAGE);
        let more = edges.len() > (page + 1) * FOLDER_PAGE;
        let mut entries = Vec::new();
        let start = page * FOLDER_PAGE;
        for (index, &(child, handle)) in edges.iter().enumerate().skip(start).take(FOLDER_PAGE) {
            // Equal child ids are adjacent, even across a page boundary.
            let aliases = (index > 0 && edges[index - 1].0 == child)
                || edges.get(index + 1).is_some_and(|edge| edge.0 == child);
            let name = handle.and_then(|h| {
                let text: anybytes::View<str> = dataset.reader.get(h).ok()?;
                Some(text.to_string())
            });
            entries.push((!is_directory(dataset, child), name, child, handle, aliases));
        }
        entries.sort();
        let entries = entries
            .into_iter()
            .map(|(leaf, name, child, handle, aliases)| {
                let kind = if !leaf {
                    EntryKind::Directory
                } else {
                    // OPEN carries just the entity. The exporter could otherwise
                    // pick a different name (even a different extension) or body.
                    let count = find!(
                        content: ContentHandle,
                        pattern!(dataset.facts, [{
                            child @ metadata::tag: &KIND_FILE,
                            file::content: ?content,
                        }])
                    )
                    .take(2)
                    .count();
                    match count {
                        0 => EntryKind::Unavailable("Missing file"),
                        1 if aliases => EntryKind::Unavailable("Multiple names"),
                        1 if name.is_some() => EntryKind::File,
                        1 => EntryKind::Unavailable("Unavailable"),
                        _ => EntryKind::Unavailable("Multiple contents"),
                    }
                };
                let name = name.as_deref().unwrap_or("Missing name");
                FolderEntry {
                    key: key.with((child, handle.map(|h| h.raw))),
                    id: child,
                    label: format!("{name} · {:.8}", id_hex(child)),
                    kind,
                }
            })
            .collect();
        Self {
            number: page,
            more,
            entries,
        }
    }
}

#[cfg(test)]
thread_local! {
    static FOLDER_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

// ── Import card ──────────────────────────────────────────────────────

fn render_import_card(
    ui: &mut egui::Ui,
    row: &ImportRow,
    now: Option<DateTime<Utc>>,
    browser: &mut FolderBrowser<'_, '_>,
) {
    let bubble_fill = ui.visuals().window_fill;
    let accent = import_color(row.id);
    let text_on_accent = colorhash::text_color_on(accent);
    let body_text = colorhash::text_color_on(bubble_fill);
    let body_muted = blend(body_text, bubble_fill, 0.22);

    egui::Frame::NONE
        .fill(bubble_fill)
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

            // ── Header: date · time · RE-IMPORT badge ──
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

                    ui.horizontal_wrapped(|ui| {
                        if open_button(ui) {
                            *browser.requested = Some(row.root);
                        }
                        let header = format!(
                            "{} · {}",
                            format_date(row.imported_at.date_naive()),
                            format_time(row.imported_at),
                        );
                        ui.label(
                            egui::RichText::new(header)
                                .monospace()
                                .strong()
                                .color(text_on_accent),
                        );
                        if let Some(now) = now {
                            ui.label(
                                egui::RichText::new(format!(
                                    "· {}",
                                    age_label(now, row.imported_at)
                                ))
                                .monospace()
                                .small()
                                .color(text_on_accent),
                            );
                        }
                        if row.is_reimport {
                            ui.label(
                                egui::RichText::new("· RE-IMPORT")
                                    .monospace()
                                    .small()
                                    .strong()
                                    .color(text_on_accent),
                            );
                        }
                    });

                    // Source path is the most useful identifier for
                    // an import — emphasise it as the card title.
                    ui.label(
                        egui::RichText::new(shorten_path(&row.source_path))
                            .monospace()
                            .size(14.0)
                            .color(text_on_accent),
                    );
                });

            // ── Body: tags + ids ──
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

                    // Full source path on its own line — repeats the
                    // shortened heading but with every component
                    // visible (useful when the leading tmp/var/folders
                    // bit matters).
                    ui.label(
                        egui::RichText::new(&row.source_path)
                            .monospace()
                            .small()
                            .color(body_muted),
                    );

                    if !row.tags.is_empty() {
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(4.0, 4.0);
                            for tag in &row.tags {
                                render_tag_chip(ui, tag);
                            }
                        });
                    }

                    if row.directory {
                        ui.separator();
                        browser.folder(ui, row.occurrence(), row.root, "Saved folder", &mut vec![]);
                    }

                    // Two ids at the bottom: the import entity itself
                    // and its root file/directory pointer. Mono small
                    // so they stay reachable without dominating.
                    let footer = format!("IMPORT {} · ROOT {}", id_hex(row.id), id_hex(row.root));
                    ui.label(
                        egui::RichText::new(footer)
                            .monospace()
                            .small()
                            .color(body_muted),
                    );
                });
        });
}

fn render_tag_chip(ui: &mut egui::Ui, label: &str) {
    let fill = colorhash::ral_categorical(label.as_bytes());
    let text = colorhash::text_color_on(fill);
    egui::Frame::NONE
        .fill(fill)
        .corner_radius(egui::CornerRadius::ZERO)
        .inner_margin(egui::Margin::symmetric(5, 1))
        .show(ui, |ui| {
            ui.label(
                egui::RichText::new(label)
                    .monospace()
                    .small()
                    .strong()
                    .color(text),
            );
        });
}

#[cfg(test)]
mod export_tests {
    use super::*;
    use crate::storage::Storage;
    use crate::widgets::{SourceKey, StorageState};
    use triblespace::core::collection::{AdmissionPolicy, CollectionPolicy, CollectionStoreExt};

    struct Fixture {
        directory: tempfile::TempDir,
        storage: Storage,
        a: StorageState,
        b: StorageState,
        root: Id,
    }

    impl Fixture {
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let pile = directory.path().join("views.pile");
            let key = directory.path().join("views.key");
            std::fs::File::create(&pile).unwrap();
            crate::storage::initialize_signer(&pile, Some(&key)).unwrap();
            let storage = Storage::shared_local(pile, Some(key));
            let root = genid();
            let (a, b) = storage
                .with_store(|store, signer, runtime| {
                    let a = store.collection(
                        "files",
                        CollectionPolicy::new(
                            AdmissionPolicy::Open,
                            AdmissionPolicy::direct(signer.verifying_key()),
                        ),
                    )?;
                    let b = store.collection(
                        "files",
                        CollectionPolicy::new(
                            AdmissionPolicy::direct(signer.verifying_key()),
                            AdmissionPolicy::direct(signer.verifying_key()),
                        ),
                    )?;
                    for (source, private_child) in [(a, true), (b, false)] {
                        let mut children = crate::files::stage(b"X".to_vec(), "X", "text/plain")?;
                        if private_child {
                            children += crate::files::stage(
                                b"private Y".to_vec(),
                                "privateY",
                                "text/plain",
                            )?;
                        }
                        let mut tree = Fragment::empty();
                        let name: NameHandle = tree.put("folder".to_owned());
                        tree += entity! { &root @
                            metadata::tag: &KIND_DIRECTORY,
                            file::name: name,
                            file::children*: children,
                        };
                        store.commit(source, signer, tree)?;
                        // As the Files writer does, publish the views the
                        // workspace reads.
                        runtime
                            .block_on(crate::storage::ensure_downstream(store, source, signer))?;
                    }
                    Ok((a.handle(), b.handle()))
                })
                .unwrap();
            let mut views = |handle| {
                let selected = storage
                    .clone()
                    .with_collections(std::collections::BTreeMap::from([(
                        crate::schemas::files::DEFAULT_SCOPE_ID,
                        handle,
                    )]));
                let mut data = StorageState::for_workspace(selected).unwrap();
                data.refresh();
                assert!(data.error().is_none(), "{:?}", data.error());
                assert!(data.loaded_context().contains(SourceKey::Files));
                data
            };
            let a = views(a);
            let b = views(b);
            Self {
                directory,
                storage,
                a,
                b,
                root: root.id,
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.storage.close().unwrap();
        }
    }

    #[test]
    fn same_entity_in_two_workspaces_never_reuses_the_previous_directory_tree() {
        let fixture = Fixture::new();
        let parent = fixture.directory.path().join("exports");
        let (owned_a, path_a) = prepare_export(
            fixture
                .a
                .loaded_context()
                .dataset(SourceKey::Files)
                .unwrap(),
            fixture.root,
            &parent,
            &mut || Ok(()),
        )
        .unwrap();
        let (owned_b, path_b) = prepare_export(
            fixture
                .b
                .loaded_context()
                .dataset(SourceKey::Files)
                .unwrap(),
            fixture.root,
            &parent,
            &mut || Ok(()),
        )
        .unwrap();
        assert_ne!(owned_a, owned_b);
        assert_eq!(
            std::fs::read(path_a.join("privateY")).unwrap(),
            b"private Y"
        );
        assert_eq!(std::fs::read(path_b.join("X")).unwrap(), b"X");
        assert!(!path_b.join("privateY").exists());
        assert_eq!(std::fs::read_dir(path_b).unwrap().count(), 1);
    }

    #[test]
    fn cancellation_after_the_first_child_removes_only_the_owned_partial_export() {
        let fixture = Fixture::new();
        let parent = fixture.directory.path().join("exports");
        let (kept, _) = prepare_export(
            fixture
                .b
                .loaded_context()
                .dataset(SourceKey::Files)
                .unwrap(),
            fixture.root,
            &parent,
            &mut || Ok(()),
        )
        .unwrap();
        let mut checks = 0;
        assert!(prepare_export(
            fixture
                .a
                .loaded_context()
                .dataset(SourceKey::Files)
                .unwrap(),
            fixture.root,
            &parent,
            &mut || {
                checks += 1;
                if checks == 5 {
                    Err("cancelled".into())
                } else {
                    Ok(())
                }
            },
        )
        .is_err());
        assert_eq!(checks, 5);
        assert!(kept.exists());
        assert_eq!(std::fs::read_dir(parent).unwrap().count(), 1);
    }
}

#[cfg(test)]
mod history_tests {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    use ed25519_dalek::SigningKey;
    use egui::epaint::Shape;
    use egui::{Pos2, Rect};
    use triblespace::core::collection::{
        AdmissionPolicy, Collection, CollectionPolicy, CollectionStoreExt,
    };
    use triblespace::core::repo::pile::Pile;
    use triblespace::prelude::blobencodings::SimpleArchive;

    use super::*;
    use crate::schemas::files::DEFAULT_SCOPE_ID;
    use crate::storage::CollectionRoutes;
    use crate::viewer::{compose_hosted, Host, HostAction, Target};
    use crate::widgets::storage::WorkspaceObservation;
    use crate::widgets::{SourceKey, WidgetContext};

    /// 1 Jan 2027 00:00 UTC; every fixture time is an offset from it.
    const BASE: f64 = 1_798_761_600.0;
    const HOUR: f64 = 3_600.0;
    const ORDINARY: usize = 62;
    const LEDGER: &str = "/archive/ledger-2025.pdf";

    fn folder(name: &str, children: Fragment) -> Fragment {
        let mut tree = Fragment::empty();
        let name: NameHandle = tree.put(name.to_owned());
        tree += entity! {
            metadata::tag: &KIND_DIRECTORY,
            file::name: name,
            file::children*: children,
        };
        tree
    }

    fn document(name: &str, body: &str) -> Fragment {
        crate::files::stage(body.as_bytes().to_vec(), name, "text/plain").unwrap()
    }

    fn saved(tree: Fragment, seconds: f64) -> Fragment {
        let mut import = Fragment::empty();
        let source: PathHandle = import.put("/archive/Rechnungen".to_owned());
        import += entity! {
            metadata::tag: &KIND_IMPORT,
            file::root*: tree,
            file::imported_at: at(seconds),
            file::source_path: source,
        };
        import
    }

    fn at(seconds: f64) -> Inline<NsTAIInterval> {
        let instant = Epoch::from_unix_seconds(seconds);
        (instant, instant).try_to_inline().unwrap()
    }

    /// One staged file and one import of it from `path`, as `files add`
    /// writes it: tags go on the import entity.
    fn import(path: &str, seconds: f64, tags: &[&str], bytes: &str) -> (Fragment, Id, Id) {
        let mut fragment =
            crate::files::stage(bytes.as_bytes().to_vec(), "f.txt", "text/plain").unwrap();
        let root = fragment.root().unwrap();
        let source: PathHandle = fragment.put(path.to_owned());
        let import = entity! {
            metadata::tag: &KIND_IMPORT,
            file::root: &root,
            file::imported_at: at(seconds),
            file::source_path: source,
        };
        let id = import.root().unwrap();
        fragment += import;
        for tag in tags {
            fragment += entity! { ExclusiveId::force_ref(&id) @ file::tag: *tag };
        }
        (fragment, id, root)
    }

    /// An import whose source path names text that was never published.
    fn unreadable_path_import(seconds: f64, bytes: &str) -> Fragment {
        let mut fragment =
            crate::files::stage(bytes.as_bytes().to_vec(), "f.txt", "text/plain").unwrap();
        let root = fragment.root().unwrap();
        let gone: Blob<UTF8String> = "/never/published.txt".to_blob();
        fragment += entity! {
            metadata::tag: &KIND_IMPORT,
            file::root: &root,
            file::imported_at: at(seconds),
            file::source_path: gone.get_handle(),
        };
        fragment
    }

    struct History {
        _file: tempfile::NamedTempFile,
        pile: Option<Pile>,
        signer: SigningKey,
        a: Collection<SimpleArchive>,
        b: Collection<SimpleArchive>,
        /// One readable import with a readable and an unreadable tag, and
        /// one import whose source path's text is not here.
        c: Collection<SimpleArchive>,
        /// Only an import whose source path's text is not here.
        d: Collection<SimpleArchive>,
        /// The older of two imports of `LEDGER`, the only one tagged.
        older: (Id, Id),
        /// The newer, untagged import of `LEDGER`: the newest of all.
        newer: (Id, Id),
    }

    impl History {
        /// Workspace A: 62 ordinary imports an hour apart, two more at one
        /// identical time (a tie), and `LEDGER` twice under different roots,
        /// the older a month before everything else and tagged `tax-2025`.
        /// Workspace B: two imports of its own.
        fn new() -> Self {
            let file = tempfile::NamedTempFile::new().unwrap();
            let signer = SigningKey::from_bytes(&[61; 32]);
            let mut pile = Pile::open_as(file.path(), signer.verifying_key()).unwrap();
            let open = || CollectionPolicy::new(AdmissionPolicy::Open, AdmissionPolicy::Open);
            let a = pile.collection("files", open()).unwrap();
            let b = pile.collection("files-b", open()).unwrap();
            let mut change = Fragment::empty();
            for i in 0..ORDINARY {
                change += import(
                    &format!("/scans/batch-{i:02}.pdf"),
                    BASE + i as f64 * HOUR,
                    &[],
                    &format!("scan {i}"),
                )
                .0;
            }
            for side in ["left", "right"] {
                change += import(&format!("/tie/{side}.txt"), BASE + 30.5 * HOUR, &[], side).0;
            }
            let (older, older_id, older_root) = import(
                LEDGER,
                BASE - 30.0 * 24.0 * HOUR,
                &["tax-2025"],
                "ledger draft",
            );
            let (newer, newer_id, newer_root) =
                import(LEDGER, BASE + 100.0 * HOUR, &[], "ledger final");
            change += older;
            change += newer;
            pile.commit(a, &signer, change).unwrap();
            let mut other = import("/elsewhere/one.txt", BASE, &[], "b one").0;
            other += import("/elsewhere/two.txt", BASE + HOUR, &[], "b two").0;
            pile.commit(b, &signer, other).unwrap();
            let c = pile.collection("files-c", open()).unwrap();
            let d = pile.collection("files-d", open()).unwrap();
            let (mut partial, kept, _) = import("/c/notes.txt", BASE, &["kept"], "c notes");
            let gone: Blob<UTF8String> = "an unpublished tag".to_blob();
            partial += entity! { ExclusiveId::force_ref(&kept) @ file::tag: gone.get_handle() };
            partial += unreadable_path_import(BASE + HOUR, "c lost");
            pile.commit(c, &signer, partial).unwrap();
            pile.commit(d, &signer, unreadable_path_import(BASE, "d lost"))
                .unwrap();
            let mut history = Self {
                _file: file,
                pile: Some(pile),
                signer,
                a,
                b,
                c,
                d,
                older: (older_id, older_root),
                newer: (newer_id, newer_root),
            };
            for collection in [a, b, c, d] {
                history.upkeep(collection);
            }
            history
        }

        fn pile(&mut self) -> &mut Pile {
            self.pile.as_mut().unwrap()
        }

        /// The Files writer's own upkeep after a commit publishes the views
        /// a workspace reads.
        fn upkeep(&mut self, collection: Collection<SimpleArchive>) {
            let signer = self.signer.clone();
            pollster::block_on(crate::storage::ensure_downstream(
                self.pile(),
                collection,
                &signer,
            ))
            .unwrap();
        }

        fn observe(&mut self, collection: Collection<SimpleArchive>) -> Rc<WorkspaceObservation> {
            let signer = self.signer.clone();
            let routes = CollectionRoutes::from([(DEFAULT_SCOPE_ID, collection.handle())]);
            Rc::new(
                pollster::block_on(WorkspaceObservation::observe(self.pile(), &signer, &routes))
                    .unwrap(),
            )
        }

        fn add(&mut self, path: &str, seconds: f64) {
            let (fragment, _, _) = import(path, seconds, &[], path);
            let (a, signer) = (self.a, self.signer.clone());
            self.pile().commit(a, &signer, fragment).unwrap();
            self.upkeep(a);
        }

        fn publish(&mut self, change: Fragment) -> Rc<WorkspaceObservation> {
            let collection = self
                .pile()
                .collection(
                    "saved-folders",
                    CollectionPolicy::new(AdmissionPolicy::Open, AdmissionPolicy::Open),
                )
                .unwrap();
            let signer = self.signer.clone();
            self.pile().commit(collection, &signer, change).unwrap();
            self.upkeep(collection);
            self.observe(collection)
        }
    }

    impl Drop for History {
        fn drop(&mut self) {
            if let Some(pile) = self.pile.take() {
                pile.close().unwrap();
            }
        }
    }

    fn files(observation: &WorkspaceObservation) -> DatasetView<'_> {
        observation
            .loaded_context()
            .dataset(SourceKey::Files)
            .unwrap()
    }

    fn page(observation: &WorkspaceObservation, filter: &str, page: usize) -> FilesLive {
        FilesLive::refresh(files(observation), &normalized_filter(filter), page)
    }

    #[test]
    fn pages_cover_every_import_once_newest_first_with_the_tie_kept_together() {
        let mut history = History::new();
        let observation = history.observe(history.a);
        let total = ORDINARY + 4;
        let first = page(&observation, "", 0);
        assert_eq!((first.total, first.matched, first.pages), (total, total, 4));
        assert_eq!(first.rows.len(), PAGE_SIZE);
        assert_eq!(first.rows[0].root, history.newer.1);
        assert!(first.rows[0].is_reimport);

        let mut seen = Vec::new();
        for index in 0..first.pages {
            let live = page(&observation, "", index);
            assert_eq!(live.first, index * PAGE_SIZE);
            seen.extend(
                live.rows
                    .iter()
                    .map(|row| (row.imported_at, row.id, row.root, row.source_path.clone())),
            );
        }
        assert_eq!(seen.len(), total);
        let unique = seen.iter().collect::<BTreeSet<_>>();
        assert_eq!(unique.len(), total, "a row was shown twice or skipped");
        assert!(seen.windows(2).all(|pair| pair[0].0 >= pair[1].0));
        let tie = seen
            .iter()
            .position(|row| row.3.starts_with("/tie/"))
            .unwrap();
        assert!(seen[tie + 1].3.starts_with("/tie/"));
        assert_eq!(seen[tie].0, seen[tie + 1].0);
        // The tie pages identically every time.
        let again = (0..first.pages)
            .flat_map(|index| page(&observation, "", index).rows)
            .map(|row| (row.imported_at, row.id, row.root, row.source_path))
            .collect::<Vec<_>>();
        assert_eq!(again, seen);

        // The older ledger import is the last row of the history, beyond
        // the 60 the card used to keep, and still a re-import there.
        let last = page(&observation, "", 99);
        assert_eq!(last.key.page, 3);
        assert_eq!(last.rows.len(), total - 3 * PAGE_SIZE);
        let oldest = last.rows.last().unwrap();
        assert_eq!((oldest.id, oldest.root), history.older);
        assert!(oldest.is_reimport);
        assert_eq!(oldest.tags, ["tax-2025"]);
    }

    #[test]
    fn the_filter_reads_paths_tags_and_ids_across_the_whole_history() {
        let mut history = History::new();
        let observation = history.observe(history.a);
        let total = ORDINARY + 4;

        // Only the older import is tagged; its repeat badge still counts
        // the untagged one.
        let tagged = page(&observation, "  TAX-2025 ", 0);
        assert_eq!((tagged.matched, tagged.total, tagged.pages), (1, total, 1));
        assert_eq!((tagged.rows[0].id, tagged.rows[0].root), history.older);
        assert!(tagged.rows[0].is_reimport);

        let by_path = page(&observation, "Ledger-2025", 0);
        assert_eq!(
            by_path
                .rows
                .iter()
                .map(|row| (row.root, row.is_reimport))
                .collect::<Vec<_>>(),
            [(history.newer.1, true), (history.older.1, true)]
        );

        let root_hex = id_hex(history.older.1);
        let by_root = page(&observation, &root_hex[8..20].to_uppercase(), 0);
        assert_eq!(by_root.rows.len(), 1);
        assert_eq!(by_root.rows[0].root, history.older.1);

        let import_hex = id_hex(history.older.0);
        let by_import = page(&observation, &import_hex[..10], 0);
        assert!(by_import.rows.iter().any(|row| row.id == history.older.0));
        assert!(by_import.matched < total);

        let scans = page(&observation, "/scans/", 0);
        assert_eq!((scans.matched, scans.pages), (ORDINARY, 4));
        assert!(scans.rows.iter().all(|row| !row.is_reimport));

        let none = page(&observation, "no such import", 5);
        assert_eq!((none.matched, none.total, none.pages), (0, total, 1));
        assert!(none.rows.is_empty());
        assert_eq!(none.key.page, 0);
        assert_eq!(
            none.newest.unwrap(),
            page(&observation, "", 0).rows[0].imported_at
        );
    }

    #[test]
    fn counts_say_readable_rows_when_a_path_or_tag_is_not_here() {
        let mut history = History::new();
        let complete = history.observe(history.a);
        let whole = page(&complete, "ledger", 0);
        assert_eq!((whole.unreadable_paths, whole.unreadable_tags), (0, 0));

        let partial = history.observe(history.c);
        let shown = page(&partial, "", 0);
        assert_eq!((shown.total, shown.unreadable_paths), (1, 1));
        assert_eq!(shown.unreadable_tags, 1);
        assert_eq!(shown.rows[0].tags, ["kept"]);
        // The path does not say "kept"; the tag join finds it, and meets
        // the unreadable tag on the way.
        let by_tag = page(&partial, "KEPT", 0);
        assert_eq!((by_tag.matched, by_tag.unreadable_tags), (1, 1));
        assert_eq!(by_tag.rows[0].source_path, "/c/notes.txt");

        let lost = history.observe(history.d);
        let none = page(&lost, "", 0);
        assert_eq!(
            (none.total, none.unreadable_paths, none.rows.len()),
            (0, 1, 0)
        );
    }

    // ── The native widget ────────────────────────────────────────────

    struct Stage {
        observation: Rc<WorkspaceObservation>,
        generation: u64,
        open: bool,
        actions: Vec<HostAction>,
    }

    /// A host over one fixed observation that records what OPEN asks for
    /// instead of opening anything.
    #[derive(Clone)]
    struct Recording(Rc<RefCell<Stage>>);

    impl Host for Recording {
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
            let (observation, generation, open) = {
                let stage = self.0.borrow();
                (stage.observation.clone(), stage.generation, stage.open)
            };
            ctx.set_default_section_open(open);
            let stage = self.0.clone();
            render(
                ctx,
                observation.loaded_context(),
                generation,
                &mut |action| {
                    stage.borrow_mut().actions.push(action);
                    Ok(())
                },
            );
        }
    }

    struct Window {
        ctx: egui::Context,
        notebook: GORBIE::Notebook,
        stage: Rc<RefCell<Stage>>,
        time: f64,
        width: f32,
    }

    impl Window {
        fn new(observation: Rc<WorkspaceObservation>, open: bool) -> Self {
            Self::for_target(observation, open, Target::Files)
        }

        fn for_target(observation: Rc<WorkspaceObservation>, open: bool, target: Target) -> Self {
            let ctx = egui::Context::default();
            ctx.global_style_mut(|style| style.animation_time = 0.0);
            let stage = Rc::new(RefCell::new(Stage {
                observation,
                generation: 0,
                open,
                actions: Vec::new(),
            }));
            let host = Recording(stage.clone());
            let notebook = GORBIE::NotebookConfig::new("Files history")
                .without_editor()
                .embedded(&ctx, move |nb| {
                    compose_hosted(nb, target, host.clone())
                });
            Self {
                ctx,
                notebook,
                stage,
                time: 0.0,
                width: 1_200.0,
            }
        }

        /// One frame; the text it painted, with where.
        fn frame(&mut self, events: Vec<egui::Event>) -> Vec<(String, Rect)> {
            self.time += 0.1;
            let output = self.ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(
                        Pos2::ZERO,
                        egui::vec2(self.width, 6_000.0),
                    )),
                    time: Some(self.time),
                    events,
                    ..Default::default()
                },
                |ui| self.notebook.show(ui, None),
            );
            let mut texts = Vec::new();
            fn visit(shape: &Shape, texts: &mut Vec<(String, Rect)>) {
                match shape {
                    Shape::Text(text) => texts.push((
                        text.galley.text().to_owned(),
                        text.galley.rect.translate(text.pos.to_vec2()),
                    )),
                    Shape::Vec(shapes) => shapes.iter().for_each(|shape| visit(shape, texts)),
                    _ => {}
                }
            }
            for shape in &output.shapes {
                visit(&shape.shape, &mut texts);
            }
            texts
        }

        /// Frames until some painted text contains `expected`.
        fn until(&mut self, expected: &str) -> Vec<(String, Rect)> {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let texts = self.frame(Vec::new());
                if texts.iter().any(|(text, _)| text.contains(expected)) {
                    return texts;
                }
                assert!(
                    Instant::now() < deadline,
                    "missing {expected:?} from {:?}",
                    texts.iter().map(|(text, _)| text).collect::<Vec<_>>()
                );
            }
        }

        fn click(&mut self, label: &str) {
            self.click_at(label, 0);
        }

        fn position(&mut self, label: &str, index: usize) -> Pos2 {
            let mut rows = self.until(label);
            rows.retain(|(text, _)| text == label);
            rows.sort_by(|a, b| a.1.top().total_cmp(&b.1.top()));
            rows[index].1.center()
        }

        fn pointer(&mut self, pos: Pos2, pressed: bool) {
            self.frame(vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ]);
        }

        fn click_at(&mut self, label: &str, index: usize) {
            let pos = self.position(label, index);
            self.pointer(pos, true);
            self.pointer(pos, false);
            self.frame(vec![egui::Event::PointerMoved(pos)]);
        }

        fn type_text(&mut self, text: &str) {
            self.frame(vec![egui::Event::Text(text.to_owned())]);
        }

        fn undo(&mut self) {
            self.frame(vec![egui::Event::Key {
                key: egui::Key::Z,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::COMMAND,
            }]);
        }

        fn shows(&mut self, text: &str) -> bool {
            self.frame(Vec::new())
                .iter()
                .any(|(painted, _)| painted.contains(text))
        }
    }

    fn refreshes() -> usize {
        REFRESHES.with(|count| count.get())
    }

    #[test]
    fn saved_folders_expand_per_import_and_per_occurrence_and_open_exact_entities() {
        let mut history = History::new();
        let draft = document("invoice.txt", "draft");
        let draft_id = draft.root().unwrap();
        let final_copy = document("invoice.txt", "final");
        let final_id = final_copy.root().unwrap();
        let shared = folder("March", draft + final_copy);
        let month = shared.root().unwrap();
        let tree = folder("Rechnungen", shared);
        let root = tree.root().unwrap();
        let mut change = saved(tree.clone(), BASE) + saved(tree, BASE + HOUR);
        let alias: NameHandle = change.put("Spring".to_owned());
        change += entity! { ExclusiveId::force_ref(&month) @ file::name: alias };
        let view = history.publish(change);
        assert_eq!(page(&view, "invoice", 0).matched, 0);
        let mut window = Window::new(view.clone(), true);
        let reads = FOLDER_READS.with(|n| n.get());
        window.until("2 IMPORTS");
        assert!(!window.shows("March"));
        assert_eq!(FOLDER_READS.with(|n| n.get()), reads);
        window.click_at("▶ Saved folder", 1);
        let march = format!("▶ March · {:.8}", id_hex(month));
        let spring = format!("▶ Spring · {:.8}", id_hex(month));
        let rows = window.until(&march);
        assert_eq!(rows.iter().filter(|(s, _)| s == &march).count(), 1);
        assert!(!window.shows("invoice.txt"));
        window.click(&march);
        let rows = window.until("invoice.txt");
        assert_eq!(
            rows.iter()
                .filter(|(s, _)| s.starts_with("invoice.txt"))
                .count(),
            2
        );
        for id in [draft_id, final_id] {
            assert!(window.shows(&format!("invoice.txt · {:.8}", id_hex(id))));
        }
        assert_eq!(FOLDER_READS.with(|n| n.get()), reads + 2);
        window.click_at("OPEN ↗", 1);
        window.click_at("OPEN ↗", 2);
        window.click_at("OPEN ↗", 3);
        assert_eq!(
            window.stage.borrow().actions,
            [
                HostAction::Entity(root),
                HostAction::Entity(draft_id.min(final_id)),
                HostAction::Entity(draft_id.max(final_id)),
            ]
        );
        window.click(&spring);
        let rows = window.frame(vec![]);
        assert_eq!(FOLDER_READS.with(|n| n.get()), reads + 3);
        assert_eq!(
            rows.iter()
                .filter(|(s, _)| s.starts_with("invoice.txt"))
                .count(),
            4
        );
        window.click("▼ Saved folder");
        assert!(!window.shows("March"));
        window.click("▶ Saved folder");
        window.until(&march);
        assert!(!window.shows("invoice.txt"));
        // Even a new selection with the same bytes starts with closed folders.
        window.stage.borrow_mut().generation += 1;
        window.frame(vec![]);
        assert!(!window.shows("March"));
    }

    #[test]
    fn narrow_view_keeps_the_nested_open_button_in_reach() {
        let mut history = History::new();
        let file = document(&format!("{}.txt", "very-long-name-".repeat(12)), "one");
        let leaf = file.root().unwrap();
        let month = folder("May", file);
        let label = format!("▶ May · {:.8}", id_hex(month.root().unwrap()));
        let tree = folder("Rechnungen", month);
        let mut window = Window::new(history.publish(saved(tree, BASE)), true);
        window.width = 340.0;
        window.click("▶ Saved folder");
        window.click(&label);
        let rows = window.until("very-long-name");
        let buttons: Vec<_> = rows.iter().filter(|(s, _)| s == "OPEN ↗").collect();
        assert_eq!(buttons.len(), 2);
        for (_, rect) in buttons {
            assert!(
                rect.left() >= 0.0 && rect.right() <= window.width,
                "{rect:?}"
            );
        }
        window.click_at("OPEN ↗", 1);
        assert_eq!(window.stage.borrow().actions, [HostAction::Entity(leaf)]);
    }

    #[test]
    fn both_dates_can_open_their_own_copy_at_the_same_nested_path() {
        let mut history = History::new();
        let older = document("invoice.txt", "December draft");
        let newer = document("invoice.txt", "January revision");
        let old_file = older.root().unwrap();
        let new_file = newer.root().unwrap();
        assert_ne!(old_file, new_file);
        let old_folder = folder("Suppliers", older);
        let new_folder = folder("Suppliers", newer);
        let old_label = format!("▶ Suppliers · {:.8}", id_hex(old_folder.root().unwrap()));
        let new_label = format!("▶ Suppliers · {:.8}", id_hex(new_folder.root().unwrap()));
        let imports = saved(folder("Rechnungen", old_folder), BASE - HOUR)
            + saved(folder("Rechnungen", new_folder), BASE);
        let mut window = Window::new(history.publish(imports), true);
        window.until("2 IMPORTS");
        window.click_at("▶ Saved folder", 1);
        window.click(&old_label);
        window.until(&format!("invoice.txt · {:.8}", id_hex(old_file)));
        assert!(!window.shows(&new_label));
        window.click("▶ Saved folder");
        window.click(&new_label);
        window.until(&format!("invoice.txt · {:.8}", id_hex(new_file)));
        // The root OPEN precedes its leaf on each dated card.
        window.click_at("OPEN ↗", 3);
        window.click_at("OPEN ↗", 1);
        assert_eq!(
            window.stage.borrow().actions,
            [HostAction::Entity(old_file), HostAction::Entity(new_file)]
        );
    }

    #[test]
    fn a_leaf_with_two_names_shows_both_without_offering_an_ambiguous_open() {
        let mut history = History::new();
        let file = document("report.csv", "one");
        let id = file.root().unwrap();
        let mut change = saved(folder("Reports", file), BASE);
        let alias: NameHandle = change.put("report.txt".to_owned());
        change += entity! { ExclusiveId::force_ref(&id) @ file::name: alias };
        let mut window = Window::new(history.publish(change), true);
        window.click("▶ Saved folder");
        let rows = window.until("report.csv");
        assert!(rows.iter().any(|(s, _)| s.starts_with("report.txt")));
        assert_eq!(
            rows.iter().filter(|(s, _)| s == "Multiple names").count(),
            2
        );
        // The dated root keeps its original OPEN. Neither leaf has one.
        assert_eq!(rows.iter().filter(|(s, _)| s == "OPEN ↗").count(), 1);
        assert!(window.stage.borrow().actions.is_empty());
    }

    #[test]
    fn saved_folder_distinguishes_empty_missing_and_cycle() {
        let mut history = History::new();
        let empty = folder("Empty", Fragment::empty());
        let empty_id = empty.root().unwrap();
        let tree = folder("Folder", empty);
        let root = tree.root().unwrap();
        let missing = genid();
        let mut change = saved(tree, BASE);
        change += entity! { ExclusiveId::force_ref(&root) @ file::children*: [root, missing.id] };
        let mut window = Window::new(history.publish(change), true);
        window.click("▶ Saved folder");
        window.until("(cycle) Folder");
        assert!(window.shows("Missing file"));
        assert!(window.shows(&format!("Missing name · {:.8}", id_hex(missing.id))));
        window.click(&format!("▶ Empty · {:.8}", id_hex(empty_id)));
        window.until("Empty folder");
        assert!(window.stage.borrow().actions.is_empty());
    }

    #[test]
    fn nested_open_pressed_before_refresh_cannot_open_an_inserted_sibling() {
        let mut history = History::new();
        let old = document("old.txt", "old");
        let month = folder("June", old);
        let month_id = month.root().unwrap();
        let tree = folder("Rechnungen", month);
        let mut window = Window::new(history.publish(saved(tree, BASE)), true);
        window.click("▶ Saved folder");
        window.click(&format!("▶ June · {:.8}", id_hex(month_id)));
        window.until("old.txt");
        let pos = window.position("OPEN ↗", 1);
        window.pointer(pos, true);
        let added = document("added.txt", "new");
        let added_id = added.root().unwrap();
        let change = entity! { ExclusiveId::force_ref(&month_id) @ file::children*: added };
        window.stage.borrow_mut().observation = history.publish(change);
        window.until("added.txt");
        // The glyph can shift fractionally while layout settles. The original
        // pointer must still be over the replacement action at release.
        let mut buttons = window.until("OPEN ↗");
        buttons.retain(|(text, _)| text == "OPEN ↗");
        buttons.sort_by(|a, b| a.1.top().total_cmp(&b.1.top()));
        assert!(buttons[1].1.contains(pos));
        window.pointer(pos, false);
        assert!(window.stage.borrow().actions.is_empty());
        window.click_at("OPEN ↗", 1);
        assert_eq!(
            window.stage.borrow().actions,
            [HostAction::Entity(added_id)]
        );
    }

    #[test]
    fn wide_folder_pages_reach_every_child() {
        let mut history = History::new();
        let tree = folder("Wide", document("part-0.txt", "one"));
        let root = tree.root().unwrap();
        let first_view = history.publish(saved(tree, BASE));
        let mut children = Fragment::empty();
        for n in 1..=FOLDER_PAGE {
            children += document(&format!("part-{n}.txt"), "one");
        }
        let added = entity! { ExclusiveId::force_ref(&root) @ file::children*: children };
        let latest = history.publish(added);
        let mut window = Window::new(latest.clone(), true);
        window.click("▶ Saved folder");
        let names = |rows: Vec<(String, Rect)>| {
            rows.into_iter()
                .map(|(text, _)| text)
                .filter(|text| text.starts_with("part-"))
                .collect::<BTreeSet<_>>()
        };
        let first = names(window.until("Page 1"));
        assert_eq!(first.len(), FOLDER_PAGE);
        window.click("Next");
        let last = names(window.until("Page 2"));
        assert_eq!(last.len(), 1);
        assert!(first.is_disjoint(&last));
        window.click("Previous");
        assert_eq!(names(window.until("Page 1")), first);
        window.click("Next");
        window.until("Page 2");
        window.stage.borrow_mut().observation = first_view;
        window.until("part-0.txt");
        assert!(!window.shows("Page 2"));
        window.stage.borrow_mut().observation = latest;
        assert_eq!(names(window.until("Page 1")), first);
    }

    #[test]
    fn a_collapsed_card_reads_nothing_and_an_open_one_reads_once_per_change() {
        let mut history = History::new();
        let observation = history.observe(history.a);
        let mut window = Window::new(observation, false);
        let before = refreshes();
        window.until("Files");
        for _ in 0..10 {
            window.frame(Vec::new());
        }
        assert_eq!(refreshes(), before, "a collapsed card read the history");
        assert!(!window.shows("IMPORTS"));

        window.click("Files");
        window.until("66 IMPORTS");
        let opened = refreshes();
        assert!(opened > before);
        for _ in 0..10 {
            window.frame(Vec::new());
        }
        assert_eq!(refreshes(), opened, "an unchanged card re-read the history");
    }

    #[test]
    fn an_older_tagged_import_is_found_opened_and_the_filter_resets() {
        let mut history = History::new();
        let observation = history.observe(history.a);
        let mut window = Window::new(observation, true);
        window.until("66 IMPORTS");
        window.until("1\u{2013}20 OF 66");
        // Page one holds the newer ledger import, not the tagged older one.
        assert!(window.shows(LEDGER));
        assert!(!window.shows("tax-2025"));

        // The older ledger import is far beyond the first page; the filter
        // finds it by its tag alone.
        window.click("FILTER PATH, TAG OR ID");
        window.type_text("tax-2025");
        window.until("1 OF 66 IMPORTS MATCH");
        assert!(
            !window.shows("NEWEST"),
            "the newest import is outside the match"
        );
        assert!(window.shows(LEDGER));
        assert!(window.shows("RE-IMPORT"));
        assert!(window.shows("tax-2025"));
        assert!(!window.shows("OLDER \u{25b6}"), "one match needs no pager");
        window.click("OPEN \u{2197}");
        assert_eq!(
            window.stage.borrow().actions,
            [HostAction::Entity(history.older.1)]
        );

        // × brings back the whole history at its newest page.
        window.click("\u{00d7}");
        window.until("66 IMPORTS");
        window.until("1\u{2013}20 OF 66");

        window.click("OLDER \u{25b6}");
        window.until("21\u{2013}40 OF 66");
        window.click("\u{25c0} NEWER");
        window.until("1\u{2013}20 OF 66");

        // No match says so and offers the way back.
        window.click("FILTER PATH, TAG OR ID");
        window.type_text("nothing-like-this");
        window.until("No imports match \u{201c}nothing-like-this\u{201d}.");
        window.until("0 OF 66 IMPORTS MATCH");
        window.click("SHOW ALL");
        window.until("66 IMPORTS");
        assert_eq!(window.stage.borrow().actions.len(), 1);
    }

    #[test]
    fn missing_text_is_named_and_never_reads_as_no_imports() {
        let mut history = History::new();
        let lost = history.observe(history.d);
        let mut window = Window::new(lost, true);
        window.until("0 READABLE IMPORT ROWS \u{b7} 1 WITHOUT A READABLE PATH");
        window.until("No readable imports: 1 import row here has no readable source path.");
        assert!(!window.shows("No imports yet."));

        let partial = history.observe(history.c);
        let mut window = Window::new(partial, true);
        window.until(
            "1 READABLE IMPORT ROW \u{b7} 1 WITHOUT A READABLE PATH \u{b7} 1 TAG UNREADABLE",
        );
        assert!(window.shows("/c/notes.txt"));
        assert!(window.shows("kept"));
    }

    #[test]
    fn a_refresh_shows_a_new_import_and_another_workspace_starts_clean() {
        let mut history = History::new();
        let observation = history.observe(history.a);
        let mut window = Window::new(observation, true);
        window.until("66 IMPORTS");
        window.click("FILTER PATH, TAG OR ID");
        window.type_text("ledger");
        window.until("2 OF 66 IMPORTS MATCH");

        // A new commit in the same workspace: the same filter re-reads it.
        history.add("/archive/ledger-2026.pdf", BASE + 200.0 * HOUR);
        window.stage.borrow_mut().observation = history.observe(history.a);
        window.until("3 OF 67 IMPORTS MATCH");
        assert!(window.shows("/archive/ledger-2026.pdf"));

        // Another workspace is a new selection generation: nothing of A's
        // filter, page or rows carries over.
        {
            let mut stage = window.stage.borrow_mut();
            stage.observation = history.observe(history.b);
            stage.generation = 1;
        }
        window.until("2 IMPORTS");
        assert!(window.shows("FILTER PATH, TAG OR ID"));
        assert!(!window.shows("ledger"));
        assert!(window.shows("/elsewhere/two.txt"));
    }

    #[test]
    fn returning_to_the_same_files_between_frames_cancels_a_held_open() {
        let mut history = History::new();
        let mut window = Window::new(history.observe(history.a), true);
        window.until("66 IMPORTS");
        let pos = window.position("OPEN ↗", 0);
        window.pointer(pos, true);
        // A → B → A between paints. Even the dataset revision and row match.
        window.stage.borrow_mut().generation += 2;
        window.pointer(pos, false);
        assert!(window.stage.borrow().actions.is_empty());
        window.click("OPEN ↗");
        assert_eq!(window.stage.borrow().actions, [HostAction::Entity(history.newer.1)]);
    }

    #[test]
    fn files_filter_focus_survives_refresh_but_not_reselection() {
        let mut history = History::new();
        let mut window = Window::new(history.observe(history.a), true);
        window.click("FILTER PATH, TAG OR ID");
        window.type_text("l");
        window.stage.borrow_mut().observation = history.observe(history.a);
        window.type_text("edger");
        window.until("2 OF 66 IMPORTS MATCH");
        window.stage.borrow_mut().generation += 1;
        window.type_text("stray-input");
        assert!(window.shows("FILTER PATH, TAG OR ID"));
        assert!(!window.shows("stray-input"));
    }

    #[test]
    fn code_filter_undo_stays_with_its_selection() {
        // Files uses a cursor-only TextField. Exercise egui's undo stack
        // through a real Code card in the same embedded notebook harness.
        let mut history = History::new();
        let signer = history.signer.clone();
        let policy = CollectionPolicy::new(AdmissionPolicy::Open, AdmissionPolicy::Open);
        let code = history.pile().collection("code", policy).unwrap();
        let mut facts = Fragment::empty();
        let repo = facts.put("example".to_owned());
        let commit = facts.put("0123456789abcdef".to_owned());
        let scan = crate::code::scan_core(repo, commit);
        facts += crate::code::scan_annotation(scan.root().unwrap(), at(BASE), "test");
        facts += scan;
        history.pile().commit(code, &signer, facts).unwrap();
        history.upkeep(code);
        let routes = CollectionRoutes::from([(crate::schemas::code::DEFAULT_SCOPE_ID, code.handle())]);
        let view = pollster::block_on(WorkspaceObservation::observe(history.pile(), &signer, &routes))
            .unwrap();
        let mut window = Window::for_target(Rc::new(view), true, Target::Code);
        window.until("filter path...");
        window.click("filter path...");
        window.type_text("private");
        window.time += 1.2; // Let egui save a stable undo point.
        assert!(window.shows("private"));
        window.type_text("-suffix");
        assert!(window.shows("private-suffix"));
        window.undo();
        assert!(window.shows("private"));
        assert!(!window.shows("private-suffix"));

        window.stage.borrow_mut().generation += 1;
        window.until("filter path...");
        window.click("filter path...");
        window.undo();
        assert!(!window.shows("private"));
        assert!(window.shows("filter path..."));
    }

    /// PNGs of the card over the synthetic history to $FILES_CAPTURE_DIR.
    /// Needs a wgpu adapter (lavapipe is enough), so it runs only when
    /// asked: `cargo test ... capture_files_history -- --ignored`.
    #[test]
    #[ignore]
    fn capture_files_history() {
        let dir = std::path::PathBuf::from(std::env::var("FILES_CAPTURE_DIR").unwrap());
        std::fs::create_dir_all(&dir).unwrap();
        let mut history = History::new();
        let observation = history.observe(history.a);
        let march = folder(
            "March",
            document("invoice.txt", "draft") + document("notes.txt", "paid"),
        );
        let month = march.root().unwrap();
        let tree = folder("Rechnungen", march + folder("April", Fragment::empty()));
        let earlier = folder(
            "Rechnungen",
            folder("March", document("invoice.txt", "earlier")),
        );
        let folders = history.publish(saved(earlier, BASE - HOUR) + saved(tree, BASE));
        let root_key = page(&folders, "", 0).rows[0].occurrence();
        let name: Blob<UTF8String> = "March".to_blob();
        let month_key = root_key.with((month, Some(name.get_handle().raw)));
        for (name, filter, page) in [
            ("newest", "", 0),
            ("page-4", "", 3),
            ("tag-tax-2025", "tax-2025", 0),
            ("path-ledger", "ledger", 0),
            ("no-match", "nothing-like-this", 0),
            ("nested", "", 0),
        ] {
            let observation = if name == "nested" {
                folders.clone()
            } else {
                observation.clone()
            };
            let mut written = 0;
            GORBIE::NotebookConfig::new(format!("files capture {name}"))
                .capture(
                    GORBIE::CaptureOptions {
                        pixels_per_point: 1.0,
                        settle_timeout: Duration::from_millis(3_000),
                    },
                    move |nb| {
                        let observation = observation.clone();
                        nb.state(
                            "files",
                            move || FilesViewer {
                                filter: filter.to_owned(),
                                page,
                                folders: if name == "nested" {
                                    [(root_key, 0), (month_key, 0)].into()
                                } else {
                                    Default::default()
                                },
                                ..FilesViewer::default()
                            },
                            move |ctx, panel| {
                                panel.render_with_file_action(ctx, files(&observation), |_| Ok(()))
                            },
                        );
                    },
                    |image| {
                        let path = dir.join(format!(
                            "files-{name}-card{}-tile{}.png",
                            image.card_index, image.tile_index
                        ));
                        std::fs::write(&path, &image.bytes)?;
                        written += 1;
                        Ok(())
                    },
                )
                .unwrap();
            assert!(written > 0);
        }
    }
}
