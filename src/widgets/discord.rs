//! Read-only GORBIE-embeddable viewer for the `discord` faculty.
//!
//! Renders the canonical Discord read model ([`discord::select_messages`]):
//! immutable observations selected by official source version, with
//! divergent maximal semantic variants kept visible rather than reduced to an
//! iteration-order winner.
//!
//! The card shows one page of messages at a time, newest first, from every
//! channel or from one. A message is every state of its latest version, and
//! a page never splits one: it holds up to [`PAGE_SIZE`] messages, however
//! many states they have. A page is computed when the dataset revision, the
//! channel or the position changes. That reads the selection over content
//! handles and then only the bodies on the page; between frames the card
//! keeps that page and its counts, nothing else.
//!
//! A channel scope is the canonical one: a state is in a channel when its own
//! channel is that channel. A message with states in several channels shows
//! only the states in scope, under their original conflict numbers, and says
//! how many others it has elsewhere without showing them.
//!
//! ```ignore
//! let mut panel = DiscordViewer::default();
//! panel.render(ctx, discord_ws);
//! ```

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Datelike, TimeZone, Timelike, Utc};
use hifitime::{Duration as HifiDuration, Epoch};

use GORBIE::prelude::CardCtx;
use GORBIE::themes::{blend, colorhash};

use triblespace::core::id::Id;
use triblespace::core::query::TriblePattern;
use triblespace::core::repo::BlobStoreGet;

use crate::discord;
use crate::widgets::storage::{DatasetRevision, DatasetView};

/// Messages on one page. Older ones are reached with the card's own
/// Older and Oldest buttons.
const PAGE_SIZE: usize = 30;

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

fn channel_color(id: Id) -> egui::Color32 {
    colorhash::ral_categorical(id.as_ref())
}

fn author_color(id: Id) -> egui::Color32 {
    colorhash::ral_categorical(id.as_ref())
}

// ── Page ─────────────────────────────────────────────────────────────

/// Where a message stands in the card's order: newest first, and among
/// messages of the same time by anchor. The order is total, so a page
/// boundary never depends on iteration order.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct GroupKey {
    newest: Reverse<i128>,
    anchor: Id,
}

/// What the reader asked to see.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct PageAt {
    /// One channel, or every channel.
    scope: Option<Id>,
    /// `None` follows the newest messages as they arrive. `Some(key)` holds
    /// the page that begins with the first message at or after `key` in the
    /// card's order, so messages that arrive later do not move it.
    from: Option<GroupKey>,
}

impl PageAt {
    /// The newest page of another scope: a position in one scope's order
    /// means nothing in another's.
    fn rescoped(self, scope: Option<Id>) -> Self {
        if scope == self.scope {
            self
        } else {
            Self { scope, from: None }
        }
    }
}

/// One state of a shown message, with its body read.
#[derive(Clone, Debug)]
struct ShownState {
    observation: Id,
    at: DateTime<Utc>,
    author_id: Id,
    author_name: String,
    channel_id: Id,
    channel_label: String,
    /// The message text, or why it could not be read here.
    content: Result<String, String>,
    /// Somebody coming into or leaving a voice channel, when the message is
    /// that notice: shown as the event, never as its (empty) content.
    presence: Option<discord::Presence>,
    variant_index: usize,
    variant_count: usize,
}

/// Every state of one message's latest version that is in scope.
#[derive(Clone, Debug)]
struct ShownMessage {
    anchor: Id,
    states: Vec<ShownState>,
    /// States of the same latest version in other channels: counted, never
    /// shown or read under this scope.
    elsewhere: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ChannelCount {
    id: Id,
    label: String,
    /// Messages with at least one latest state in this channel.
    messages: usize,
}

#[derive(Clone, Debug)]
struct Page {
    at: PageAt,
    messages: Vec<ShownMessage>,
    /// Messages in scope that are newer than this page.
    start: usize,
    /// Messages in scope.
    in_scope: usize,
    in_scope_conflicts: usize,
    total_messages: usize,
    total_conflicts: usize,
    channels: Vec<ChannelCount>,
    /// The position of the next newer page, when there is one: `None` inside
    /// is the newest page itself, which follows new messages again.
    newer: Option<Option<GroupKey>>,
    older: Option<GroupKey>,
    oldest: Option<GroupKey>,
}

impl Page {
    fn end(&self) -> usize {
        self.start + self.messages.len()
    }

    fn state_count(&self) -> usize {
        self.messages
            .iter()
            .map(|message| message.states.len())
            .sum()
    }

    fn elsewhere(&self) -> usize {
        self.messages.iter().map(|message| message.elsewhere).sum()
    }

