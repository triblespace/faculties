//! DOM-free projection of Google Takeout's Gemini Apps and AI Mode activity HTML.
//!
//! Takeout does not expose Gemini's native conversation/message identifiers.
//! Each activity card is therefore retained byte-for-byte and addressed by a
//! digest of those exact bytes.  The small tokenizer below only identifies
//! balanced activity cards, their primary content cell, text boundaries, and
//! local asset attributes; it never constructs an HTML tree or reserializes
//! source evidence.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use anybytes::{Bytes, View};
use anyhow::{anyhow, bail, Context, Result};
use hifitime::{Duration, Epoch};
use memchr::{memchr, memmem};
use triblespace::core::inline::TryToInline;
use triblespace::prelude::inlineencodings::NsTAIInterval;
use triblespace::prelude::Inline;

use crate::archive_source::{
    self, ProjectedSource, ProjectionStats, SourceClaims, SourcePart, SourceRecord,
};
use crate::files;
use crate::schemas::blockdag as schema;

/// Accounting for one explicit HTML export or a recursively scanned Takeout.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ProjectionSummary {
    pub files_scanned: usize,
    pub files_ignored: usize,
    pub cards_seen: usize,
    pub records_emitted: usize,
    pub assets_seen: usize,
    pub assets_resolved: usize,
    pub fragments_emitted: usize,
    pub stats: ProjectionStats,
}

#[derive(Clone, Copy, Debug)]
struct Tag {
    start: usize,
    end: usize,
    name_start: usize,
    name_end: usize,
    closing: bool,
    self_closing: bool,
}

#[derive(Clone, Debug)]
struct HtmlAsset {
    pointer: View<str>,
    text_position: usize,
}

