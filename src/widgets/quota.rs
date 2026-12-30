//! Recorded quota in the same frozen workspace view as the other Data cards.

use std::collections::{BTreeMap, BTreeSet};

use egui::{Align2, Pos2, Rect, Sense, Stroke, TextStyle, Ui};
use GORBIE::dataflow::ComputedState;
use GORBIE::prelude::CardCtx;

use crate::quota::history::rows_in_range;
use triblespace::core::{metadata, repo::BlobStoreGet};
use triblespace::prelude::*;

use crate::quota::render::{
    format_age, format_percent, format_span, format_window, gap_words, outlook_summary,
    remaining_percent, round_tenth,
};
use crate::quota::{
    outlook, reading_values, tai_ns_to_unix, unix_to_tai_ns, GroupKey, Outlook, Pace,
    PACE_MARGIN_POINTS, STALE_AFTER_SECONDS,
};
use crate::widgets::{DatasetRevision, DatasetView, SourceKey, WidgetContext};

const SECOND: i128 = 1_000_000_000;
const DAY: i64 = 86_400;
const MAX_ROWS: usize = 8_192;
const MAX_VALUES: usize = 16_384;
const MAX_VALUES_PER_READING: usize = 64;
const MAX_ALLOWANCES: usize = 256;
const PAGE_SIZE: usize = 8;
const MAX_LABEL_BYTES: usize = 128;
const RANGES: [(i64, &str); 4] = [
    (3_600, "1h"),
    (DAY, "24h"),
    (7 * DAY, "7d"),
    (30 * DAY, "30d"),
];
const SECTION: &str = "Quota";

pub struct QuotaViewer {
    range: usize,
    allowance_page: usize,
    selected: Option<GroupKey>,
    inspected_at: Option<i128>,
    reading_page: usize,
    result: ComputedState<Option<(ViewKey, Projection)>>,
}