    fn scope_label(&self) -> Option<&str> {
        let scope = self.at.scope?;
        self.channels
            .iter()
            .find(|channel| channel.id == scope)
            .map(|channel| channel.label.as_str())
    }
}

fn channel_label(labels: &BTreeMap<Id, String>, channel: Id) -> String {
    match labels.get(&channel) {
        Some(name) => format!("#{name}"),
        None => format!("#{}", short_hex(channel)),
    }
}

/// Compute the page `at` asks for, reading no message body outside it.
///
/// The selection runs once over handles; everything it holds is dropped
/// when this returns, except the page.
fn plan_page<P, R>(facts: &P, reader: &R, at: PageAt, page_size: usize) -> anyhow::Result<Page>
where
    P: TriblePattern,
    R: BlobStoreGet,
{
    let page_size = page_size.max(1);
    let labels = discord::channel_labels(facts, reader)?;
    let mut groups: BTreeMap<Id, Vec<discord::SelectedMessageVersion>> = BTreeMap::new();
    for state in discord::select_messages(facts, None, None)? {
        groups.entry(state.anchor).or_default().push(state);
    }
    let diverges = |states: &[discord::SelectedMessageVersion]| {
        states.iter().any(|state| state.variant_count > 1)
    };
    let total_messages = groups.len();
    let total_conflicts = groups.values().filter(|states| diverges(states)).count();

    let mut per_channel: BTreeMap<Id, usize> = BTreeMap::new();
    for states in groups.values() {
        for channel in states
            .iter()
            .map(|state| state.channel)
            .collect::<BTreeSet<_>>()
        {
            *per_channel.entry(channel).or_default() += 1;
        }
    }
    if let Some(scope) = at.scope {
        per_channel.entry(scope).or_default();
    }
    let mut channels = per_channel
        .into_iter()
        .map(|(id, messages)| ChannelCount {
            id,
            label: channel_label(&labels, id),
            messages,
        })
        .collect::<Vec<_>>();
    channels.sort_by(|left, right| left.label.cmp(&right.label).then(left.id.cmp(&right.id)));

    struct Scoped {
        key: GroupKey,
        states: Vec<discord::SelectedMessageVersion>,
        elsewhere: usize,
    }
    let mut scoped = Vec::new();
    for (anchor, states) in groups {
        let all = states.len();
        let visible = states
            .into_iter()
            .filter(|state| at.scope.is_none_or(|scope| state.channel == scope))
            .collect::<Vec<_>>();
        // Ordered by what is shown: a state in another channel does not
        // place a message in this one.
        let Some(newest) = visible
            .iter()
            .map(|state| discord::interval_key(state.created_at))
            .max()
        else {
            continue;
        };
        scoped.push(Scoped {
            key: GroupKey {
                newest: Reverse(newest),
                anchor,
            },
            elsewhere: all - visible.len(),
            states: visible,
        });
    }
    scoped.sort_by_key(|group| group.key);
    let in_scope = scoped.len();
    let in_scope_conflicts = scoped
        .iter()
        .filter(|group| diverges(&group.states))
        .count();

    let mut start = at
        .from
        .map_or(0, |from| scoped.partition_point(|group| group.key < from));
    if start >= in_scope {
        start = in_scope.saturating_sub(page_size);
    }
    let end = (start + page_size).min(in_scope);
    let older = scoped.get(end).map(|group| group.key);
    let newer = (start > 0).then(|| {
        let newer_start = start.saturating_sub(page_size);
        (newer_start > 0).then(|| scoped[newer_start].key)
    });
    let oldest = (end < in_scope).then(|| scoped[in_scope - page_size].key);

    let authors = discord::user_labels(facts, reader)?;
    let messages = scoped
        .into_iter()
        .skip(start)
        .take(end - start)
        .map(|group| {
            let mut states = group
                .states
                .into_iter()
                .map(|state| {
                    let content = if state.presence.is_some() {
                        Ok(String::new())
                    } else {
                        discord::read_text(reader, state.content, "Discord message content")
                            .map(|text| strip_html(&text))
                            .map_err(|error| format!("{error:#}"))
                    };
                    Ok(ShownState {
                        observation: state.observation,
                        at: ns_to_chrono(discord::interval_key(state.created_at))?,
                        author_id: state.author,
                        author_name: authors
                            .get(&state.author)
                            .cloned()
                            .unwrap_or_else(|| short_hex(state.author)),
                        channel_id: state.channel,
                        channel_label: channel_label(&labels, state.channel),
                        content,
                        presence: state.presence,
                        variant_index: state.variant_index,
                        variant_count: state.variant_count,
                    })
                })
                .collect::<anyhow::Result<Vec<_>>>()?;
            states.sort_by_key(|state| (state.variant_index, state.observation));
            Ok(ShownMessage {
                anchor: group.key.anchor,
                states,
                elsewhere: group.elsewhere,
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;

    Ok(Page {
        at,
        messages,
        start,
        in_scope,
        in_scope_conflicts,
        total_messages,
        total_conflicts,
        channels,
        newer,
        older,
        oldest,
    })
}

// ── Time and text ────────────────────────────────────────────────────

fn epoch_to_chrono(epoch: Epoch) -> anyhow::Result<DateTime<Utc>> {
    let secs = epoch.to_unix_seconds();
    if !secs.is_finite() {
        anyhow::bail!("Discord timestamp is not finite");
    }
    let whole = secs.floor();
    if whole < i64::MIN as f64 || whole > i64::MAX as f64 {
        anyhow::bail!("Discord timestamp is outside the displayable UTC range");
    }
    let nanos = ((secs - whole) * 1e9).round().clamp(0.0, 999_999_999.0) as u32;
    Utc.timestamp_opt(whole as i64, nanos)
        .single()
        .ok_or_else(|| anyhow::anyhow!("Discord timestamp is outside the displayable UTC range"))
}

fn ns_to_chrono(ns: i128) -> anyhow::Result<DateTime<Utc>> {
    epoch_to_chrono(Epoch::from_tai_duration(
        HifiDuration::from_total_nanoseconds(ns),
    ))
}

fn current_utc() -> Option<DateTime<Utc>> {
    crate::clock::now()
        .ok()
        .and_then(|epoch| epoch_to_chrono(epoch).ok())
}

fn id_hex(id: Id) -> String {
    format!("{id:x}")
}

fn short_hex(id: Id) -> String {
    let s = format!("{id:x}");
    s.chars().take(8).collect()
}

fn format_chat_time(t: DateTime<Utc>) -> String {
    let date = t.date_naive();
    let weekday = date.format("%a").to_string().to_uppercase();
    let month = date.format("%b").to_string().to_uppercase();
    format!(
        "{weekday} {} {month} · {:02}:{:02}",
        date.day(),
        t.hour(),
        t.minute()
    )
}

fn age_label(now: DateTime<Utc>, at: DateTime<Utc>) -> String {
    let secs = (now - at).num_seconds().max(0);
    if secs < 60 {
        format!("{secs}S AGO")
    } else if secs < 3_600 {
        format!("{}M AGO", secs / 60)
    } else if secs < 86_400 {
        format!("{}H AGO", secs / 3_600)
    } else {
        format!("{}D AGO", secs / 86_400)
    }
}

fn truncate_to(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        let cut: String = text.chars().take(max.saturating_sub(1)).collect();
        format!("{cut}…")
    }
}

fn plural(count: usize, singular: &str, plural: &str) -> String {
    format!("{count} {}", if count == 1 { singular } else { plural })
}

/// Strip basic HTML/markup so message previews stay readable when
/// content arrives with embedded tags. Discord messages are usually
/// plain text, but bot integrations and webhooks sometimes ship
/// HTML-fragmented payloads. Cheap tag elision is enough for the
/// preview layer; the message id is always available for the CLI
/// drill-down if the raw form matters.
fn strip_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_tag = false;
    let mut last_ws = false;
    for ch in text.chars() {
        match ch {
            '<' => in_tag = true,
            '>' if in_tag => {
                in_tag = false;
                if !last_ws {
                    out.push(' ');
                    last_ws = true;
                }
            }
            _ if in_tag => {}
            c if c.is_whitespace() => {
                if !last_ws {
                    out.push(' ');
                    last_ws = true;
                }
            }
            c => {
                out.push(c);
                last_ws = false;
            }
        }
    }
    out.trim().to_string()
}

// ── Widget ───────────────────────────────────────────────────────────

struct Shown {
    revision: DatasetRevision,
    at: PageAt,
    page: Result<Page, String>,
}

#[derive(Default)]
pub struct DiscordViewer {
    at: PageAt,
    shown: Option<Shown>,
}

impl DiscordViewer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn render(&mut self, ctx: &mut CardCtx<'_>, dataset: DatasetView<'_>) {
        let stale = self
            .shown
            .as_ref()
            .is_none_or(|shown| shown.revision != dataset.revision || shown.at != self.at);
        if stale {
            self.shown = Some(Shown {
                revision: dataset.revision,
                at: self.at,
                page: plan_page(dataset.facts, dataset.reader, self.at, PAGE_SIZE)
                    .map_err(|error| format!("Discord projection is invalid: {error:#}")),
            });
        }

        let notes = dataset.notes;
        let shown = &self.shown;
        let mut next = self.at;
        ctx.section("Discord", |ctx| {
            let Some(shown) = shown.as_ref() else {
                return;
            };
            let now = current_utc();

            ctx.grid(|g| {
                if !notes.is_empty() {
                    g.full(|ctx| {
                        let ui = ctx.ui_mut();
                        for note in notes {
                            render_note(ui, note);
                        }
                    });
                }
                let page = match &shown.page {
                    Ok(page) => page,
                    Err(diagnostic) => {
                        g.full(|ctx| render_diagnostic(ctx.ui_mut(), diagnostic));
                        return;
                    }
                };
                g.full(|ctx| render_header(ctx.ui_mut(), page, &mut next));

                if page.messages.is_empty() {
                    g.full(|ctx| render_empty(ctx.ui_mut(), page));
                    return;
                }

                for message in &page.messages {
                    for state in &message.states {
                        g.full(|ctx| {
                            render_message_card(ctx.ui_mut(), message, state, now);
                        });
                    }
                }
            });
        });
        if next != self.at {
            self.at = next;
            ctx.ui_mut().ctx().request_repaint();
        }
    }
}

// ── Header: scope, counts and navigation ─────────────────────────────

fn render_header(ui: &mut egui::Ui, page: &Page, next: &mut PageAt) {
    let muted = color_muted(ui);
    let caption = |text: String| {
        egui::RichText::new(text)
            .monospace()
            .strong()
            .small()
            .color(muted)
    };

    ui.horizontal_wrapped(|ui| {
        let mut scope = page.at.scope;
        let all = format!("ALL CHANNELS · {}", page.total_messages);
        let selected = match page.scope_label() {
            Some(label) => format!("{label} · {}", page.in_scope),
            None => all.clone(),
        };
        egui::ComboBox::from_id_salt("discord-channel-scope")
            .selected_text(selected)
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut scope, None, all);
                for channel in &page.channels {
                    ui.selectable_value(
                        &mut scope,
                        Some(channel.id),
                        format!("{} · {}", channel.label, channel.messages),
                    );
                }
            });
        if scope != page.at.scope {
            *next = page.at.rescoped(scope);
        }

        let button = |text: &str| egui::Button::new(text.to_owned());
        if ui
            .add_enabled(page.at.from.is_some(), button("Newest"))
            .clicked()
        {
            *next = PageAt {
                scope: page.at.scope,
                from: None,
            };
        }
        if ui
            .add_enabled(page.newer.is_some(), button("Newer"))
            .clicked()
        {
            if let Some(from) = page.newer {
                *next = PageAt {
                    scope: page.at.scope,
                    from,
                };
            }
        }
        if ui
            .add_enabled(page.older.is_some(), button("Older"))
            .clicked()
        {
            *next = PageAt {
                scope: page.at.scope,
                from: page.older,
            };
        }
        if ui
            .add_enabled(page.oldest.is_some(), button("Oldest"))
            .clicked()
        {
            *next = PageAt {
                scope: page.at.scope,
                from: page.oldest,
            };
        }
    });

    ui.label(caption(scope_summary(page)));
    if let Some(range) = range_summary(page) {
        ui.label(caption(range));
    }
}