#[derive(Default)]
struct RenderedCell {
    text: String,
    assets: Vec<HtmlAsset>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ActivityKind {
    GeminiApps,
    AiMode,
}

impl ActivityKind {
    fn model_label(self) -> &'static str {
        match self {
            Self::GeminiApps => "Gemini Apps",
            Self::AiMode => "AI Mode",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AiModeRole {
    User,
    Assistant,
}

struct AiModeTurn {
    role: AiModeRole,
    text: String,
    assets: Vec<HtmlAsset>,
}

struct ParsedCard {
    raw: Bytes,
    kind: ActivityKind,
    timestamp: Option<Inline<NsTAIInterval>>,
    prompted: bool,
    input: String,
    output: String,
    input_assets: Vec<HtmlAsset>,
    output_assets: Vec<HtmlAsset>,
    turns: Vec<AiModeTurn>,
}

/// Project one activity HTML file, or all Gemini activity files below a Takeout.
pub fn project_path<F>(path: &Path, mut emit: F) -> Result<ProjectionSummary>
where
    F: FnMut(ProjectedSource) -> Result<()>,
{
    let explicit_file = path.is_file();
    let mut paths = Vec::new();
    if path.is_dir() {
        collect_html_files(path, &mut paths)?;
        paths.sort();
    } else {
        paths.push(path.to_path_buf());
    }

    let mut summary = ProjectionSummary::default();
    for source_path in paths {
        let Some((records, file_stats)) = parse_file(&source_path)? else {
            if explicit_file {
                bail!(
                    "{} is not a recognized Gemini Apps activity export",
                    source_path.display()
                );
            }
            summary.files_ignored += 1;
            continue;
        };

        summary.files_scanned += 1;
        summary.cards_seen += file_stats.cards;
        summary.records_emitted += records.len();
        summary.assets_seen += file_stats.assets;
        summary.assets_resolved += file_stats.assets_resolved;
        let stats = archive_source::project_records(
            schema::source_projection::SOURCE_GEMINI,
            &source_path,
            records,
            archive_source::UnitAnnotations::default(),
            |projected| {
                summary.fragments_emitted += 1;
                emit(projected)
            },
        )?;
        absorb(&mut summary.stats, stats);
    }

    if summary.files_scanned == 0 {
        bail!("no Gemini Apps activity HTML below {}", path.display());
    }
    Ok(summary)
}

#[derive(Default)]
struct FileStats {
    cards: usize,
    assets: usize,
    assets_resolved: usize,
}

fn collect_html_files(path: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(path).with_context(|| format!("read {}", path.display()))? {
        let entry = entry.context("read Gemini Takeout directory entry")?;
        let entry_path = entry.path();
        let file_type = entry
            .file_type()
            .context("read Gemini Takeout entry type")?;
        if file_type.is_dir() {
            collect_html_files(&entry_path, out)?;
        } else if file_type.is_file()
            && matches!(
                entry_path
                    .extension()
                    .and_then(|extension| extension.to_str())
                    .map(str::to_ascii_lowercase)
                    .as_deref(),
                Some("html" | "htm")
            )
        {
            out.push(entry_path);
        }
    }
    Ok(())
}

fn parse_file(path: &Path) -> Result<Option<(Vec<SourceRecord>, FileStats)>> {
    parse_content(
        path,
        archive_source::map_immutable_file(path)?,
        &mut |pointer| resolve_asset(path, pointer),
    )
}
fn parse_content(
    path: &Path,
    bytes: Bytes,
    resolve: &mut dyn FnMut(&str) -> Result<Option<Bytes>>,
) -> Result<Option<(Vec<SourceRecord>, FileStats)>> {
    let cards = scan_outer_cards(&bytes)
        .with_context(|| format!("scan Gemini activity cards in {}", path.display()))?;
    let mut parsed = Vec::new();
    for raw in cards {
        let Some(kind) = card_kind(&raw)? else {
            continue;
        };
        let parsed_card = match kind {
            ActivityKind::GeminiApps => parse_card(raw.clone())?,
            ActivityKind::AiMode => parse_ai_mode_card(raw.clone())?,
        };
        // A card whose layout is not understood keeps its visible text as a
        // perceived event: no source bytes are stored, so nothing else would.
        let fallback = match parsed_card {
            Some(_) => String::new(),
            None => render_cell(&raw)?.text.trim().to_owned(),
        };
        parsed.push(parsed_card.unwrap_or(ParsedCard {
            raw,
            kind,
            timestamp: None,
            prompted: false,
            input: fallback,
            output: String::new(),
            input_assets: Vec::new(),
            output_assets: Vec::new(),
            turns: Vec::new(),
        }));
    }
    if parsed.is_empty() {
        return Ok(None);
    }

    // Google Activity is newest-first. Normalize the local record sequence
    // before duplicate-occurrence disambiguation. The shared projector still
    // chooses callback order from its canonical ready set, not this vector.
    // Never infer dialogue edges between cards: Takeout exposes no
    // conversation identity that could justify one.
    parsed.reverse();
    let mut duplicate_digests = HashMap::<String, usize>::new();
    let mut records = Vec::new();
    let mut stats = FileStats {
        cards: parsed.len(),
        ..FileStats::default()
    };

    for card in parsed {
        let digest = blake3::hash(card.raw.as_ref()).to_hex().to_string();
        let occurrence = duplicate_digests.entry(digest.clone()).or_default();
        let card_anchor = if *occurrence == 0 {
            format!("activity/{digest}")
        } else {
            format!("activity/{digest}/duplicate/{occurrence}")
        };
        *occurrence += 1;

        if !card.turns.is_empty() {
            // AI Mode exports a whole multi-turn thread inside one card.
            // Preserve the exact role sequence from each heading without
            // zipping prompts and responses by ordinal.
            let mut prev_locator = None::<View<str>>;
            for (turn_index, turn) in card.turns.into_iter().enumerate() {
                let (direction, role_name, raw_model) = match turn.role {
                    AiModeRole::User => (schema::content_fact::direction::IN, "user", None),
                    AiModeRole::Assistant => (
                        schema::content_fact::direction::OUT,
                        "assistant",
                        Some(archive_source::owned_text(card.kind.model_label())),
                    ),
                };
                let mut parts = Vec::new();
                if !turn.text.is_empty() {
                    parts.push(SourcePart::text(
                        schema::content_fact::modality::TEXT,
                        direction,
                        archive_source::owned_text(turn.text),
                    ));
                }
                append_assets(resolve, turn.assets, direction, &mut parts, &mut stats)?;
                if parts.is_empty() {
                    continue;
                }
                let locator = archive_source::owned_text(format!(
                    "{card_anchor}/turn/{turn_index}/{role_name}"
                ));
                records.push(SourceRecord {
                    locator: locator.clone(),
                    predecessors: prev_locator.into_iter().collect(),
                    block_timestamp: card.timestamp,
                    parts,
                    links: Vec::new(),
                    claims: SourceClaims {
                        timestamp: card.timestamp,
                        raw_author: Some(archive_source::owned_text(role_name)),
                        raw_role: Some(archive_source::owned_text(role_name)),
                        raw_model,
                        ..SourceClaims::default()
                    },
                });
                prev_locator = Some(locator);
            }
        } else if card.prompted {
            let mut local_user = None::<View<str>>;
            let mut input_parts = Vec::new();
            if !card.input.is_empty() {
                input_parts.push(SourcePart::text(
                    schema::content_fact::modality::TEXT,
                    schema::content_fact::direction::IN,
                    archive_source::owned_text(card.input),
                ));
            }
            append_assets(
                resolve,
                card.input_assets,
                schema::content_fact::direction::IN,
                &mut input_parts,
                &mut stats,
            )?;
            if !input_parts.is_empty() {
                let locator = archive_source::owned_text(format!("{card_anchor}/user"));
                records.push(SourceRecord {
                    locator: locator.clone(),
                    predecessors: Vec::new(),
                    block_timestamp: card.timestamp,
                    parts: input_parts,
                    links: Vec::new(),
                    claims: SourceClaims {
                        timestamp: card.timestamp,
                        raw_author: Some(archive_source::owned_text("user")),
                        raw_role: Some(archive_source::owned_text("user")),
                        ..SourceClaims::default()
                    },
                });
                local_user = Some(locator);
            }

            let mut output_parts = Vec::new();
            if !card.output.is_empty() {
                output_parts.push(SourcePart::text(
                    schema::content_fact::modality::TEXT,
                    schema::content_fact::direction::OUT,
                    archive_source::owned_text(card.output),
                ));
            }
            append_assets(
                resolve,
                card.output_assets,
                schema::content_fact::direction::OUT,
                &mut output_parts,
                &mut stats,
            )?;
            if !output_parts.is_empty() {
                let locator = archive_source::owned_text(format!("{card_anchor}/assistant"));
                records.push(SourceRecord {
                    locator,
                    predecessors: local_user.into_iter().collect(),
                    block_timestamp: card.timestamp,
                    parts: output_parts,
                    links: Vec::new(),
                    claims: SourceClaims {
                        timestamp: card.timestamp,
                        raw_author: Some(archive_source::owned_text("assistant")),
                        raw_role: Some(archive_source::owned_text("assistant")),
                        raw_model: Some(archive_source::owned_text(card.kind.model_label())),
                        ..SourceClaims::default()
                    },
                });
            }
        } else {
            // Non-prompt cards (for example "Created Gemini Canvas" or
            // "Used AI Mode") are activity the agent was shown: perceived,
            // without inventing dialogue edges.
            let mut parts = Vec::new();
            if !card.input.is_empty() {
                parts.push(SourcePart::text(
                    schema::content_fact::modality::EVENT,
                    schema::content_fact::direction::IN,
                    archive_source::owned_text(card.input),
                ));
            }
            let mut activity_assets = card.input_assets;
            activity_assets.extend(card.output_assets);
            append_assets(
                resolve,
                activity_assets,
                schema::content_fact::direction::IN,
                &mut parts,
                &mut stats,
            )?;
            let locator = archive_source::owned_text(format!("{card_anchor}/activity"));
            records.push(SourceRecord {
                locator,
                predecessors: Vec::new(),
                block_timestamp: card.timestamp,
                parts,
                links: Vec::new(),
                claims: SourceClaims {
                    timestamp: card.timestamp,
                    raw_author: Some(archive_source::owned_text("google")),
                    raw_role: Some(archive_source::owned_text("activity")),
                    raw_model: Some(archive_source::owned_text(card.kind.model_label())),
                    ..SourceClaims::default()
                },
            });
        }
    }

    Ok(Some((records, stats)))
}
/// Project resident Gemini activity HTML. Attachment keys match exact exported
/// pointer strings; missing keys stay external. Neither names nor HTML links
/// are opened on the host, and no network resolution is performed.
pub fn project_bytes<F>(
    source_name: &str,
    bytes: Bytes,
    attachments: &std::collections::BTreeMap<String, Bytes>,
    mut emit: F,
) -> Result<ProjectionSummary>
where
    F: FnMut(ProjectedSource) -> Result<()>,
{
    let path = Path::new(source_name);
    let (records, stats) = parse_content(path, bytes, &mut |pointer| {
        Ok(attachments.get(pointer).cloned())
    })?
    .ok_or_else(|| {
        anyhow::anyhow!("resident content is not a recognized Gemini Apps activity export")
    })?;
    let mut summary = ProjectionSummary {
        files_scanned: 1,
        cards_seen: stats.cards,
        records_emitted: records.len(),
        assets_seen: stats.assets,
        assets_resolved: stats.assets_resolved,
        ..ProjectionSummary::default()
    };
    summary.stats = archive_source::project_records(
        schema::source_projection::SOURCE_GEMINI,
        path,
        records,
        archive_source::UnitAnnotations::default(),
        |projected| {
            summary.fragments_emitted += 1;
            emit(projected)
        },
    )?;
    Ok(summary)
}

fn append_assets(
    resolve: &mut dyn FnMut(&str) -> Result<Option<Bytes>>,
    assets: Vec<HtmlAsset>,
    direction: triblespace::prelude::Id,
    parts: &mut Vec<SourcePart>,
    stats: &mut FileStats,
) -> Result<()> {
    let mut seen = HashSet::<String>::new();
    for asset in assets {
        if !seen.insert(asset.pointer.as_ref().to_owned()) {
            continue;
        }
        stats.assets += 1;
        let resolved = resolve(asset.pointer.as_ref())?;
        #[cfg(test)]
        if resolved.is_none() && std::env::var_os("GEMINI_REPORT_MISSING_ASSETS").is_some() {
            eprintln!("unresolved Gemini asset: {}", asset.pointer.as_ref());
        }
        if resolved.is_some() {
            stats.assets_resolved += 1;
        }
        // The exported pointer names the media type. Takeout states no size,
        // and bytes found on disk only annotate the fact: whether the asset
        // file was present must not change it.
        let media_type = files::infer_media_type(Path::new(asset.pointer.as_ref()));
        parts.push(SourcePart::Pointer {
            modality: archive_source::modality_for_media_type(media_type),
            direction,
            namespace: schema::source_projection::SOURCE_GEMINI,
            pointer: asset.pointer,
            media_type: Some(archive_source::owned_text(media_type)),
            size: None,
            resolved,
            sanitized: false,
            page_of: None,
        });
    }
    Ok(())
}

fn parse_card(raw: Bytes) -> Result<Option<ParsedCard>> {
    let Some(cell) = find_div_inner_by_classes(
        &raw,
        &["content-cell", "mdl-cell--6-col", "mdl-typography--body-1"],
        &["mdl-typography--text-right"],
    )?
    else {
        return Ok(None);
    };
    let rendered = render_cell(&cell)?;
    let Some((timestamp_start, timestamp_end, timestamp)) = find_timestamp(&rendered.text) else {
        let prompted = starts_with_prompted(&rendered.text);
        let input = clean_input(&rendered.text, prompted);
        return Ok(Some(ParsedCard {
            raw,
            kind: ActivityKind::GeminiApps,
            timestamp: None,
            prompted,
            input,
            output: String::new(),
            input_assets: rendered.assets,
            output_assets: Vec::new(),
            turns: Vec::new(),
        }));
    };

    let prompted = starts_with_prompted(&rendered.text[..timestamp_start]);
    let input = clean_input(&rendered.text[..timestamp_start], prompted);
    let output = clean_output(&rendered.text[timestamp_end..]);
    let mut input_assets = Vec::new();
    let mut output_assets = Vec::new();
    for asset in rendered.assets {
        if asset.text_position < timestamp_start {
            input_assets.push(asset);
        } else {
            output_assets.push(asset);
        }
    }
    Ok(Some(ParsedCard {
        raw,
        kind: ActivityKind::GeminiApps,
        timestamp,
        prompted,
        input,
        output,
        input_assets,
        output_assets,
        turns: Vec::new(),
    }))
}

struct AiModeHeading {
    role: AiModeRole,
    heading_start: usize,
    body_start: usize,
}

fn scan_ai_mode_headings(cell: &Bytes) -> Result<Vec<AiModeHeading>> {
    let mut headings = Vec::new();
    let bytes = cell.as_ref();
    let mut position = 0usize;
    while let Some(tag) = next_tag(cell, position)? {
        position = tag.end;
        if tag.closing || tag.self_closing || !tag_name_is(cell, tag, b"p") {
            continue;
        }
        let Some(strong_open) = next_tag(cell, tag.end)? else {
            break;
        };
        if !bytes[tag.end..strong_open.start]
            .iter()
            .all(u8::is_ascii_whitespace)
            || strong_open.closing
            || strong_open.self_closing
            || !tag_name_is(cell, strong_open, b"strong")
        {
            continue;
        }
        let Some(strong_close) = next_tag(cell, strong_open.end)? else {
            break;
        };
        if !strong_close.closing || !tag_name_is(cell, strong_close, b"strong") {
            continue;
        }
        let mut label = String::new();
        append_decoded(&mut label, &bytes[strong_open.end..strong_close.start])?;
        let role = match label.trim() {
            "Your prompt:" => AiModeRole::User,
            "Search's response:" => AiModeRole::Assistant,
            _ => continue,
        };
        let mut body_start = strong_close.end;
        if let Some(after) = next_tag(cell, strong_close.end)? {
            if bytes[strong_close.end..after.start]
                .iter()
                .all(u8::is_ascii_whitespace)
                && ((!after.closing && tag_name_is(cell, after, b"br"))
                    || (after.closing && tag_name_is(cell, after, b"p")))
            {
                body_start = after.end;
            }
        }
        headings.push(AiModeHeading {
            role,
            heading_start: tag.start,
            body_start,
        });
        position = body_start;
    }
    Ok(headings)
}

fn parse_ai_mode_card(raw: Bytes) -> Result<Option<ParsedCard>> {
    let Some(cell) = find_div_inner_by_classes(
        &raw,
        &["content-cell", "mdl-cell--6-col", "mdl-typography--body-1"],
        &["mdl-typography--text-right"],
    )?
    else {
        return Ok(None);
    };
    let headings = scan_ai_mode_headings(&cell)?;
    if headings.is_empty() {
        let rendered = render_cell(&cell)?;
        let Some((timestamp_start, _timestamp_end, timestamp)) = find_timestamp(&rendered.text)
        else {
            return Ok(Some(ParsedCard {
                raw,
                kind: ActivityKind::AiMode,
                timestamp: None,
                prompted: false,
                input: clean_input(&rendered.text, false),
                output: String::new(),
                input_assets: rendered.assets,
                output_assets: Vec::new(),
                turns: Vec::new(),
            }));
        };
        let input = clean_input(&rendered.text[..timestamp_start], false);
        return Ok(Some(ParsedCard {
            raw,
            kind: ActivityKind::AiMode,
            timestamp,
            prompted: false,
            input,
            output: String::new(),
            input_assets: rendered.assets,
            output_assets: Vec::new(),
            turns: Vec::new(),
        }));
    }

    let preamble = render_cell(&cell.slice(0..headings[0].heading_start))?;
    let timestamp = find_timestamp(&preamble.text).and_then(|(_, _, ts)| ts);
    let mut turns = Vec::with_capacity(headings.len());
    for (index, heading) in headings.iter().enumerate() {
        let body_end = headings
            .get(index + 1)
            .map_or(cell.len(), |next| next.heading_start);
        let rendered = render_ai_mode_cell(&cell.slice(heading.body_start..body_end))?;
        turns.push(AiModeTurn {
            role: heading.role,
            text: clean_ai_mode_output(&rendered.text),
            assets: rendered.assets,
        });
    }
    Ok(Some(ParsedCard {
        raw,
        kind: ActivityKind::AiMode,
        timestamp,
        prompted: false,
        input: String::new(),
        output: String::new(),
        input_assets: Vec::new(),
        output_assets: Vec::new(),
        turns,
    }))
}

fn card_kind(card: &Bytes) -> Result<Option<ActivityKind>> {
    let Some(header) = find_div_inner_by_classes(card, &["header-cell"], &[])? else {
        return Ok(None);
    };
    let title = render_cell(&header)?
        .text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if title.contains("Gemini Apps") {
        Ok(Some(ActivityKind::GeminiApps))
    } else if title == "AI Mode" {
        Ok(Some(ActivityKind::AiMode))
    } else {
        Ok(None)
    }
}

fn scan_outer_cards(input: &Bytes) -> Result<Vec<Bytes>> {
    let mut cards = Vec::new();
    let mut position = 0usize;
    let mut div_depth = 0usize;
    let mut current = None::<(usize, usize)>;
    while let Some(tag) = next_tag(input, position)? {
        position = tag.end;
        if !tag_name_is(input, tag, b"div") {
            continue;
        }
        if tag.closing {
            if current.is_some_and(|(_, depth)| depth == div_depth) {
                let (start, _) = current.take().expect("checked current card");
                cards.push(input.slice(start..tag.end));
            }
            div_depth = div_depth.saturating_sub(1);
        } else {
            div_depth += 1;
            if current.is_none()
                && tag_has_classes(
                    input,
                    tag,
                    &["outer-cell", "mdl-cell--12-col", "mdl-shadow--2dp"],
                    &[],
                )?
            {
                current = Some((tag.start, div_depth));
            }
            if tag.self_closing {
                div_depth = div_depth.saturating_sub(1);
            }
        }
    }
    if current.is_some() {
        bail!("unterminated Gemini activity card");
    }
    Ok(cards)
}

fn find_div_inner_by_classes(
    input: &Bytes,
    required: &[&str],
    forbidden: &[&str],
) -> Result<Option<Bytes>> {
    let mut position = 0usize;
    let mut div_depth = 0usize;
    let mut target = None::<(usize, usize)>;
    while let Some(tag) = next_tag(input, position)? {
        position = tag.end;
        if !tag_name_is(input, tag, b"div") {
            continue;
        }
        if tag.closing {
            if target.is_some_and(|(_, depth)| depth == div_depth) {
                let (inner_start, _) = target.expect("checked target element");
                return Ok(Some(input.slice(inner_start..tag.start)));
            }
            div_depth = div_depth.saturating_sub(1);
        } else {
            div_depth += 1;
            if target.is_none() && tag_has_classes(input, tag, required, forbidden)? {
                target = Some((tag.end, div_depth));
            }
            if tag.self_closing {
                div_depth = div_depth.saturating_sub(1);
            }
        }
    }
    Ok(None)
}

fn render_cell(input: &Bytes) -> Result<RenderedCell> {
    render_cell_inner(input, false)
}

fn render_ai_mode_cell(input: &Bytes) -> Result<RenderedCell> {
    render_cell_inner(input, true)
}

fn render_cell_inner(input: &Bytes, separate_table_cells: bool) -> Result<RenderedCell> {
    let mut rendered = RenderedCell::default();
    let mut position = 0usize;
    let mut row_has_cell = false;
    while let Some(tag) = next_tag(input, position)? {
        append_decoded(&mut rendered.text, &input.as_ref()[position..tag.start])?;
        position = tag.end;
        let name = tag_name(input, tag);
        if !tag.closing && name.eq_ignore_ascii_case(b"br") {
            push_newline(&mut rendered.text);
        } else if separate_table_cells && matches_ascii_name(name, &[b"tr"]) {
            push_newline(&mut rendered.text);
            row_has_cell = false;
        } else if separate_table_cells && !tag.closing && matches_ascii_name(name, &[b"td", b"th"])
        {
            if row_has_cell {
                while rendered.text.ends_with('\n') {
                    rendered.text.pop();
                }
                rendered.text.push_str(" | ");
            }
            row_has_cell = true;
        } else if (tag.closing
            && (matches_ascii_name(name, &[b"p", b"div", b"li", b"h1", b"h2", b"h3", b"h4"])
                || (separate_table_cells
                    && matches_ascii_name(
                        name,
                        &[b"table", b"thead", b"tbody", b"pre", b"blockquote"],
                    ))))
            || (!tag.closing
                && (matches_ascii_name(name, &[b"li", b"h1", b"h2", b"h3", b"h4"])
                    || (separate_table_cells
                        && matches_ascii_name(name, &[b"table", b"pre", b"blockquote", b"hr"]))))
        {
            push_newline(&mut rendered.text);
        }

        if !tag.closing && name.eq_ignore_ascii_case(b"a") {
            if let Some(pointer) = html_attribute(input, tag, b"href")? {
                if let Some(pointer) = local_pointer(pointer)? {
                    rendered.assets.push(HtmlAsset {
                        pointer,
                        text_position: rendered.text.len(),
                    });
                }
            }
        } else if !tag.closing && name.eq_ignore_ascii_case(b"img") {
            if let Some(pointer) = html_attribute(input, tag, b"src")? {
                if let Some(pointer) = local_pointer(pointer)? {
                    rendered.assets.push(HtmlAsset {
                        pointer,
                        text_position: rendered.text.len(),
                    });
                }
            }
            if let Some(alt) = html_attribute(input, tag, b"alt")? {
                let alt = decoded_view(alt)?;
                if !alt.as_ref().trim().is_empty() {
                    append_spaced(&mut rendered.text, alt.as_ref().trim());
                }
            }
        }
    }
    append_decoded(&mut rendered.text, &input.as_ref()[position..])?;
    Ok(rendered)
}

fn find_timestamp(text: &str) -> Option<(usize, usize, Option<Inline<NsTAIInterval>>)> {
    let mut start = 0usize;
    for line in text.split_inclusive('\n') {
        let without_newline = line.strip_suffix('\n').unwrap_or(line);
        let trimmed = without_newline.trim();
        if let Some(timestamp) = parse_activity_timestamp(trimmed) {
            return Some((start, start + line.len(), Some(timestamp)));
        }
        start += line.len();
    }
    if start < text.len() {
        let trimmed = text[start..].trim();
        if let Some(timestamp) = parse_activity_timestamp(trimmed) {
            return Some((start, text.len(), Some(timestamp)));
        }
    }
    None
}

fn starts_with_prompted(text: &str) -> bool {
    text.trim_start()
        .strip_prefix("Prompted")
        .is_some_and(|rest| rest.chars().next().is_some_and(char::is_whitespace))
}

fn clean_input(text: &str, prompted: bool) -> String {
    let mut lines = Vec::new();
    let mut attachment_rows = 0usize;
    for (index, raw) in text.lines().enumerate() {
        let mut line = raw.trim();
        if index == 0 && prompted {
            line = line.strip_prefix("Prompted").unwrap_or(line).trim_start();
        }
        if line.is_empty() {
            continue;
        }
        if let Some(count) = attachment_count(line) {
            attachment_rows = count;
            continue;
        }
        if attachment_rows > 0 {
            attachment_rows -= 1;
            continue;
        }
        if generated_asset_summary(line) {
            continue;
        }
        lines.push(line);
    }
    lines.join("\n")
}

fn clean_output(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn clean_ai_mode_output(text: &str) -> String {
    text.lines()
        .map(str::trim_end)
        .filter(|line| !line.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn attachment_count(line: &str) -> Option<usize> {
    let rest = line.strip_prefix("Attached ")?;
    let (count, tail) = rest.split_once(' ')?;
    (tail == "file." || tail == "files.")
        .then(|| count.parse().ok())
        .flatten()
}

fn generated_asset_summary(line: &str) -> bool {
    let Some((count, tail)) = line.split_once(' ') else {
        return false;
    };
    count.parse::<usize>().is_ok() && matches!(tail, "generated image." | "generated images.")
}

fn parse_activity_timestamp(input: &str) -> Option<Inline<NsTAIInterval>> {
    let (datetime, zone) = input.rsplit_once(' ')?;
    let (date, time) = datetime.split_once(", ")?;
    let mut date_parts = date.split_whitespace();
    let day: u8 = date_parts.next()?.parse().ok()?;
    let month: u8 = match date_parts.next()? {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" | "Sept" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year: i32 = date_parts.next()?.parse().ok()?;
    if date_parts.next().is_some() {
        return None;
    }
    let mut time_parts = time.split(':');
    let hour: u8 = time_parts.next()?.parse().ok()?;
    let minute: u8 = time_parts.next()?.parse().ok()?;
    let second: u8 = time_parts.next()?.parse().ok()?;
    if time_parts.next().is_some() {
        return None;
    }
    let offset_hours = match zone {
        "UTC" | "GMT" => 0.0,
        "CET" => 1.0,
        "CEST" => 2.0,
        "PST" => -8.0,
        "PDT" => -7.0,
        "MST" => -7.0,
        "MDT" => -6.0,
        "CST" => -6.0,
        "CDT" => -5.0,
        "EST" => -5.0,
        "EDT" => -4.0,
        _ => return None,
    };
    let local = Epoch::maybe_from_gregorian_utc(year, month, day, hour, minute, second, 0).ok()?;
    let epoch = local - Duration::from_hours(offset_hours);
    (epoch, epoch).try_to_inline().ok()
}

fn resolve_asset(source_path: &Path, pointer: &str) -> Result<Option<Bytes>> {
    let decoded = percent_decode_path(pointer)?;
    let relative = Path::new(&decoded);
    if relative.is_absolute()
        || relative
            .components()
            .any(|component| !matches!(component, Component::Normal(_) | Component::CurDir))
    {
        return Ok(None);
    }
    let Some(parent) = source_path.parent() else {
        return Ok(None);
    };
    let mut candidates = vec![parent.join(relative)];
    if relative
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "webp"
            )
        })
    {
        for extension in ["png", "jpg", "jpeg", "webp"] {
            candidates.push(parent.join(relative).with_extension(extension));
        }
    }
    if relative.extension().is_some() {
        candidates.push(parent.join(relative).with_extension(""));
    }
    candidates.dedup();
    for candidate in candidates {
        if candidate.is_file() {
            return archive_source::map_immutable_file(&candidate).map(Some);
        }
    }
    Ok(None)
}

fn percent_decode_path(pointer: &str) -> Result<String> {
    let pointer = pointer.split(['?', '#']).next().unwrap_or(pointer);
    let bytes = pointer.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let high = hex_digit(bytes[index + 1]);
            let low = hex_digit(bytes[index + 2]);
            if let (Some(high), Some(low)) = (high, low) {
                out.push((high << 4) | low);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8(out).context("Gemini asset path is not UTF-8")
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn local_pointer(raw: Bytes) -> Result<Option<View<str>>> {
    let pointer = decoded_view(raw)?;
    let lower = pointer.as_ref().trim_start().to_ascii_lowercase();
    if lower.is_empty()
        || lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("mailto:")
        || lower.starts_with("data:")
        || lower.starts_with("javascript:")
        || lower.starts_with('#')
    {
        Ok(None)
    } else {
        Ok(Some(pointer))
    }
}

fn decoded_view(raw: Bytes) -> Result<View<str>> {
    let view = raw
        .clone()
        .view::<str>()
        .map_err(|_| anyhow!("Gemini HTML attribute is not UTF-8"))?;
    if !view.as_ref().contains('&') {
        return Ok(view);
    }
    let mut decoded = String::new();
    append_decoded(&mut decoded, raw.as_ref())?;
    Ok(archive_source::owned_text(decoded))
}

fn append_decoded(out: &mut String, bytes: &[u8]) -> Result<()> {
    let text = std::str::from_utf8(bytes).context("Gemini HTML text is not UTF-8")?;
    let mut rest = text;
    while let Some(index) = rest.find('&') {
        out.push_str(&rest[..index]);
        rest = &rest[index..];
        let Some(end) = rest.find(';') else {
            out.push_str(rest);
            return Ok(());
        };
        let entity = &rest[1..end];
        if let Some(decoded) = decode_entity(entity) {
            out.push(decoded);
            rest = &rest[end + 1..];
        } else {
            out.push('&');
            rest = &rest[1..];
        }
    }
    out.push_str(rest);
    Ok(())
}

fn decode_entity(entity: &str) -> Option<char> {
    match entity {
        "nbsp" => Some(' '),
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" | "#39" => Some('\''),
        "hellip" => Some('…'),
        "ndash" => Some('–'),
        "mdash" => Some('—'),
        "copy" => Some('©'),
        "reg" => Some('®'),
        "trade" => Some('™'),
        _ => entity
            .strip_prefix("#x")
            .or_else(|| entity.strip_prefix("#X"))
            .and_then(|hex| u32::from_str_radix(hex, 16).ok())
            .or_else(|| {
                entity
                    .strip_prefix('#')
                    .and_then(|decimal| decimal.parse().ok())
            })
            .and_then(char::from_u32),
    }
}

fn push_newline(out: &mut String) {
    if !out.ends_with('\n') {
        out.push('\n');
    }
}

fn append_spaced(out: &mut String, text: &str) {
    if !out.is_empty() && !out.chars().next_back().is_some_and(char::is_whitespace) {
        out.push(' ');
    }
    out.push_str(text);
}

fn next_tag(input: &Bytes, from: usize) -> Result<Option<Tag>> {
    let bytes = input.as_ref();
    let Some(relative_start) = memchr(b'<', &bytes[from..]) else {
        return Ok(None);
    };
    let start = from + relative_start;
    if bytes[start..].starts_with(b"<!--") {
        let Some(relative_end) = memmem::find(&bytes[start + 4..], b"-->") else {
            bail!("unterminated HTML comment");
        };
        let end = start + 4 + relative_end + 3;
        return Ok(Some(Tag {
            start,
            end,
            name_start: start + 1,
            name_end: start + 1,
            closing: false,
            self_closing: true,
        }));
    }
    let mut quote = None::<u8>;
    let mut cursor = start + 1;
    while cursor < bytes.len() {
        let byte = bytes[cursor];
        match quote {
            Some(delimiter) if byte == delimiter => quote = None,
            Some(_) => {}
            None if byte == b'\'' || byte == b'"' => quote = Some(byte),
            None if byte == b'>' => break,
            None => {}
        }
        cursor += 1;
    }
    if cursor == bytes.len() {
        bail!("unterminated HTML tag");
    }
    let end = cursor + 1;
    let mut name_start = start + 1;
    while name_start < cursor && bytes[name_start].is_ascii_whitespace() {
        name_start += 1;
    }
    let closing = bytes.get(name_start).copied() == Some(b'/');
    if closing {
        name_start += 1;
        while name_start < cursor && bytes[name_start].is_ascii_whitespace() {
            name_start += 1;
        }
    }
    let mut name_end = name_start;
    while name_end < cursor
        && !bytes[name_end].is_ascii_whitespace()
        && !matches!(bytes[name_end], b'/' | b'>')
    {
        name_end += 1;
    }
    let mut before_close = cursor;
    while before_close > start && bytes[before_close - 1].is_ascii_whitespace() {
        before_close -= 1;
    }
    Ok(Some(Tag {
        start,
        end,
        name_start,
        name_end,
        closing,
        self_closing: bytes.get(before_close.wrapping_sub(1)).copied() == Some(b'/'),
    }))
}

fn tag_name(input: &Bytes, tag: Tag) -> &[u8] {
    &input.as_ref()[tag.name_start..tag.name_end]
}

fn tag_name_is(input: &Bytes, tag: Tag, expected: &[u8]) -> bool {
    tag_name(input, tag).eq_ignore_ascii_case(expected)
}

fn matches_ascii_name(name: &[u8], choices: &[&[u8]]) -> bool {
    choices
        .iter()
        .any(|choice| name.eq_ignore_ascii_case(choice))
}

fn tag_has_classes(input: &Bytes, tag: Tag, required: &[&str], forbidden: &[&str]) -> Result<bool> {
    let Some(classes) = html_attribute(input, tag, b"class")? else {
        return Ok(required.is_empty());
    };
    let classes = classes
        .view::<str>()
        .map_err(|_| anyhow!("HTML class attribute is not UTF-8"))?;
    let tokens: HashSet<&str> = classes.as_ref().split_whitespace().collect();
    Ok(required.iter().all(|class| tokens.contains(class))
        && forbidden.iter().all(|class| !tokens.contains(class)))
}

fn html_attribute(input: &Bytes, tag: Tag, expected: &[u8]) -> Result<Option<Bytes>> {
    let bytes = input.as_ref();
    let mut cursor = tag.name_end;
    let tag_limit = tag.end.saturating_sub(1);
    while cursor < tag_limit {
        while cursor < tag_limit && (bytes[cursor].is_ascii_whitespace() || bytes[cursor] == b'/') {
            cursor += 1;
        }
        if cursor >= tag_limit {
            break;
        }
        let name_start = cursor;
        while cursor < tag_limit
            && !bytes[cursor].is_ascii_whitespace()
            && !matches!(bytes[cursor], b'=' | b'/' | b'>')
        {
            cursor += 1;
        }
        let name_end = cursor;
        while cursor < tag_limit && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if bytes.get(cursor).copied() != Some(b'=') {
            continue;
        }
        cursor += 1;
        while cursor < tag_limit && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        let (value_start, value_end) = match bytes.get(cursor).copied() {
            Some(delimiter @ (b'\'' | b'"')) => {
                cursor += 1;
                let start = cursor;
                while cursor < tag_limit && bytes[cursor] != delimiter {
                    cursor += 1;
                }
                let end = cursor;
                cursor = (cursor + 1).min(tag_limit);
                (start, end)
            }
            Some(_) => {
                let start = cursor;
                while cursor < tag_limit
                    && !bytes[cursor].is_ascii_whitespace()
                    && !matches!(bytes[cursor], b'/' | b'>')
                {
                    cursor += 1;
                }
                (start, cursor)
            }
            None => break,
        };
        if bytes[name_start..name_end].eq_ignore_ascii_case(expected) {
            return Ok(Some(input.slice(value_start..value_end)));
        }
    }
    Ok(None)
}

fn absorb(target: &mut ProjectionStats, source: ProjectionStats) {
    target.absorb(source);
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::fs;

    use tempfile::TempDir;
    use triblespace::prelude::*;

    use super::*;

    const PREFIX: &str = "<html><body><div class=\"mdl-grid\">";
    const SUFFIX: &str = "</div></body></html>";

    fn card(body: &str) -> String {
        format!(
            "<div class=\"outer-cell mdl-cell mdl-cell--12-col mdl-shadow--2dp\"><div class=\"mdl-grid\"><div class=\"header-cell mdl-cell mdl-cell--12-col\"><p>Gemini Apps<br></p></div><div class=\"content-cell mdl-cell mdl-cell--6-col mdl-typography--body-1\">{body}</div><div class=\"content-cell mdl-cell mdl-cell--6-col mdl-typography--body-1 mdl-typography--text-right\"></div></div></div>"
        )
    }

    fn projected_block(fragment: &Fragment) -> Id {
        let projection = fragment.root().expect("projection has one root");
        find!(
            (block: Id),
            pattern!(fragment, [{
                projection @ schema::source_projection::projects_to: ?block
            }])
        )
        .next()
        .map(|(block,)| block)
        .expect("projection names one block")
    }

    fn project_blocks(path: &Path) -> Vec<Id> {
        let mut blocks = Vec::new();
        project_path(path, |projected| {
            if projected.record.is_some() {
                blocks.push(projected_block(&projected.fragment));
            }
            Ok(())
        })
        .unwrap();
        blocks
    }

    #[test]
    fn exact_cards_and_semantics_are_recovered_without_a_dom() {
        let first = card("Prompted&nbsp;hello &amp; welcome<br>Attached 1 file.<br>- <a href=\"note%20one.txt\">note.txt</a><br>18 Sept 2025, 12:01:52 CET<br><p>Hi &lt;there&gt;.</p><img src=\"answer.png\">");
        let second =
            card("Created Gemini Canvas titled&nbsp;A thing<br>18 Sept 2025, 12:02:52 CET<br>");
        let html = format!("{PREFIX}{first}{second}{SUFFIX}");
        let bytes = Bytes::from_source(html.clone());
        let cards = scan_outer_cards(&bytes).unwrap();
        assert_eq!(cards.len(), 2);
        assert_eq!(cards[0].as_ref(), first.as_bytes());
        assert_eq!(cards[1].as_ref(), second.as_bytes());

        let parsed = parse_card(cards[0].clone()).unwrap().unwrap();
        assert!(parsed.prompted);
        assert_eq!(parsed.input, "hello & welcome");
        assert_eq!(parsed.output, "Hi <there>.");
        assert_eq!(parsed.input_assets[0].pointer.as_ref(), "note%20one.txt");
        assert_eq!(parsed.output_assets[0].pointer.as_ref(), "answer.png");
        assert!(parsed.timestamp.is_some());
    }

    #[test]
    fn an_asset_file_in_the_takeout_never_changes_a_block() {
        let html = format!(
            "{PREFIX}{}{SUFFIX}",
            card("Prompted&nbsp;hello<br>18 Sept 2025, 12:02:52 CET<br><p>world</p><img src=\"answer.png\">")
        );
        let project = |attachments: &std::collections::BTreeMap<String, Bytes>| {
            let mut union = Fragment::empty();
            let summary = project_bytes(
                "My Activity.html",
                Bytes::from_source(html.clone().into_bytes()),
                attachments,
                |projected| {
                    union += projected.fragment;
                    Ok(())
                },
            )
            .unwrap();
            (summary, union)
        };
        let present = std::collections::BTreeMap::from([(
            "answer.png".to_owned(),
            Bytes::from_source(b"png bytes".to_vec()),
        )]);
        let (resolved_summary, resolved) = project(&present);
        let (_, unresolved) = project(&Default::default());
        assert_eq!(resolved_summary.assets_resolved, 1);
        let blocks = |fragment: &Fragment| -> std::collections::BTreeSet<Id> {
            find!(
                block: Id,
                pattern!(fragment, [{ ?block @ triblespace::core::metadata::tag: &schema::block::KIND }])
            )
            .collect()
        };
        assert_eq!(blocks(&resolved), blocks(&unresolved));
        assert!(!exists!(pattern!(&resolved, [{
            _?fact @ schema::content_fact::asset_size: _?size
        }])));
        assert!(exists!(pattern!(&resolved, [{
            _?fact @ schema::content_fact::resolved_to: _?bytes
        }])));
    }

    #[test]
    fn projects_local_assets_and_keeps_activity_transparent() {
        let temp = TempDir::new().unwrap();
        let activity = temp.path().join("My Activity.html");
        fs::write(temp.path().join("note one.txt"), b"note").unwrap();
        fs::write(temp.path().join("answer.png"), b"png").unwrap();
        let newest = card("Prompted&nbsp;hello<br>18 Sept 2025, 12:02:52 CET<br><p>world</p><img src=\"answer.png\">");
        let oldest = card("Created Gemini Canvas titled&nbsp;A thing<br>18 Sept 2025, 12:01:52 CET<br><a href=\"note%20one.txt\">note</a>");
        fs::write(&activity, format!("{PREFIX}{newest}{oldest}{SUFFIX}")).unwrap();

        let mut emitted = 0usize;
        let summary = project_path(&activity, |_| {
            emitted += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(summary.files_scanned, 1);
        assert_eq!(summary.cards_seen, 2);
        assert_eq!(summary.records_emitted, 3);
        assert_eq!(summary.assets_seen, 2);
        assert_eq!(summary.assets_resolved, 2);
        assert_eq!(summary.fragments_emitted, emitted);
    }

    #[test]
    fn prompted_card_has_only_local_user_to_assistant_causality() {
        let temp = TempDir::new().unwrap();
        let activity = temp.path().join("My Activity.html");
        let prompted =
            card("Prompted&nbsp;question<br>18 Sept 2025, 12:02:52 CET<br><p>answer</p>");
        fs::write(&activity, format!("{PREFIX}{prompted}{SUFFIX}")).unwrap();

        let mut emitted = Vec::new();
        let summary = project_path(&activity, |projected| {
            emitted.push(projected.fragment);
            Ok(())
        })
        .unwrap();
        assert_eq!(summary.records_emitted, 2);

        let user = projected_block(&emitted[0]);
        let assistant = projected_block(&emitted[1]);
        assert!(!exists!(pattern!(&emitted[0], [{
            user @ schema::block::previous: _?previous
        }])));
        assert!(exists!(pattern!(&emitted[1], [{
            assistant @ schema::block::previous: user
        }])));
    }

    #[test]
    fn backfilled_unrelated_card_preserves_existing_block_ids() {
        let temp = TempDir::new().unwrap();
        let activity = temp.path().join("My Activity.html");
        let newest =
            card("Prompted&nbsp;new question<br>18 Sept 2025, 12:03:52 CET<br><p>new answer</p>");
        let existing_oldest =
            card("Prompted&nbsp;old question<br>18 Sept 2025, 12:02:52 CET<br><p>old answer</p>");
        fs::write(
            &activity,
            format!("{PREFIX}{newest}{existing_oldest}{SUFFIX}"),
        )
        .unwrap();
        let baseline: BTreeSet<_> = project_blocks(&activity).into_iter().collect();
        assert_eq!(baseline.len(), 4);

        let backfilled = card(
            "Prompted&nbsp;backfilled question<br>18 Sept 2025, 12:01:52 CET<br><p>backfilled answer</p>",
        );
        fs::write(
            &activity,
            format!("{PREFIX}{newest}{existing_oldest}{backfilled}{SUFFIX}"),
        )
        .unwrap();
        let expanded: BTreeSet<_> = project_blocks(&activity).into_iter().collect();

        assert_eq!(expanded.len(), 6);
        assert!(baseline.is_subset(&expanded));
    }

    #[test]
    fn recognized_card_with_unknown_schema_keeps_its_text_as_an_event() {
        let temp = TempDir::new().unwrap();
        let activity = temp.path().join("My Activity.html");
        let drifted = "<div class=\"outer-cell mdl-cell mdl-cell--12-col mdl-shadow--2dp\"><div class=\"mdl-grid\"><div class=\"header-cell mdl-cell mdl-cell--12-col\"><p>Gemini Apps<br></p></div><section class=\"future-content-layout\">Prompted&nbsp;not yet understood</section></div></div>";
        fs::write(&activity, format!("{PREFIX}{drifted}{SUFFIX}")).unwrap();

        let mut emitted = Vec::new();
        let summary = project_path(&activity, |projected| {
            emitted.push(projected.fragment);
            Ok(())
        })
        .unwrap();

        assert_eq!(summary.files_scanned, 1);
        assert_eq!(summary.cards_seen, 1);
        assert_eq!(summary.records_emitted, 1);
        assert_eq!(summary.stats.contentless_records, 0);
        assert_eq!(emitted.len(), 1, "the node alone: no path is kept");

        let block = projected_block(&emitted[0]);
        assert!(exists!(pattern!(&emitted[0], [
            { block @ schema::block::holds: _?fact },
            { _?fact @ schema::content_fact::modality: &schema::content_fact::modality::EVENT },
        ])));
    }

    #[test]
    fn malformed_source_timestamp_is_untimed() {
        let temp = TempDir::new().unwrap();
        let activity = temp.path().join("My Activity.html");
        let malformed =
            card("Prompted&nbsp;question<br>31 Feb 2025, 12:02:52 CET<br><p>answer</p>");
        assert!(parse_activity_timestamp("31 Feb 2025, 12:02:52 CET").is_none());
        fs::write(&activity, format!("{PREFIX}{malformed}{SUFFIX}")).unwrap();

        let mut emitted = Vec::new();
        let summary = project_path(&activity, |projected| {
            emitted.push(projected.fragment);
            Ok(())
        })
        .unwrap();

        assert_eq!(summary.cards_seen, 1);
        assert_eq!(summary.records_emitted, 1);
        assert_eq!(summary.stats.content_parts, 1);
        // The receipt alone: no path is kept.
        assert_eq!(emitted.len(), 1);

        let block = projected_block(&emitted[0]);
        assert!(!exists!(pattern!(&emitted[0], [{
            block @ schema::block::timestamp: _?timestamp
        }])));
    }

    #[test]
    #[ignore = "set GEMINI_TAKEOUT_FIXTURE to smoke-test a private export"]
    fn private_takeout_fixture_smoke_test() {
        let path = PathBuf::from(
            std::env::var_os("GEMINI_TAKEOUT_FIXTURE")
                .expect("GEMINI_TAKEOUT_FIXTURE must name My Activity.html"),
        );
        let summary = project_path(&path, |_| Ok(())).unwrap();
        eprintln!("{summary:#?}");
        assert!(summary.cards_seen > 0);
        assert_eq!(summary.fragments_emitted, summary.records_emitted);
    }

    #[test]
    fn a_markup_only_change_reuses_every_identity_commit() {
        use triblespace::core::blob::encodings::simplearchive::SimpleArchive;
        use triblespace::core::metadata;
        use triblespace::core::repo::BlobStoreGet;
        use triblespace::prelude::inlineencodings::Handle;
        let cards: String = (0..40)
            .map(|index| {
                card(&format!(
                    "Prompted&nbsp;question {index}<br>18 Sept 2025, 12:{:02}:52 CET<br><p>answer {index}</p>",
                    index
                ))
            })
            .collect();
        let a = format!("{PREFIX}{cards}{SUFFIX}");
        let b = a.replace("<p>Gemini Apps<br></p>", "<p>Gemini Apps</p>");
        assert_ne!(a, b);
        let directory = TempDir::new().unwrap();
        let pile = directory.path().join("archive.pile");
        let key = directory.path().join("archive.key");
        fs::File::create(&pile).unwrap();
        crate::storage::initialize_signer(&pile, Some(&key)).unwrap();
        let node_commits = |pile: &Path| -> BTreeSet<[u8; 32]> {
            let mut store = crate::storage::open_pile_strict(pile).unwrap();
            let snapshot = store.snapshot().unwrap();
            let out = crate::storage::discovered_records(&snapshot)
                .unwrap()
                .commits()
                .iter()
                .map(|commit| commit.data())
                .filter(|data| {
                    let facts: TribleSet = snapshot
                        .get::<TribleSet, SimpleArchive>(Handle::from_hash(*data))
                        .unwrap();
                    exists!(pattern!(&facts, [{ _?block @ metadata::tag: &schema::block::KIND }]))
                })
                .map(|data| data.raw)
                .collect();
            drop(snapshot);
            store.close().unwrap();
            out
        };
        let all_commits = |pile: &Path| -> BTreeSet<([u8; 32], [u8; 32])> {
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
        };
        let mut all = Vec::new();
        let mut seen = Vec::new();
        let mut blocks = Vec::new();
        for html in [&a, &b] {
            let mut ids = BTreeSet::new();
            let mut writer =
                crate::archive_collection::ArchiveImportWriter::open(&pile, Some(&key)).unwrap();
            writer.set_piece_bits(3);
            project_bytes(
                "My Activity.html",
                Bytes::from_source(html.clone()),
                &std::collections::BTreeMap::new(),
                |projected| {
                    if projected.record.is_some() {
                        ids.insert(projected_block(&projected.fragment));
                    }
                    writer.stage(projected.fragment, projected.identity)
                },
            )
            .unwrap();
            writer.commit_unit().unwrap();
            writer.close(Ok(())).unwrap();
            seen.push(node_commits(&pile));
            all.push(all_commits(&pile));
            blocks.push(ids);
        }
        assert!(blocks[0].len() >= 40, "at least one node per card");
        assert_eq!(blocks[0], blocks[1], "the same nodes");
        let added = seen[1].difference(&seen[0]).count();
        assert_eq!(added, 0, "the same nodes cut into new pieces");
        // Markup carries no annotation either: the whole re-import is the
        // same COMMITs. The two-COMMIT split is not needed for this case.
        assert_eq!(all[1], all[0], "a markup change altered an annotation");
    }

    /// Two cards that open with the same prompt project the same first node.
    /// The order between them is decided by the rest of their content, not
    /// by where the page put them.
    #[test]
    fn cards_with_the_same_prompt_emit_in_content_order() {
        let first =
            card("Prompted&nbsp;same question<br>18 Sept 2025, 12:01:52 CET<br><p>one answer</p>");
        let second = card(
            "Prompted&nbsp;same question<br>18 Sept 2025, 12:02:52 CET<br><p>another answer</p>",
        );
        // Each fragment as the digest of its facts: the two prompt receipts
        // share their node and differ in their annotations (the card times).
        let order = |html: String| -> Vec<[u8; 32]> {
            use triblespace::core::blob::encodings::simplearchive::SimpleArchive;
            use triblespace::core::blob::{Blob, IntoBlob};
            let mut fragments = Vec::new();
            project_bytes(
                "My Activity.html",
                Bytes::from_source(html.into_bytes()),
                &std::collections::BTreeMap::new(),
                |projected| {
                    let blob: Blob<SimpleArchive> = projected.fragment.facts().clone().to_blob();
                    fragments.push(blob.get_handle().raw);
                    Ok(())
                },
            )
            .unwrap();
            fragments
        };
        let forward = order(format!("{PREFIX}{first}{second}{SUFFIX}"));
        let backward = order(format!("{PREFIX}{second}{first}{SUFFIX}"));
        assert!(forward.len() >= 4, "{}", forward.len());
        assert_eq!(forward, backward);
    }

    /// Two cards with the same prompt in the same second project the same
    /// prompt node with the same receipt: their records emit the same facts.
    /// They are emitted once and release both answers together, so the page
    /// order of the two cards changes nothing: not the emitted sequence, and
    /// so not one COMMIT. Many prompt and answer texts are tried, because
    /// whether a position-based order would show depends on how the answer
    /// nodes' ids compare with the prompt's.
    #[test]
    fn same_second_same_prompt_cards_publish_the_same_commits_in_either_order() {
        use triblespace::core::blob::encodings::simplearchive::SimpleArchive;
        use triblespace::core::blob::{Blob, IntoBlob};
        let emitted = |html: String| -> Vec<(Fragment, crate::blockdag::Identity)> {
            let mut out = Vec::new();
            project_bytes(
                "My Activity.html",
                Bytes::from_source(html.into_bytes()),
                &std::collections::BTreeMap::new(),
                |projected| {
                    out.push((projected.fragment, projected.identity));
                    Ok(())
                },
            )
            .unwrap();
            out
        };
        let digests = |sequence: &[(Fragment, crate::blockdag::Identity)]| -> Vec<[u8; 32]> {
            sequence
                .iter()
                .map(|(fragment, _)| {
                    let blob: Blob<SimpleArchive> = fragment.facts().clone().to_blob();
                    blob.get_handle().raw
                })
                .collect()
        };
        let trailing = |node: Id| {
            let raw: [u8; 16] = node.into();
            u128::from_be_bytes(raw).trailing_zeros()
        };
        let directory = TempDir::new().unwrap();
        let commits = |name: String, sequence: Vec<(Fragment, crate::blockdag::Identity)>| {
            let pile = directory.path().join(format!("{name}.pile"));
            let key = directory.path().join(format!("{name}.key"));
            fs::File::create(&pile).unwrap();
            crate::storage::initialize_signer(&pile, Some(&key)).unwrap();
            let mut writer =
                crate::archive_collection::ArchiveImportWriter::open(&pile, Some(&key)).unwrap();
            writer.set_piece_bits(1);
            for (fragment, identity) in sequence {
                writer.stage(fragment, identity).unwrap();
            }
            let (_, publication) = writer.finish(Ok(())).unwrap();
            publication
                .commits
                .iter()
                .map(|commit| commit.data().raw)
                .collect::<BTreeSet<_>>()
        };
        let mut piece_checks = 0usize;
        for j in 0..8 {
            for i in 0..8 {
                let first = card(&format!(
                    "Prompted&nbsp;same question {j}<br>18 Sept 2025, 12:01:52 CET<br><p>answer A{i}</p>"
                ));
                let second = card(&format!(
                    "Prompted&nbsp;same question {j}<br>18 Sept 2025, 12:01:52 CET<br><p>answer B{i}</p>"
                ));
                let forward = emitted(format!("{PREFIX}{first}{second}{SUFFIX}"));
                let backward = emitted(format!("{PREFIX}{second}{first}{SUFFIX}"));
                assert!(forward.len() >= 3, "{}", forward.len());
                assert_eq!(digests(&forward), digests(&backward), "j={j} i={i}");
                // Where the prompt node ends a piece at one bit and no answer
                // does, compare the COMMITs too.
                let prompt = forward[0].1.nodes()[0];
                let answers_end = forward
                    .iter()
                    .flat_map(|(_, identity)| identity.nodes().iter().copied())
                    .any(|node| node != prompt && trailing(node) >= 1);
                if piece_checks < 2 && trailing(prompt) >= 1 && !answers_end {
                    piece_checks += 1;
                    assert_eq!(
                        commits(format!("forward-{j}-{i}"), forward),
                        commits(format!("backward-{j}-{i}"), backward),
                        "j={j} i={i}"
                    );
                }
            }
        }
        assert!(piece_checks > 0, "no pair exercised the COMMIT check");
    }

    /// The summary counts the nodes emitted: a collapsed tie counts once.
    #[test]
    fn a_collapsed_tie_counts_once_in_the_summary() {
        let first =
            card("Prompted&nbsp;same question<br>18 Sept 2025, 12:01:52 CET<br><p>one answer</p>");
        let second = card(
            "Prompted&nbsp;same question<br>18 Sept 2025, 12:01:52 CET<br><p>another answer</p>",
        );
        let mut emitted = 0usize;
        let summary = project_bytes(
            "My Activity.html",
            Bytes::from_source(format!("{PREFIX}{first}{second}{SUFFIX}").into_bytes()),
            &std::collections::BTreeMap::new(),
            |projected| {
                if projected.record.is_some() {
                    emitted += 1;
                }
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(emitted, 3, "the shared prompt and two answers");
        assert_eq!(summary.stats.projections_emitted, emitted);
        assert_eq!(summary.stats.content_parts, emitted);
    }

    fn ai_mode_card(body: &str) -> String {
        format!(
            "<div class=\"outer-cell mdl-cell mdl-cell--12-col mdl-shadow--2dp\"><div class=\"mdl-grid\"><div class=\"header-cell mdl-cell mdl-cell--12-col\"><p class=\"mdl-typography--title\">AI Mode<br></p></div><div class=\"content-cell mdl-cell mdl-cell--6-col mdl-typography--body-1\">{body}</div><div class=\"content-cell mdl-cell mdl-cell--6-col mdl-typography--body-1 mdl-typography--text-right\"></div></div></div>"
        )
    }

    fn assistant_card(body: &str) -> String {
        format!(
            "<div class=\"outer-cell mdl-cell mdl-cell--12-col mdl-shadow--2dp\"><div class=\"mdl-grid\"><div class=\"header-cell mdl-cell mdl-cell--12-col\"><p class=\"mdl-typography--title\">Assistant<br></p></div><div class=\"content-cell mdl-cell mdl-cell--6-col mdl-typography--body-1\">{body}</div><div class=\"content-cell mdl-cell mdl-cell--6-col mdl-typography--body-1 mdl-typography--text-right\"></div></div></div>"
        )
    }

    #[test]
    fn ai_mode_multi_turn_chains_roles_tables_and_non_br_headings() {
        let multi = ai_mode_card(
            "Searched for&nbsp;<a href=\"https://www.google.com/?udm=50\">first prompt</a><br>30 Dec 2026, 03:34:29 CET<br>\
             <p><strong>Your prompt:</strong><br>\nfirst prompt</p>\n\
             <p><strong>Search&#39;s response:</strong><br>\nReply with a table and plain response: mention.</p>\n\
             <table><thead><tr><th>Concept</th><th>Core Idea</th><th>Example (Water)</th></tr></thead>\
             <tbody><tr><td><strong>Modo Hoc</strong></td><td>Raw parts</td><td>Just atoms</td></tr></tbody></table>\n\
             <p><strong>Your prompt:</strong></p>\n<ol><li><p>ordered item prompt</p></li></ol>\n\
             <p><strong>Your prompt:</strong><br>\nconsecutive follow-up prompt</p>\n\
             <p><strong>Search&#39;s response:</strong><br>\nfinal reply</p>\n<pre><code>    indented\n        deeper\n</code></pre>",
        );
        let activity_only = ai_mode_card("Used&nbsp;AI Mode<br>4 Dec 2026, 02:06:07 CET<br>");
        let legacy_assistant =
            assistant_card("Said&nbsp;set a timer<br>12 Jan 2017, 08:00:00 CET<br>");

        let html = format!("{PREFIX}{multi}{activity_only}{legacy_assistant}{SUFFIX}");
        let mut emitted = Vec::new();
        let summary = project_bytes(
            "Takeout/My Activity/AI Mode/My Activity.html",
            Bytes::from_source(html.into_bytes()),
            &std::collections::BTreeMap::new(),
            |projected| {
                emitted.push(projected);
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(summary.cards_seen, 2, "Assistant card must be ignored");
        assert_eq!(summary.records_emitted, 6, "1 activity + 5 chained turns");
        assert_eq!(emitted.len(), 6);

        // Verify parsed turns directly on the multi-turn card:
        let raw_multi = Bytes::from_source(multi.into_bytes());
        let parsed = parse_ai_mode_card(raw_multi).unwrap().unwrap();
        assert_eq!(parsed.turns.len(), 5);
        assert_eq!(
            parsed.turns.iter().map(|t| t.role).collect::<Vec<_>>(),
            vec![
                AiModeRole::User,
                AiModeRole::Assistant,
                AiModeRole::User,
                AiModeRole::User,
                AiModeRole::Assistant,
            ]
        );
        assert_eq!(parsed.turns[0].text, "first prompt");
        assert!(parsed.turns[1]
            .text
            .contains("Concept | Core Idea | Example (Water)"));
        assert!(parsed.turns[1]
            .text
            .contains("Modo Hoc | Raw parts | Just atoms"));
        assert_eq!(parsed.turns[2].text, "ordered item prompt");
        assert_eq!(parsed.turns[3].text, "consecutive follow-up prompt");
        assert_eq!(
            parsed.turns[4].text,
            "final reply\n    indented\n        deeper"
        );

        // Verify sequential predecessor chain across the 5 multi-turn blocks:
        let chain_blocks: Vec<Id> = emitted
            .iter()
            .filter(|p| {
                exists!(pattern!(&p.fragment, [
                    { _?b @ schema::block::holds: _?f },
                    { _?f @ schema::content_fact::modality: &schema::content_fact::modality::TEXT },
                ]))
            })
            .map(|p| projected_block(&p.fragment))
            .collect();
        assert_eq!(chain_blocks.len(), 5);
        // Exactly one root (no previous) and 4 linked children forming a path of length 5.
        let mut predecessors = HashMap::<Id, Id>::new();
        for p in &emitted {
            let block = projected_block(&p.fragment);
            for (prev,) in find!(
                (prev: Id),
                pattern!(&p.fragment, [{ block @ schema::block::previous: ?prev }])
            ) {
                predecessors.insert(block, prev);
            }
        }
        let mut roots = 0usize;
        for &b in &chain_blocks {
            if !predecessors.contains_key(&b) {
                roots += 1;
            }
        }
        assert_eq!(roots, 1, "single root for one AI Mode thread");
        assert_eq!(predecessors.len(), 4, "4 predecessor edges across 5 turns");
    }

    #[test]
    fn gemini_apps_tables_remain_byte_unchanged() {
        let legacy = card(
            "Prompted&nbsp;show table<br>18 Sept 2025, 12:02:52 CET<br><table><tr><th>A</th><th>B</th></tr></table>",
        );
        let parsed = parse_card(Bytes::from_source(legacy.into_bytes()))
            .unwrap()
            .unwrap();
        assert_eq!(
            parsed.output, "AB",
            "Gemini Apps render_cell stays unchanged"
        );
    }
}