impl Default for QuotaViewer {
    fn default() -> Self {
        Self {
            range: 2,
            allowance_page: 0,
            selected: None,
            inspected_at: None,
            reading_page: 0,
            result: ComputedState::default(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ViewKey {
    dataset: DatasetRevision,
    range: usize,
    minute: i64,
}

enum Projection {
    Ready(History),
    TooManyReadings,
    Unavailable,
}

struct History {
    since: i128,
    until: i128,
    allowances: Vec<Allowance>,
}

struct Allowance {
    key: GroupKey,
    /// The full display label: provider, account alias, window and bucket.
    label: String,
    /// Provider, window and bucket: what the row and the chart are headed by.
    title: String,
    /// The account alias, shown once, beside the row's title.
    account: String,
    readings: Vec<Reading>,
}

struct Reading {
    at: i128,
    used: Vec<f64>,
    resets: Vec<i128>,
}

impl Reading {
    fn age(&self, now: i128) -> i64 {
        i64::try_from(now.saturating_sub(self.at) / SECOND).unwrap_or(i64::MAX)
    }

    fn stale(&self, now: i128) -> bool {
        self.age(now) > STALE_AFTER_SECONDS
    }

    fn amount(&self) -> String {
        match self.used.as_slice() {
            [] => "Usage unavailable".into(),
            [used] if valid_usage(*used) => {
                format!("{} remaining", format_percent(remaining_percent(*used)))
            }
            [..] => "See reported usage values".into(),
        }
    }

    fn status(&self, now: i128) -> String {
        let age = self.age(now);
        let reset = match self.resets.as_slice() {
            [reset] if now >= *reset => "reset since reading".into(),
            [reset] => format!(
                "resets in {} ({} UTC)",
                format_span(i64::try_from(reset.saturating_sub(now) / SECOND).unwrap_or(i64::MAX)),
                utc(*reset, "%a %d %b %H:%M"),
            ),
            [] => "reset time unavailable".into(),
            _ => "multiple reported reset times".into(),
        };
        let stale = if self.stale(now) { " · stale" } else { "" };
        format!("{reset} · read {} ago{stale}", format_age(age))
    }
}

fn valid_usage(used: f64) -> bool {
    used.is_finite() && used >= 0.0
}

// Only this bounded presentation is retained. Keys, values and times are
// resolved from the selected observation when its revision or window changes.
fn project(view: DatasetView<'_>, now: i128, seconds: i64) -> Projection {
    let until = tai_ns_to_unix(now).saturating_add(1);
    let since = until.saturating_sub(seconds);
    let Ok(rows) = rows_in_range(view.facts, since, until) else {
        return Projection::Unavailable;
    };
    // These maps only order the bounded results of this query.
    let mut groups = BTreeMap::<_, Vec<_>>::new();
    let mut remaining_values = MAX_VALUES;
    for (index, row) in rows
        .filter(|row| row.key.window == crate::quota::WEEK_NS)
        .enumerate()
    {
        if index >= MAX_ROWS {
            return Projection::TooManyReadings;
        }
        if row.observed > now {
            continue;
        }
        let (used, resets) = reading_values(view.facts, row.event);
        let limit = remaining_values.min(MAX_VALUES_PER_READING);
        let used = used.take(limit + 1).collect::<Vec<_>>();
        if used.len() > limit {
            return Projection::TooManyReadings;
        }
        let limit = limit - used.len();
        let mut resets = resets.take(limit + 1).collect::<Vec<_>>();
        if resets.len() > limit {
            return Projection::TooManyReadings;
        }
        remaining_values -= used.len() + resets.len();
        resets.sort_unstable();
        groups.entry(row.key).or_default().push((
            row.event,
            Reading {
                at: row.observed,
                used,
                resets,
            },
        ));
        if groups.len() > MAX_ALLOWANCES {
            return Projection::TooManyReadings;
        }
    }
    let mut allowances = groups
        .into_iter()
        .map(|(key, mut rows)| {
            // Same total order as Quota's latest reading.
            rows.sort_by_key(|(event, reading)| (reading.at, *event));
            let parts = allowance_parts(view, key);
            Allowance {
                key,
                label: parts.label(),
                title: parts.title(),
                account: format!("Account {}", parts.account),
                readings: rows.into_iter().map(|(_, reading)| reading).collect(),
            }
        })
        .collect::<Vec<_>>();
    allowances.sort_by(|a, b| a.label.cmp(&b.label));
    Projection::Ready(History {
        since: unix_to_tai_ns(since),
        until: now,
        allowances,
    })
}

struct LabelParts {
    provider: String,
    account: String,
    window: String,
    bucket: String,
}

impl LabelParts {
    fn label(&self) -> String {
        format!(
            "{} · Account {} · {} · {}",
            self.provider, self.account, self.window, self.bucket
        )
    }

    fn title(&self) -> String {
        format!("{} · {} · {}", self.provider, self.window, self.bucket)
    }
}

#[cfg(test)]
fn allowance_label(view: DatasetView<'_>, key: GroupKey) -> String {
    allowance_parts(view, key).label()
}

fn allowance_parts(view: DatasetView<'_>, key: GroupKey) -> LabelParts {
    let provider = key.provider;
    let name = crate::quota::known_provider_name(key.provider)
        .map(str::to_owned)
        .or_else(|| {
            find!(
                name: crate::quota::TextHandle,
                pattern!(view.facts, [{ provider @ metadata::name: ?name }])
            )
            .next()
            .and_then(|handle| display_text(view.reader, handle))
        });
    let provider = match name.as_deref() {
        Some("claude") => "Claude".into(),
        Some("codex") => "Codex".into(),
        Some("gemini") => "Gemini".into(),
        Some(name) => name.to_owned(),
        None => format!("Provider {}", &format!("{:x}", key.provider)[..8]),
    };
    // A display alias derived from the handle, never the account text or
    // a prefix of what the writer supplied. Stable across ranges and windows.
    let account = blake3::derive_key("Faculties Quota display account v1", &key.account.raw);
    let account = hex::encode_upper(&account[..5]);
    let window = if key.window % SECOND == 0 {
        i64::try_from(key.window / SECOND)
            .map(format_window)
            .unwrap_or_else(|_| format!("{}s", key.window / SECOND))
    } else {
        format!("{}ns", key.window)
    };
    let bucket = match key.bucket {
        Some(handle) => display_text(view.reader, handle).unwrap_or_else(|| {
            format!("bucket {} label unavailable", hex::encode(&handle.raw[..5]))
        }),
        None => "No bucket".into(),
    };
    LabelParts {
        provider,
        account,
        window,
        bucket,
    }
}

// Read from the already-selected snapshot, not an acquiring reader. Inspect
// byte length before UTF-8 validation or String allocation. Oversized labels
// remain distinguishable without decoding/copying their text; GroupKey
// continues to retain the full native handle, never this display alias.
// The store still validates content identity on get: this is a bound on
// display decoding/allocation/layout, not a new bound on storage validation.
fn display_text(reader: &impl BlobStoreGet, handle: crate::quota::TextHandle) -> Option<String> {
    let blob: Blob<blobencodings::UTF8String> = reader.get(handle).ok()?;
    if blob.bytes.len() > MAX_LABEL_BYTES {
        return Some(format!("long label [{}]", hex::encode(&handle.raw[..5])));
    }
    std::str::from_utf8(&blob.bytes).ok().map(str::to_owned)
}

impl QuotaViewer {
    pub fn render(&mut self, ctx: &mut CardCtx<'_>, sources: WidgetContext<'_>) {
        ctx.section(SECTION, |ctx| {
            ctx.with_padding(12, |ctx| self.show(ctx.ui_mut(), sources));
        });
    }

    fn show(&mut self, ui: &mut Ui, sources: WidgetContext<'_>) {
        let Some(dataset) = sources.owned_dataset(SourceKey::Quota) else {
            ui.label(if sources.missing_route(SourceKey::Quota) {
                "Quota route missing from this workspace."
            } else {
                "Quota collection unavailable."
            });
            return;
        };
        let Ok(now) = crate::clock::tai_nanoseconds_now() else {
            ui.label("Current time unavailable.");
            return;
        };
        // A read that could not load every foundation still shows what is
        // here, and says what it omits.
        let notes = sources.notes(SourceKey::Quota);
        for note in notes {
            ui.small(format!("Showing what is here: {note}"));
        }
        ui.horizontal(|ui| {
            ui.label("Weekly quota history");
            for (index, (_, label)) in RANGES.iter().enumerate() {
                if ui
                    .selectable_value(&mut self.range, index, *label)
                    .changed()
                {
                    self.allowance_page = 0;
                    self.inspected_at = None;
                    self.reading_page = 0;
                }
            }
        });

        let key = ViewKey {
            dataset: sources
                .revision(SourceKey::Quota)
                .expect("owned dataset has a revision"),
            range: self.range,
            minute: tai_ns_to_unix(now).div_euclid(60),
        };
        let result = GORBIE::widgets::load_auto(
            ui,
            &mut self.result,
            |value| value.as_ref().is_none_or(|(cached, _)| *cached != key),
            move || {
                let result = match dataset.view() {
                    Ok(view) => project(view, now, RANGES[key.range].0),
                    Err(_) => Projection::Unavailable,
                };
                Some((key, result))
            },
        );
        match result.as_ref().filter(|(cached, _)| *cached == key) {
            Some((_, Projection::Ready(history))) if history.allowances.is_empty() => {
                ui.label(empty_range_message(notes));
            }
            Some((_, Projection::Ready(history))) => draw_history(
                ui,
                history,
                now,
                &mut self.selected,
                &mut self.allowance_page,
                &mut self.inspected_at,
                &mut self.reading_page,
            ),
            Some((_, Projection::TooManyReadings)) => {
                ui.label("Quota history exceeds the display limit. Try a shorter range.");
            }
            Some((_, Projection::Unavailable)) => {
                ui.label("Quota history unavailable.");
            }
            None => {
                ui.label("Loading quota history…");
            }
        }
    }
}

/// An empty range over a complete read is empty; over a partial one it is
/// only empty here.
fn empty_range_message(notes: &[String]) -> &'static str {
    if notes.is_empty() {
        "No weekly quota observations in this range."
    } else {
        "No weekly quota observations here in this range; some could not be loaded."
    }
}

fn draw_history(
    ui: &mut Ui,
    history: &History,
    now: i128,
    selected: &mut Option<GroupKey>,
    allowance_page: &mut usize,
    inspected_at: &mut Option<i128>,
    reading_page: &mut usize,
) {
    let allowances = &history.allowances;
    if !allowances
        .iter()
        .any(|allowance| Some(allowance.key) == *selected)
    {
        *selected = Some(allowances[0].key);
        *inspected_at = None;
        *reading_page = 0;
    }
    ui.small("Latest reading of each allowance in the selected range");
    for allowance in paged(ui, allowances, allowance_page) {
        ui.add_space(6.0);
        if draw_allowance(ui, allowance, now, *selected == Some(allowance.key)) {
            *selected = Some(allowance.key);
            *inspected_at = None;
            *reading_page = 0;
        }
    }
    let allowance = allowances
        .iter()
        .find(|entry| Some(entry.key) == *selected)
        .expect("selection resolves to an allowance");
    ui.add_space(6.0);
    ui.separator();
    ui.label(format!("History · {}", allowance.title));
    ui.small(
        "Remaining allowance · UTC · Blank periods have no readings · \
         Ticks mark resets · Dashed: even spending to each reset; points below it spent faster",
    );
    let latest = allowance
        .readings
        .last()
        .expect("one or more observations in an allowance")
        .at;
    let at = inspected_at.unwrap_or(latest);
    let at = if allowance.readings.iter().any(|reading| reading.at == at) {
        at
    } else {
        latest
    };
    let clicked = draw_chart(ui, history, &allowance.readings, allowance.key.window, at);
    let earlier = allowance
        .readings
        .iter()
        .rev()
        .find(|reading| reading.at < at);
    let later = allowance.readings.iter().find(|reading| reading.at > at);
    let mut chosen = clicked.unwrap_or(at);
    // Wrapped, so at narrow widths a part that would pass the panel's edge
    // moves to the next line instead; the time moves whole.
    ui.horizontal_wrapped(|ui| {
        if ui
            .add_enabled(earlier.is_some(), egui::Button::new("Earlier reading"))
            .clicked()
        {
            chosen = earlier.expect("enabled").at;
        }
        ui.add(egui::Label::new(utc(chosen, "%d %b %Y %H:%M:%S")).extend());
        if ui
            .add_enabled(later.is_some(), egui::Button::new("Later reading"))
            .clicked()
        {
            chosen = later.expect("enabled").at;
        }
    });
    if chosen != at {
        *inspected_at = Some(chosen);
        *reading_page = 0;
    }
    let first = allowance
        .readings
        .partition_point(|reading| reading.at < chosen);
    let end = allowance
        .readings
        .partition_point(|reading| reading.at <= chosen);
    for reading in paged(ui, &allowance.readings[first..end], reading_page) {
        let used = if reading.used.is_empty() {
            "Usage unavailable".into()
        } else {
            reading
                .used
                .iter()
                .map(|used| {
                    if valid_usage(*used) && *used > 100.0 {
                        format!(
                            "{used}% used · 0% remaining · {} over",
                            format_percent(*used - 100.0)
                        )
                    } else {
                        format!("{used}% used")
                    }
                })
                .collect::<Vec<_>>()
                .join(" / ")
        };
        let resets = if reading.resets.is_empty() {
            "Reset time unavailable".into()
        } else {
            let times = reading
                .resets
                .iter()
                .map(|at| utc(*at, "%d %b %H:%M:%S"))
                .collect::<Vec<_>>()
                .join(" / ");
            format!("Reported reset {times}")
        };
        ui.small(format!("{used}  ·  {resets}"));
    }
}

/// One allowance: its title and account once, the remaining quota as the
/// largest figure, a strip comparing used with elapsed at the latest
/// reading, the same comparison in words, and the reset and reading age in
/// small type. Returns whether the title was clicked to select it for the
/// history below.
fn draw_allowance(ui: &mut Ui, allowance: &Allowance, now: i128, selected: bool) -> bool {
    let latest = allowance
        .readings
        .last()
        .expect("one or more observations in an allowance");
    let clicked = ui
        .horizontal_wrapped(|ui| {
            let clicked = ui
                .selectable_label(selected, egui::RichText::new(&allowance.title).strong())
                .clicked();
            // One unit: at narrow widths it moves to the next line whole.
            ui.add(egui::Label::new(egui::RichText::new(&allowance.account).weak()).extend());
            clicked
        })
        .inner;
    // One comparison: the reading's usage against the share of the window
    // elapsed when it was read. Freshness and the reset are judged at now.
    let verdict = outlook(
        now,
        latest.at,
        &latest.used,
        &latest.resets,
        allowance.key.window,
    );
    let strip = match verdict {
        Outlook::Running {
            pace,
            used,
            elapsed,
            ..
        } => Some((used, elapsed, pace)),
        Outlook::UsedUp { used, elapsed, .. } => {
            let over = used - elapsed > PACE_MARGIN_POINTS;
            Some((used, elapsed, if over { Pace::Over } else { Pace::On }))
        }
        Outlook::Unknown(_) | Outlook::Reset => None,
    };
    let readout = |ui: &mut Ui| match latest.used.as_slice() {
        // The readout keeps its one ink: a recoloured LCD would make over
        // and under pace a red/green pair. It counts what is left; the
        // strip counts what is used.
        [used] if valid_usage(*used) => {
            GORBIE::widgets::lcd_readout(
                ui,
                &format!("{} left", format_percent(remaining_percent(*used))),
                None,
            );
        }
        _ => {
            ui.label(latest.amount());
        }
    };
    match strip {
        // Wide: the readout and the strip share a row. Compact: the strip
        // takes its own row, so its labels keep their room.
        Some((used, elapsed, pace)) if ui.available_width() >= WIDE_ROW => {
            ui.horizontal(|ui| {
                readout(ui);
                pace_strip(ui, used, elapsed, pace);
            });
        }
        Some((used, elapsed, pace)) => {
            readout(ui);
            pace_strip(ui, used, elapsed, pace);
        }
        None => readout(ui),
    }
    ui.label(outlook_summary(&verdict, &utc(latest.at, "%H:%M UTC")));
    ui.small(egui::RichText::new(latest.status(now)).weak());
    clicked
}

/// Below this width the readout and the strip stack.
const WIDE_ROW: f32 = 520.0;
const TRACK_HEIGHT: f32 = 12.0;
const LABEL_PAD: f32 = 3.0;
const LABEL_GAP: f32 = 8.0;

/// Used and elapsed on one 0-100% scale, each a labelled mark, with the gap
/// between them bracketed and named in percentage points. Direction never
/// rests on hue alone: over even pace the used fill runs past the elapsed
/// mark (in the accent beyond the Quota faculty's pace margin); under it the
/// unspent share up to the mark is an outlined, empty span; the bracket's
/// arrow points from even pace to usage, and its label says "over" or
/// "under".
fn pace_strip(ui: &mut Ui, used: f64, elapsed: f64, pace: Pace) -> egui::Response {
    let font = TextStyle::Small.resolve(ui.style());
    let text_height = ui.fonts_mut(|fonts| fonts.row_height(&font));
    let height = text_height + 4.0 + TRACK_HEIGHT + 9.0 + text_height;
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), height), Sense::hover());
    if !ui.is_rect_visible(rect) || rect.width() < 2.0 {
        return response;
    }
    let style = GORBIE::themes::GorbieProgressBarStyle::from(ui.style().as_ref());
    let ink = ui.visuals().text_color();
    let weak = ui.visuals().weak_text_color();
    let accent = GORBIE::themes::button_light_on();
    let painter = ui.painter_at(rect.expand(1.0));
    let track = Rect::from_min_size(
        Pos2::new(rect.left(), rect.top() + text_height + 4.0),
        egui::vec2(rect.width(), TRACK_HEIGHT),
    );
    let fill_area = track.shrink(style.fill_inset.max(1.0));
    let x = |percent: f64| {
        fill_area.left() + fill_area.width() * (percent.clamp(0.0, 100.0) / 100.0) as f32
    };
    let (ux, ex) = (x(used), x(elapsed));
    painter.rect_filled(track, 0.0, style.rail_bg);
    painter.rect_stroke(
        track,
        0.0,
        Stroke::new(1.0, style.outline),
        egui::StrokeKind::Inside,
    );
    let span = |from: f32, to: f32| {
        Rect::from_min_max(
            Pos2::new(from.min(to), fill_area.top()),
            Pos2::new(from.max(to), fill_area.bottom()),
        )
    };
    // The rail is the page's ink, so usage is drawn in the page's paper:
    // it contrasts with the rail in light and dark themes alike.
    let neutral = GORBIE::themes::blend(ui.visuals().panel_fill, style.rail_bg, 0.2);
    if ux > fill_area.left() {
        painter.rect_filled(span(fill_area.left(), ux.min(ex)), 0.0, neutral);
    }
    if ux > ex {
        // Usage past even pace: the accent only outside the margin.
        let over = if pace == Pace::Over { accent } else { neutral };
        painter.rect_filled(span(ex, ux), 0.0, over);
    } else if ex - ux >= 1.0 {
        // Unspent share up to even pace: outlined, never filled.
        painter.rect_stroke(
            span(ux, ex),
            0.0,
            Stroke::new(1.0, neutral),
            egui::StrokeKind::Inside,
        );
    }
    // The marks: used thin, elapsed (even pace) heavier and through the track.
    let marks_top = rect.top() + text_height;
    painter.vline(ux, marks_top..=track.top() + 1.0, Stroke::new(1.0, ink));
    painter.vline(ex, marks_top..=track.bottom() + 2.0, Stroke::new(2.0, ink));
    let used_text = format!("{} used", format_percent(round_tenth(used)));
    let elapsed_text = format!("{} elapsed", format_percent(round_tenth(elapsed)));
    let galley = |text: String, color| painter.layout_no_wrap(text, font.clone(), color);
    let used_galley = galley(used_text, ink);
    let elapsed_galley = galley(elapsed_text, ink);
    // The smaller mark's label sits left of its mark, the other right of
    // its; ties put usage left.
    let used_left = ux <= ex;
    let (left, right) = if used_left {
        ((ux, &used_galley), (ex, &elapsed_galley))
    } else {
        ((ex, &elapsed_galley), (ux, &used_galley))
    };
    let (left_x, right_x) = place_pair(
        left.0,
        left.1.size().x,
        right.0,
        right.1.size().x,
        rect.left(),
        rect.right(),
    );
    painter.galley(Pos2::new(left_x, rect.top()), left.1.clone(), ink);
    painter.galley(Pos2::new(right_x, rect.top()), right.1.clone(), ink);