/// What the scope holds, against the whole branch.
fn scope_summary(page: &Page) -> String {
    let conflicts = |count| plural(count, "CONFLICT", "CONFLICTS");
    match page.scope_label() {
        None => format!(
            "{} IN {} · {}",
            plural(page.total_messages, "MESSAGE", "MESSAGES"),
            plural(page.channels.len(), "CHANNEL", "CHANNELS"),
            conflicts(page.total_conflicts),
        ),
        Some(label) => format!(
            "{label}: {} OF {} MESSAGES · {}",
            page.in_scope,
            page.total_messages,
            conflicts(page.in_scope_conflicts),
        ),
    }
}

/// Which messages of the scope this page shows.
fn range_summary(page: &Page) -> Option<String> {
    let first = page.messages.first()?;
    let last = page.messages.last()?;
    let newest = first.states.iter().map(|state| state.at).max()?;
    let oldest = last.states.iter().map(|state| state.at).max()?;
    let mut text = format!(
        "SHOWING {}–{} OF {} · NEWEST FIRST · {} · {} TO {}",
        page.start + 1,
        page.end(),
        page.in_scope,
        plural(page.state_count(), "STATE", "STATES"),
        format_chat_time(newest),
        format_chat_time(oldest),
    );
    let elsewhere = page.elsewhere();
    if elsewhere > 0 {
        text.push_str(&format!(
            " · {} IN OTHER CHANNELS NOT SHOWN",
            plural(elsewhere, "STATE", "STATES")
        ));
    }
    if page.at.from.is_some() {
        text.push_str(" · PAGE HELD");
    }
    Some(text)
}

fn render_empty(ui: &mut egui::Ui, page: &Page) {
    let muted = color_muted(ui);
    let (headline, hint) = match page.scope_label() {
        Some(label) if page.total_messages > 0 => (
            format!("No Discord messages in {label}."),
            "choose ALL CHANNELS to see the other channels.".to_owned(),
        ),
        _ => (
            "No Discord messages on this branch.".to_owned(),
            "run `discord read` to ingest channels visible to the bot.".to_owned(),
        ),
    };
    ui.add_space(16.0);
    ui.vertical_centered(|ui| {
        ui.label(
            egui::RichText::new("\u{1F47E}") // 👾
                .size(28.0)
                .color(muted),
        );
        ui.add_space(4.0);
        ui.label(
            egui::RichText::new(headline)
                .monospace()
                .small()
                .strong()
                .color(muted),
        );
        ui.add_space(2.0);
        ui.label(egui::RichText::new(hint).monospace().small().color(muted));
    });
    ui.add_space(16.0);
}

// ── Message card ────────────────────────────────────────────────────

fn render_message_card(
    ui: &mut egui::Ui,
    message: &ShownMessage,
    state: &ShownState,
    now: Option<DateTime<Utc>>,
) {
    let bubble_fill = ui.visuals().window_fill;
    // Header accent = channel's hashed colour so all messages from
    // the same channel visually group.
    let accent = channel_color(state.channel_id);
    let text_on_accent = colorhash::text_color_on(accent);
    let body_muted = {
        let body_text = colorhash::text_color_on(bubble_fill);
        blend(body_text, bubble_fill, 0.22)
    };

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

            // ── Header: channel · conflict · time ──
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
                        let badge = |text: String| {
                            egui::RichText::new(text)
                                .monospace()
                                .small()
                                .strong()
                                .color(text_on_accent)
                        };
                        ui.label(
                            egui::RichText::new(&state.channel_label)
                                .monospace()
                                .strong()
                                .color(text_on_accent),
                        );
                        if state.variant_count > 1 {
                            ui.label(badge(format!(
                                "CONFLICT {}/{}",
                                state.variant_index + 1,
                                state.variant_count
                            )));
                        }
                        if message.elsewhere > 0 {
                            ui.label(badge(format!(
                                "+{} IN {}",
                                message.elsewhere,
                                if message.elsewhere == 1 {
                                    "ANOTHER CHANNEL"
                                } else {
                                    "OTHER CHANNELS"
                                }
                            )));
                        }
                        let time = match now {
                            Some(now) => format!(
                                "· {} · {}",
                                format_chat_time(state.at),
                                age_label(now, state.at)
                            ),
                            None => format!("· {}", format_chat_time(state.at)),
                        };
                        ui.label(
                            egui::RichText::new(time)
                                .monospace()
                                .small()
                                .color(text_on_accent),
                        );
                    });

                    // Author chip + content first line.
                    let author_fill = author_color(state.author_id);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(6.0, 2.0);
                        render_author_chip(ui, &state.author_name, author_fill);
                        let first_line = match (&state.presence, &state.content) {
                            (Some(presence), _) => egui::RichText::new(format!(
                                "{} the voice channel",
                                presence.verb()
                            ))
                            .italics(),
                            (None, Ok(content)) => egui::RichText::new(truncate_to(
                                content.lines().next().unwrap_or("").trim(),
                                160,
                            )),
                            (None, Err(_)) => {
                                egui::RichText::new("content not readable here").italics()
                            }
                        };
                        ui.label(first_line.size(14.0).color(text_on_accent));
                    });
                });

            // ── Body: rest of content (when multi-line), or why it is missing ──
            let body = match (&state.presence, &state.content) {
                (Some(_), _) => None,
                (None, Ok(content)) if content.lines().count() > 1 => {
                    let rest: String = content.lines().skip(1).collect::<Vec<_>>().join("\n");
                    Some(
                        egui::RichText::new(truncate_to(rest.trim(), 200))
                            .size(13.0)
                            .color(body_muted),
                    )
                }
                (None, Ok(_)) => None,
                (None, Err(error)) => Some(
                    egui::RichText::new(error)
                        .monospace()
                        .small()
                        .color(color_contrast_warning()),
                ),
            };
            if let Some(body) = body {
                egui::Frame::NONE
                    .fill(bubble_fill)
                    .corner_radius(egui::CornerRadius::ZERO)
                    .inner_margin(egui::Margin {
                        left: 10,
                        right: 10,
                        top: 6,
                        bottom: 6,
                    })
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.label(body);
                    });
            }

            egui::Frame::NONE
                .fill(bubble_fill)
                .corner_radius(egui::CornerRadius::ZERO)
                .inner_margin(egui::Margin {
                    left: 10,
                    right: 10,
                    top: 2,
                    bottom: 6,
                })
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.label(
                        egui::RichText::new(format!(
                            "observation {} · message {}",
                            id_hex(state.observation),
                            id_hex(message.anchor)
                        ))
                        .monospace()
                        .small()
                        .color(body_muted),
                    );
                });
        });
}