    // The gap: a bracket from even pace to usage, its arrow at usage.
    let gap = used - elapsed;
    let bracket_y = track.bottom() + 5.0;
    let words = match pace {
        Pace::On if round_tenth(gap) != 0.0 => format!("{} · on pace", gap_words(gap)),
        _ => gap_words(gap),
    };
    if (ux - ex).abs() >= 1.0 {
        let stroke = Stroke::new(1.0, ink);
        painter.hline(ex.min(ux)..=ex.max(ux), bracket_y, stroke);
        painter.vline(ex, bracket_y - 3.0..=bracket_y, stroke);
        let dir = (ux - ex).signum();
        let head = (ux - ex).abs().min(5.0);
        painter.add(egui::Shape::convex_polygon(
            vec![
                Pos2::new(ux, bracket_y),
                Pos2::new(ux - dir * head, bracket_y - 3.0),
                Pos2::new(ux - dir * head, bracket_y + 3.0),
            ],
            ink,
            Stroke::NONE,
        ));
    }
    let gap_galley = galley(words, ink);
    let width = gap_galley.size().x;
    let gap_x = ((ex + ux) / 2.0 - width / 2.0)
        .min(rect.right() - width)
        .max(rect.left());
    let label_y = bracket_y + 4.0;
    let gap_rect = Rect::from_min_size(Pos2::new(gap_x, label_y), gap_galley.size());
    painter.galley(gap_rect.min, gap_galley, ink);
    // The scale's ends, where the gap's label leaves them room.
    for (text, align) in [("0%", Align2::LEFT_TOP), ("100%", Align2::RIGHT_TOP)] {
        let at = if align == Align2::LEFT_TOP {
            Pos2::new(rect.left(), label_y)
        } else {
            Pos2::new(rect.right(), label_y)
        };
        let end = galley(text.to_owned(), weak);
        let end_rect = align.anchor_size(at, end.size());
        if !end_rect
            .expand2(egui::vec2(LABEL_GAP, 0.0))
            .intersects(gap_rect)
        {
            painter.galley(end_rect.min, end, weak);
        }
    }
    response
}

/// Left edges for two labels on one row: the first ends just left of its
/// mark, the second starts just right of its mark, both inside `[min, max]`
/// and at least [`LABEL_GAP`] apart. Near an edge or each other they slide
/// apart in order rather than overlap; only a row too narrow for both can
/// make them touch.
fn place_pair(
    left_mark: f32,
    left_width: f32,
    right_mark: f32,
    right_width: f32,
    min: f32,
    max: f32,
) -> (f32, f32) {
    let mut left = (left_mark - LABEL_PAD - left_width).max(min);
    let mut right = (right_mark + LABEL_PAD).min(max - right_width).max(min);
    if right < left + left_width + LABEL_GAP {
        right = left + left_width + LABEL_GAP;
        if right + right_width > max {
            right = (max - right_width).max(min);
            left = (right - LABEL_GAP - left_width).max(min);
        }
    }
    (left, right)
}

fn paged<'a, T>(ui: &mut Ui, rows: &'a [T], page: &mut usize) -> &'a [T] {
    let pages = rows.len().div_ceil(PAGE_SIZE).max(1);
    *page = (*page).min(pages - 1);
    if pages > 1 {
        ui.horizontal(|ui| {
            if ui
                .add_enabled(*page > 0, egui::Button::new("Previous page"))
                .clicked()
            {
                *page -= 1;
            }
            ui.small(format!("Page {} of {pages}", *page + 1));
            if ui
                .add_enabled(*page + 1 < pages, egui::Button::new("Next page"))
                .clicked()
            {
                *page += 1;
            }
        });
    }
    let start = *page * PAGE_SIZE;
    &rows[start..(start + PAGE_SIZE).min(rows.len())]
}