fn render_note(ui: &mut egui::Ui, note: &str) {
    egui::Frame::NONE
        .fill(color_frame(ui))
        .inner_margin(egui::Margin::same(8))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label(
                egui::RichText::new(note)
                    .monospace()
                    .small()
                    .color(color_contrast_warning()),
            );
        });
}

fn render_diagnostic(ui: &mut egui::Ui, diagnostic: &str) {
    egui::Frame::NONE
        .fill(color_frame(ui))
        .inner_margin(egui::Margin::same(10))
        .show(ui, |ui| {
            ui.label(
                egui::RichText::new("DISCORD STATE NOT SELECTABLE")
                    .monospace()
                    .small()
                    .strong()
                    .color(color_contrast_warning()),
            );
            ui.label(egui::RichText::new(diagnostic).monospace().small());
        });
}

fn color_contrast_warning() -> egui::Color32 {
    egui::Color32::from_rgb(0xe2, 0x5b, 0x12)
}

fn render_author_chip(ui: &mut egui::Ui, label: &str, fill: egui::Color32) {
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
mod tests {
    use super::*;

    use std::cell::RefCell;

    use triblespace::core::metadata;
    use triblespace::prelude::inlineencodings::{Handle, NsTAIInterval};
    use triblespace::prelude::{
        entity, BlobEncoding, ExclusiveId, Fragment, Inline, InlineEncoding, SnapshotSource,
        TryFromBlob,
    };

    use crate::schemas::archive::archive;
    use crate::schemas::discord::discord as discord_schema;

    const FLOOR: u64 = 1553506755164504063;
    const GENERAL: &str = "100000000000000201";
    const VOICE: &str = "100000000000000202";

    /// A reader that remembers every blob it was asked for.
    struct Counting<R> {
        inner: R,
        read: RefCell<BTreeSet<[u8; 32]>>,
    }

    impl<R: BlobStoreGet> BlobStoreGet for Counting<R> {
        type GetError<E: std::error::Error + Send + Sync + 'static> = R::GetError<E>;

        fn get<T, S>(
            &self,
            handle: Inline<Handle<S>>,
        ) -> Result<T, Self::GetError<<T as TryFromBlob<S>>::Error>>
        where
            S: BlobEncoding + 'static,
            T: TryFromBlob<S>,
            Handle<S>: InlineEncoding,
        {
            self.read.borrow_mut().insert(handle.raw);
            self.inner.get(handle)
        }
    }

    fn counting(fragment: &Fragment) -> Counting<impl BlobStoreGet> {
        let mut staged = fragment.clone();
        Counting {
            inner: staged
                .blobs_mut()
                .snapshot()
                .expect("MemoryBlobStore reader creation is infallible"),
            read: Default::default(),
        }
    }

    fn at_ms(ms: u64) -> Inline<NsTAIInterval> {
        discord::heard_from(FLOOR + (ms << 22))
    }

    fn user(index: u64) -> String {
        format!("1000000000000004{index:02}")
    }

    fn said(fragment: &mut Fragment, channel: &str, author: &str, ms: u64, text: &str) {
        *fragment +=
            discord::utterance_fragment(channel, author, at_ms(ms), text, None, None).unwrap();
    }

    /// `count` messages a second apart, every third one in the voice
    /// channel, from four people.
    fn mixed(count: u64) -> Fragment {
        let mut fragment = Fragment::empty();
        for index in 0..count {
            let channel = if index % 3 == 0 { VOICE } else { GENERAL };
            said(
                &mut fragment,
                channel,
                &user(index % 4),
                1_000 * index,
                &format!("message {index}"),
            );
        }
        fragment
    }

    fn state_at(fragment: &Fragment, ms: u64) -> discord::SelectedMessageVersion {
        discord::select_messages(fragment.facts(), None, None)
            .unwrap()
            .into_iter()
            .find(|state| state.created_at == at_ms(ms))
            .expect("a message at that time")
    }

    fn plan(fragment: &Fragment, at: PageAt, page_size: usize) -> Page {
        plan_page(fragment.facts(), &counting(fragment), at, page_size).unwrap()
    }

    fn anchors(page: &Page) -> Vec<Id> {
        page.messages.iter().map(|message| message.anchor).collect()
    }

    fn content(state: &ShownState) -> &str {
        state.content.as_deref().expect("readable content")
    }

    /// Every page from the newest, following Older to the end.
    fn walk_older(fragment: &Fragment, scope: Option<Id>, page_size: usize) -> Vec<Page> {
        let mut at = PageAt { scope, from: None };
        let mut pages = Vec::new();
        for _ in 0..100 {
            let page = plan(fragment, at, page_size);
            let older = page.older;
            pages.push(page);
            match older {
                Some(from) => at.from = Some(from),
                None => return pages,
            }
        }
        panic!("Older never reached the end");
    }

    fn run(
        ctx: &egui::Context,
        events: Vec<egui::Event>,
        draw: impl FnMut(&mut egui::Ui),
    ) -> egui::FullOutput {
        let mut draw = draw;
        ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(900.0, 900.0),
                )),
                events,
                ..Default::default()
            },
            |ui| draw(ui),
        )
    }

    fn visit(shape: &egui::Shape, out: &mut Vec<(String, egui::Pos2)>) {
        match shape {
            egui::Shape::Text(text) => out.push((
                text.galley.text().to_owned(),
                text.pos + text.galley.size() * 0.5,
            )),
            egui::Shape::Vec(shapes) => shapes.iter().for_each(|shape| visit(shape, out)),
            _ => {}
        }
    }

    fn texts(output: &egui::FullOutput) -> Vec<(String, egui::Pos2)> {
        let mut out = Vec::new();
        for clipped in &output.shapes {
            visit(&clipped.shape, &mut out);
        }
        out
    }

    fn shows(output: &egui::FullOutput, wanted: &str) -> bool {
        texts(output).iter().any(|(text, _)| text == wanted)
    }

    fn card_output(message: &ShownMessage, state: &ShownState) -> egui::FullOutput {
        let ctx = egui::Context::default();
        run(&ctx, vec![], |ui| {
            render_message_card(ui, message, state, None)
        })
    }

    #[test]
    fn pages_walk_every_message_of_mixed_channels_once_newest_first() {
        let fragment = mixed(75);
        let pages = walk_older(&fragment, None, 30);
        assert_eq!(
            pages
                .iter()
                .map(|page| page.messages.len())
                .collect::<Vec<_>>(),
            [30, 30, 15]
        );
        assert_eq!(
            pages.iter().map(|page| page.start).collect::<Vec<_>>(),
            [0, 30, 60]
        );
        let times = pages
            .iter()
            .flat_map(|page| &page.messages)
            .map(|message| message.states[0].at)
            .collect::<Vec<_>>();
        assert!(
            times.windows(2).all(|pair| pair[0] > pair[1]),
            "newest first"
        );
        let seen = pages.iter().flat_map(anchors).collect::<BTreeSet<_>>();
        assert_eq!(seen.len(), 75, "every message exactly once");

        let newest = &pages[0];
        assert_eq!(content(&newest.messages[0].states[0]), "message 74");
        assert_eq!(content(&pages[2].messages[14].states[0]), "message 0");
        assert_eq!(
            (
                newest.in_scope,
                newest.total_messages,
                newest.total_conflicts
            ),
            (75, 75, 0)
        );
        assert_eq!(
            newest
                .channels
                .iter()
                .map(|channel| (channel.label.as_str(), channel.messages))
                .collect::<Vec<_>>(),
            [("#100000000000000201", 50), ("#100000000000000202", 25)]
        );

        // Newer walks back: one page back is the newest page itself, which
        // follows new messages again.
        assert_eq!(newest.newer, None);
        assert_eq!(pages[1].newer, Some(None));
        let back = plan(
            &fragment,
            PageAt {
                scope: None,
                from: pages[2].newer.unwrap(),
            },
            30,
        );
        assert_eq!(anchors(&back), anchors(&pages[1]));

        // Oldest is the last full page.
        let oldest = plan(
            &fragment,
            PageAt {
                scope: None,
                from: newest.oldest,
            },
            30,
        );
        assert_eq!((oldest.start, oldest.messages.len()), (45, 30));
        assert_eq!(oldest.older, None);
        assert_eq!(oldest.oldest, None);
        assert_eq!(content(&oldest.messages[29].states[0]), "message 0");
    }

    #[test]
    fn a_page_reads_only_its_own_message_bodies() {
        let fragment = mixed(75);
        let selected = discord::select_messages(fragment.facts(), None, None).unwrap();
        let bodies = selected
            .iter()
            .map(|state| state.content.raw)
            .collect::<BTreeSet<_>>();
        for at in [PageAt::default(), {
            let first = plan(&fragment, PageAt::default(), 30);
            PageAt {
                scope: None,
                from: first.older,
            }
        }] {
            let reader = counting(&fragment);
            let page = plan_page(fragment.facts(), &reader, at, 30).unwrap();
            let on_page = anchors(&page).into_iter().collect::<BTreeSet<_>>();
            let expected = selected
                .iter()
                .filter(|state| on_page.contains(&state.anchor))
                .map(|state| state.content.raw)
                .collect::<BTreeSet<_>>();
            let read = reader
                .read
                .borrow()
                .intersection(&bodies)
                .copied()
                .collect::<BTreeSet<_>>();
            assert_eq!(expected.len(), 30);
            assert_eq!(read, expected, "bodies outside the page stay unread");
        }
    }

    #[test]
    fn messages_of_the_same_time_page_by_anchor_and_never_repeat_or_vanish() {
        let mut fragment = Fragment::empty();
        for index in 0..7 {
            said(
                &mut fragment,
                GENERAL,
                &user(index),
                5_000,
                "at the same time",
            );
        }
        said(&mut fragment, GENERAL, &user(10), 9_000, "newer");
        said(&mut fragment, GENERAL, &user(11), 9_500, "newest");
        said(&mut fragment, GENERAL, &user(12), 1_000, "older");

        let pages = walk_older(&fragment, None, 3);
        assert_eq!(
            pages
                .iter()
                .map(|page| page.messages.len())
                .collect::<Vec<_>>(),
            [3, 3, 3, 1]
        );
        let keys = pages
            .iter()
            .flat_map(|page| &page.messages)
            .map(|message| (Reverse(message.states[0].at), message.anchor))
            .collect::<Vec<_>>();
        assert!(
            keys.windows(2).all(|pair| pair[0] < pair[1]),
            "a total order: newest first, then by anchor"
        );
        assert_eq!(
            keys.iter()
                .map(|(_, anchor)| anchor)
                .collect::<BTreeSet<_>>()
                .len(),
            10
        );
        assert_eq!(content(&pages[0].messages[0].states[0]), "newest");
        assert_eq!(content(&pages[3].messages[0].states[0]), "older");
    }

    #[test]
    fn a_divergent_message_stays_whole_across_a_page_boundary() {
        let mut fragment = Fragment::empty();
        for (ms, text) in [(1_000, "one"), (2_000, "two"), (3_000, "three")] {
            said(&mut fragment, GENERAL, &user(0), ms, text);
        }
        let two = state_at(&fragment, 2_000);
        fragment += entity! { ExclusiveId::force_ref(&two.observation) @
            archive::content: "two again",
        };

        let pages = walk_older(&fragment, None, 2);
        assert_eq!(pages.len(), 2);
        let first = &pages[0];
        assert_eq!(first.messages.len(), 2);
        assert_eq!(
            first.state_count(),
            3,
            "both states of the divergent message"
        );
        let divergent = &first.messages[1];
        assert_eq!(divergent.anchor, two.anchor);
        assert_eq!(
            divergent
                .states
                .iter()
                .map(|state| (state.variant_index, state.variant_count))
                .collect::<Vec<_>>(),
            [(0, 2), (1, 2)]
        );
        assert_eq!(
            divergent
                .states
                .iter()
                .map(content)
                .collect::<BTreeSet<_>>(),
            BTreeSet::from(["two", "two again"])
        );
        assert_eq!((first.total_conflicts, first.in_scope_conflicts), (1, 1));
        assert_eq!(anchors(&pages[1]).len(), 1);
        assert!(card_output(divergent, &divergent.states[1]).shapes.len() > 0);
        assert!(shows(
            &card_output(divergent, &divergent.states[1]),
            "CONFLICT 2/2"
        ));
    }

    #[test]
    fn a_channel_scope_shows_only_its_states_under_their_original_numbers() {
        let mut fragment = Fragment::empty();
        said(&mut fragment, GENERAL, &user(0), 1_000, "general one");
        said(&mut fragment, VOICE, &user(1), 2_000, "voice one");
        said(&mut fragment, GENERAL, &user(2), 3_000, "shared");
        let shared = state_at(&fragment, 3_000);
        let general = shared.channel;
        let voice = state_at(&fragment, 2_000).channel;
        // A second observation of the same message, as new as the first,
        // that says it was posted in the voice channel.
        fragment += entity! { _ @
            metadata::tag: archive::kind_message,
            discord_schema::message: shared.anchor,
            archive::content: "said in voice",
            archive::author: shared.author,
            metadata::created_at: shared.created_at,
            discord_schema::channel: voice,
        };
        let unfiltered = discord::select_messages(fragment.facts(), None, None).unwrap();
        let of_shared = |channel: Id| {
            unfiltered
                .iter()
                .find(|state| state.anchor == shared.anchor && state.channel == channel)
                .cloned()
                .unwrap()
        };
        let (in_general, in_voice) = (of_shared(general), of_shared(voice));
        assert_eq!(in_general.variant_count, 2);

        let all = plan(&fragment, PageAt::default(), 30);
        assert_eq!((all.total_messages, all.total_conflicts), (3, 1));
        assert_eq!(
            all.channels
                .iter()
                .map(|channel| channel.messages)
                .collect::<Vec<_>>(),
            [2, 2],
            "the divergent message counts in both channels"
        );
        assert_eq!(all.messages[0].states.len(), 2);
        assert_eq!(all.messages[0].elsewhere, 0);

        let reader = counting(&fragment);
        let at = PageAt {
            scope: Some(general),
            from: None,
        };
        let page = plan_page(fragment.facts(), &reader, at, 30).unwrap();
        assert_eq!(anchors(&page)[0], shared.anchor);
        assert_eq!((page.in_scope, page.in_scope_conflicts), (2, 1));
        let message = &page.messages[0];
        assert_eq!(message.states.len(), 1);
        assert_eq!(message.elsewhere, 1);
        let state = &message.states[0];
        assert_eq!(content(state), "shared");
        assert_eq!(
            (state.variant_index, state.variant_count),
            (in_general.variant_index, 2),
            "original conflict numbers"
        );
        assert!(
            !reader.read.borrow().contains(&in_voice.content.raw),
            "content in another channel is never read under this scope"
        );
        assert!(page
            .messages
            .iter()
            .flat_map(|message| &message.states)
            .all(|state| state.content.as_deref() != Ok("said in voice")));
        assert!(range_summary(&page)
            .unwrap()
            .contains("1 STATE IN OTHER CHANNELS NOT SHOWN"));
        assert_eq!(
            scope_summary(&page),
            "#100000000000000201: 2 OF 3 MESSAGES · 1 CONFLICT"
        );
        let card = card_output(message, state);
        assert!(shows(
            &card,
            &format!("CONFLICT {}/2", in_general.variant_index + 1)
        ));
        assert!(shows(&card, "+1 IN ANOTHER CHANNEL"));
        assert!(!shows(&card, "said in voice"));

        let voice_page = plan(
            &fragment,
            PageAt {
                scope: Some(voice),
                from: None,
            },
            30,
        );
        let shared_in_voice = &voice_page.messages[0];
        assert_eq!(shared_in_voice.anchor, shared.anchor);
        assert_eq!(content(&shared_in_voice.states[0]), "said in voice");
        assert_eq!(
            shared_in_voice.states[0].variant_index,
            in_voice.variant_index
        );
        assert_eq!(content(&voice_page.messages[1].states[0]), "voice one");

        // A position belongs to its scope.
        let held = PageAt {
            scope: Some(general),
            from: page.messages.first().map(|message| GroupKey {
                newest: Reverse(discord::interval_key(shared.created_at)),
                anchor: message.anchor,
            }),
        };
        assert_eq!(held.rescoped(Some(general)), held);
        assert_eq!(
            held.rescoped(Some(voice)),
            PageAt {
                scope: Some(voice),
                from: None
            }
        );
    }

    #[test]
    fn a_held_page_stays_put_while_newer_messages_arrive() {
        let mut fragment = Fragment::empty();
        for index in 0..40 {
            said(
                &mut fragment,
                GENERAL,
                &user(index % 3),
                1_000 * index,
                &format!("early {index}"),
            );
        }
        let live = plan(&fragment, PageAt::default(), 30);
        let held_at = PageAt {
            scope: None,
            from: live.older,
        };
        let held = plan(&fragment, held_at, 30);
        assert_eq!((held.start, held.messages.len()), (30, 10));

        for index in 0..5 {
            said(
                &mut fragment,
                VOICE,
                &user(index),
                100_000 + 1_000 * index,
                &format!("late {index}"),
            );
        }
        let after = plan(&fragment, held_at, 30);
        assert_eq!(
            anchors(&after),
            anchors(&held),
            "the held page does not move"
        );
        assert_eq!((after.start, after.in_scope), (35, 45));
        assert!(after.newer.is_some());
        let range = range_summary(&after).unwrap();
        assert!(
            range.starts_with("SHOWING 36–45 OF 45 · NEWEST FIRST"),
            "{range}"
        );
        assert!(range.ends_with(" · PAGE HELD"), "{range}");

        let live_after = plan(&fragment, PageAt::default(), 30);
        assert_eq!(live_after.start, 0);
        assert_eq!(content(&live_after.messages[0].states[0]), "late 4");
        assert!(!range_summary(&live_after).unwrap().contains("PAGE HELD"));
    }

    #[test]
    fn a_missing_body_is_named_on_its_own_message_and_the_page_still_shows() {
        let mut kept = Fragment::empty();
        said(&mut kept, GENERAL, &user(0), 1_000, "kept one");
        said(&mut kept, GENERAL, &user(0), 3_000, "kept two");
        let mut lost = Fragment::empty();
        said(&mut lost, GENERAL, &user(0), 2_000, "lost body");
        let lost_state = state_at(&lost, 2_000);
        let mut facts = kept.facts().clone();
        facts += lost.facts().clone();

        let page = plan_page(&facts, &counting(&kept), PageAt::default(), 30).unwrap();
        assert_eq!(page.messages.len(), 3);
        assert_eq!(content(&page.messages[0].states[0]), "kept two");
        assert_eq!(content(&page.messages[2].states[0]), "kept one");
        let missing = &page.messages[1];
        assert_eq!(missing.anchor, lost_state.anchor);
        let blob = hex::encode_upper(lost_state.content.raw);
        let error = missing.states[0].content.as_ref().unwrap_err();
        assert!(error.contains(&blob), "{error}");

        let card = card_output(missing, &missing.states[0]);
        assert!(shows(&card, "content not readable here"));
        assert!(texts(&card).iter().any(|(text, _)| text.contains(&blob)));
    }

    #[test]
    fn presence_notices_read_no_body_and_render_as_the_event() {
        let mut fragment = mixed(3);
        let newest = state_at(&fragment, 2_000);
        fragment += entity! { ExclusiveId::force_ref(&newest.anchor) @
            metadata::tag: discord::Presence::Joined.tag(),
        };
        let reader = counting(&fragment);
        let page = plan_page(fragment.facts(), &reader, PageAt::default(), 30).unwrap();
        let notice = &page.messages[0];
        assert_eq!(notice.states[0].presence, Some(discord::Presence::Joined));
        assert!(!reader.read.borrow().contains(&newest.content.raw));
        let card = card_output(notice, &notice.states[0]);
        assert!(shows(
            &card,
            &format!("{} the voice channel", discord::Presence::Joined.verb())
        ));
    }

    #[test]
    fn an_empty_branch_and_an_empty_scope_say_which_they_are() {
        let empty = plan(&Fragment::empty(), PageAt::default(), 30);
        assert_eq!((empty.in_scope, empty.total_messages), (0, 0));
        assert!(range_summary(&empty).is_none());
        let ctx = egui::Context::default();
        let output = run(&ctx, vec![], |ui| render_empty(ui, &empty));
        assert!(shows(&output, "No Discord messages on this branch."));

        let fragment = mixed(3);
        let nowhere = discord::channel_fragment("100000000000000299")
            .unwrap()
            .root()
            .unwrap();
        let page = plan(
            &fragment,
            PageAt {
                scope: Some(nowhere),
                from: None,
            },
            30,
        );
        assert_eq!((page.in_scope, page.total_messages), (0, 3));
        assert!(page.channels.iter().any(|channel| channel.id == nowhere));
        let output = run(&ctx, vec![], |ui| render_empty(ui, &page));
        assert!(texts(&output)
            .iter()
            .any(|(text, _)| text.starts_with("No Discord messages in #")));
    }

    #[test]
    fn the_header_states_scope_and_range_and_its_buttons_move_the_page() {
        let fragment = mixed(75);
        let page = plan(&fragment, PageAt::default(), 30);
        let ctx = egui::Context::default();
        let mut next = page.at;
        let first = run(&ctx, vec![], |ui| render_header(ui, &page, &mut next));
        assert!(shows(&first, "75 MESSAGES IN 2 CHANNELS · 0 CONFLICTS"));
        assert!(shows(&first, "ALL CHANNELS · 75"));
        assert!(texts(&first)
            .iter()
            .any(|(text, _)| text.starts_with("SHOWING 1–30 OF 75 · NEWEST FIRST · 30 STATES · ")));
        let (_, older) = texts(&first)
            .into_iter()
            .find(|(text, _)| text == "Older")
            .expect("an Older button");
        for pressed in [true, false] {
            run(
                &ctx,
                vec![
                    egui::Event::PointerMoved(older),
                    egui::Event::PointerButton {
                        pos: older,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::default(),
                    },
                ],
                |ui| render_header(ui, &page, &mut next),
            );
        }
        assert_eq!(
            next,
            PageAt {
                scope: None,
                from: page.older
            }
        );
    }
}