fn utc(at: i128, format: &str) -> String {
    chrono::DateTime::from_timestamp(tai_ns_to_unix(at), 0)
        .map(|time| time.format(format).to_string())
        .unwrap_or_else(|| "Time unavailable".into())
}

fn draw_chart(
    ui: &mut Ui,
    history: &History,
    readings: &[Reading],
    window: i128,
    selected: i128,
) -> Option<i128> {
    let (response, painter) =
        ui.allocate_painter(egui::vec2(ui.available_width(), 150.0), Sense::click());
    let plot = Rect::from_min_max(
        response.rect.min + egui::vec2(40.0, 8.0),
        response.rect.max - egui::vec2(8.0, 22.0),
    );
    if plot.width() <= 0.0 {
        return None;
    }
    let font = TextStyle::Small.resolve(ui.style());
    let ink = ui.visuals().text_color();
    let grid = Stroke::new(1.0, ui.visuals().widgets.noninteractive.bg_stroke.color);
    let accent = GORBIE::themes::button_light_on();
    let duration = (history.until - history.since).max(1) as f64;
    let x = |at| plot.left() + plot.width() * ((at - history.since) as f64 / duration) as f32;
    let y = |remaining| plot.bottom() - plot.height() * (remaining / 100.0) as f32;
    for remaining in [0.0, 25.0, 50.0, 75.0, 100.0] {
        let y = y(remaining);
        painter.hline(plot.x_range(), y, grid);
        painter.text(
            Pos2::new(plot.left() - 5.0, y),
            Align2::RIGHT_CENTER,
            format!("{remaining}%"),
            font.clone(),
            ink,
        );
    }
    for (at, align) in [
        (history.since, Align2::LEFT_TOP),
        (history.until, Align2::RIGHT_TOP),
    ] {
        painter.text(
            Pos2::new(x(at), plot.bottom() + 6.0),
            align,
            utc(at, "%d %b %H:%M"),
            font.clone(),
            ink,
        );
    }
    let resets = readings
        .iter()
        .flat_map(|reading| {
            reading
                .resets
                .iter()
                .copied()
                .filter(|at| *at >= reading.at)
        })
        .collect::<BTreeSet<_>>();
    // Each reported reset bounds one window. Its even-spending guide runs
    // from 100% remaining at the window's start to 0% at the reset, drawn
    // dashed and only over that window, so no guide or point joins across a
    // reset; the readings stay unjoined points, and a gap stays blank.
    let guide = Stroke::new(1.0_f32, ui.visuals().weak_text_color());
    let clip = |at: i128| at.clamp(history.since, history.until);
    let mut labelled = false;
    for reset in resets.iter().rev() {
        if (history.since..=history.until).contains(reset) {
            painter.vline(
                x(*reset),
                plot.top()..=plot.top() + 8.0,
                Stroke::new(2.0, ink),
            );
        }
        if window <= 0 {
            continue;
        }
        let start = reset.saturating_sub(window);
        let (from, to) = (clip(start), clip(*reset));
        if from >= to {
            continue;
        }
        let even = |at: i128| 100.0 * (*reset - at) as f64 / window as f64;
        let a = Pos2::new(x(from), y(even(from)));
        let b = Pos2::new(x(to), y(even(to)));
        painter.extend(egui::Shape::dashed_line(&[a, b], guide, 4.0, 3.0));
        if !labelled {
            // Label the newest guide once, above its midpoint, where the
            // readings (on or below it when spending keeps pace) leave room.
            painter.text(
                Pos2::new((a.x + b.x) / 2.0, (a.y + b.y) / 2.0) + egui::vec2(4.0, -4.0),
                Align2::LEFT_BOTTOM,
                "even pace",
                font.clone(),
                ui.visuals().weak_text_color(),
            );
            labelled = true;
        }
    }
    let mut plotted = false;
    for reading in readings {
        for used in reading
            .used
            .iter()
            .copied()
            .filter(|used| valid_usage(*used))
        {
            let point = Pos2::new(x(reading.at), y(remaining_percent(used)));
            painter.circle_filled(point, 3.0, accent);
            if reading.at == selected {
                painter.circle_stroke(point, 5.0, Stroke::new(1.0, ink));
            }
            plotted = true;
        }
    }
    if !plotted {
        painter.text(
            plot.center(),
            Align2::CENTER_CENTER,
            "No plottable usage values",
            font,
            ink,
        );
    }
    let hovered = response.hover_pos()?;
    let nearest = readings.iter().min_by(|a, b| {
        (x(a.at) - hovered.x)
            .abs()
            .total_cmp(&(x(b.at) - hovered.x).abs())
    })?;
    let close = plot.expand(5.0).contains(hovered) && (x(nearest.at) - hovered.x).abs() <= 8.0;
    let chosen = (close && response.clicked()).then_some(nearest.at);
    if close {
        response.on_hover_text(format!(
            "{} UTC · Click to inspect",
            utc(nearest.at, "%d %b %H:%M:%S")
        ));
    }
    chosen
}

#[cfg(test)]
mod tests;
