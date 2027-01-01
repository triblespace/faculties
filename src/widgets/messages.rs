//! Read-only GORBIE-embeddable message panel.
//!
//! Renders the canonical immutable envelopes in a Message collection as a
//! chronological feed: oldest at the top,
//! newest at the bottom. Each message lays out as a sharp-cornered
//! paper-card bubble — sender + recipient chips, body text (with
//! search-match underlines when a notebook-wide search is active),
//! optional read receipts, and a short id footer.
//!
//! Whose inbox the INBOX and UNREAD views mean is an explicit choice: the
//! reader picker lists every Relations person (operators first) and the
//! panel asks the Message operations' own question for that one settled
//! identity — what was delivered to it, and which of that it has not
//! acknowledged. ALL is always available; an empty inbox or unread view says
//! so instead of quietly showing more. The panel never writes a receipt.
//!
//! The widget holds UI + cached-query state only; the host supplies
//! the message dataset (required) and an optional `relations`
//! dataset at render time.
//!
//! Identity display is resolved against the Relations collection (if
//! supplied): `alias → first_name last_name → display_name → 8-char
//! hex prefix`. If relations is absent the widget quietly degrades to
//! the hex-prefix view. Per-person color chips use
//! `GORBIE::themes::colorhash::ral_categorical` keyed on the user id
//! bytes.
//!
//! ```ignore
//! let mut panel = MessagesPanel::default();
//! panel.render(ctx, messages_view, Some(relations_view));
//! ```

use std::collections::{HashMap, HashSet};

use triblespace::core::id::Id;
use triblespace::core::metadata;
use triblespace::core::query::TriblePattern;
use triblespace::macros::{find, pattern};
use triblespace::prelude::TryFromInline;
use GORBIE::prelude::CardCtx;
use GORBIE::themes::colorhash;

use crate::message as message_model;
use crate::message::operations::{envelope_id, inbox, read_ids_by, settled_identity};
use crate::relations::{self, Head, IdentityComponents, ProfileInput, ProfileView};
use crate::schemas::message::{local as message_attrs, KIND_MESSAGE_ID, KIND_READ_ID};
use crate::widgets::storage::{DatasetRevision, DatasetView};

// ── ID / time helpers ────────────────────────────────────────────────

/// Full hex of an Id — used as a fallback label when no friendly name
/// is resolvable from the relations branch.
fn id_hex(id: Id) -> String {
    format!("{id:x}")
}

/// The lower bound of a stored interval, for ordering only.
fn interval_start(interval: message_model::IntervalValue) -> Option<i128> {
    interval
        .try_from_inline::<(i128, i128)>()
        .ok()
        .map(|(start, _)| start)
}

fn now_tai_ns() -> Option<i128> {
    crate::clock::tai_nanoseconds_now().ok()
}

fn format_age(now_key: Option<i128>, maybe_key: Option<i128>) -> String {
    let Some(key) = maybe_key else {
        return "-".to_string();
    };
    let Some(now_key) = now_key else {
        return "unknown".to_string();
    };
    let delta_ns = now_key.saturating_sub(key);
    let delta_s = (delta_ns / 1_000_000_000).max(0) as i64;
    if delta_s < 60 {
        format!("{delta_s}s")
    } else if delta_s < 60 * 60 {
        format!("{}m", delta_s / 60)
    } else if delta_s < 24 * 60 * 60 {
        format!("{}h", delta_s / 3600)
    } else {
        format!("{}d", delta_s / 86_400)
    }
}

fn format_age_key(now_key: Option<i128>, past_key: i128) -> String {
    format_age(now_key, Some(past_key))
}

/// Absolute timestamp from a TAI ns key. Used for hover tooltips so the
/// compact age chips can still surface precise times on demand.
fn format_timestamp_key(key: i128) -> String {
    let ns = hifitime::Duration::from_total_nanoseconds(key);
    let epoch = hifitime::Epoch::from_tai_duration(ns);
    let (y, m, d, h, min, s, _) = epoch.to_gregorian_utc();
    format!("{y:04}-{m:02}-{d:02} {h:02}:{min:02}:{s:02} UTC")
}

// ── Color palette (reuses goals.rs conventions) ────────────────────

// Theme-adaptive neutrals (mirror of goals.rs). The accent /
// read / person colors are legible on both themes, but the
// frame / bubble / muted greys need to flip so theme-aware text
// doesn't land dark-on-dark in light mode.

fn color_frame(ui: &egui::Ui) -> egui::Color32 {
    if ui.visuals().dark_mode {
        egui::Color32::from_rgb(0x29, 0x32, 0x36) // RAL 7016
    } else {
        egui::Color32::from_rgb(0xec, 0xec, 0xec)
    }
}

fn color_muted(ui: &egui::Ui) -> egui::Color32 {
    if ui.visuals().dark_mode {
        egui::Color32::from_rgb(0x9a, 0x9a, 0x9a)
    } else {
        egui::Color32::from_rgb(0x6a, 0x6a, 0x6a)
    }
}

fn color_read() -> egui::Color32 {
    // RAL 6017 may green — "read" accent, matches playground diagnostics.
    egui::Color32::from_rgb(0x4a, 0x77, 0x29)
}

/// Deterministic per-person color chip via GORBIE's colorhash palette.
fn person_color(id: Id) -> egui::Color32 {
    colorhash::ral_categorical(id.as_ref())
}

// ── Row structs ──────────────────────────────────────────────────────

#[derive(Clone, Debug)]
struct MessageRow {
    id: Id,
    from: Id,
    to: Id,
    body: String,
    /// TAI ns of the message's `metadata::created_at` (sort key).
    created_at: Option<i128>,
    /// Canonical read markers and every additive observation attached to them.
    reads: Vec<ReadReceipt>,
}

impl MessageRow {
    fn sort_key(&self) -> i128 {
        self.created_at.unwrap_or(i128::MIN)
    }
}

#[derive(Clone, Debug)]
struct ReadReceipt {
    reader: Id,
    observations: Vec<i128>,
}

/// Everything we know about a person for UI purposes.
#[derive(Clone, Debug, Default)]
struct Person {
    alias: Option<String>,
    first_name: Option<String>,
    last_name: Option<String>,
    display_name: Option<String>,
    /// True when the relations entry carries the `operator` affinity. It only
    /// orders the reader picker and chooses its first reader; any person can
    /// be the reader.
    is_operator: bool,
}

impl Person {
    fn from_profile(profile: ProfileInput) -> Self {
        Self {
            alias: Some(profile.label),
            first_name: profile.first_name,
            last_name: profile.last_name,
            display_name: profile.display_name,
            is_operator: profile
                .affinities
                .iter()
                .any(|affinity| affinity.eq_ignore_ascii_case("operator")),
        }
    }

    /// Display name: alias > first+last > display_name > hex prefix.
    fn display(&self, fallback_id: Id) -> String {
        if let Some(a) = self.alias.as_ref() {
            if !a.trim().is_empty() {
                return a.clone();
            }
        }
        match (self.first_name.as_ref(), self.last_name.as_ref()) {
            (Some(f), Some(l)) if !f.trim().is_empty() && !l.trim().is_empty() => {
                return format!("{f} {l}");
            }
            (Some(f), _) if !f.trim().is_empty() => return f.clone(),
            (_, Some(l)) if !l.trim().is_empty() => return l.clone(),
            _ => {}
        }
        if let Some(d) = self.display_name.as_ref() {
            if !d.trim().is_empty() {
                return d.clone();
            }
        }
        id_hex(fallback_id)
    }
}

// ── Cached message query state ───────────────────────────────────────

/// A person the reader picker offers: one per settled identity.
#[derive(Clone, Debug)]
struct Reader {
    id: Id,
    name: String,
    is_operator: bool,
}

/// One reader's inbox, asked exactly as the Message operations ask it, and
/// restricted to the rows the panel draws.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ReaderView {
    /// Envelopes delivered to the reader's settled identity.
    inbox: HashSet<Id>,
    /// The part of `inbox` no anchor of that identity has acknowledged.
    unread: HashSet<Id>,
}

/// What Message delivered to `reader` and what of it is still unread: the
/// canonical `inbox` join over the reader's settled anchors, less every
/// envelope `read_ids_by` finds a receipt for. Direct mail to oneself is
/// inbox; one's own group broadcasts are not.
fn reader_view<M, R>(
    message_facts: &M,
    relation_facts: &R,
    identities: &IdentityComponents,
    reader: Id,
) -> ReaderView
where
    M: TriblePattern,
    R: TriblePattern,
{
    let anchors = settled_identity(identities, reader);
    let acknowledged = read_ids_by(message_facts, &anchors);
    let inbox: HashSet<Id> = inbox(message_facts, relation_facts, &anchors)
        .iter()
        .map(envelope_id)
        .collect();
    let unread = inbox
        .iter()
        .copied()
        .filter(|id| !acknowledged.contains(id))
        .collect();
    ReaderView { inbox, unread }
}

/// Every person once, operators first, then by name. Two profiles Relations
/// has settled as one person are one reader: they share one inbox. Two
/// distinct people who still share a name after that are told apart by their
/// full id: ids minted in the same millisecond share a long prefix, so only
/// the whole id is sure to differ.
fn build_readers(
    people: &HashMap<Id, Person>,
    identities: Option<&IdentityComponents>,
) -> Vec<Reader> {
    let mut readers: Vec<Reader> = people
        .iter()
        .map(|(&id, person)| Reader {
            id,
            name: person.display(id),
            is_operator: person.is_operator,
        })
        .collect();
    readers.sort_by(|left, right| {
        right
            .is_operator
            .cmp(&left.is_operator)
            .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
            .then_with(|| left.id.cmp(&right.id))
    });
    let mut seen = HashSet::new();
    readers.retain(|reader| {
        let key = identities
            .and_then(|identities| settled_identity(identities, reader.id).first().copied())
            .unwrap_or(reader.id);
        seen.insert(key)
    });
    let mut uses: HashMap<String, usize> = HashMap::new();
    for reader in &readers {
        *uses.entry(reader.name.to_lowercase()).or_default() += 1;
    }
    for reader in &mut readers {
        if uses[&reader.name.to_lowercase()] > 1 {
            reader.name = format!("{} · {}", reader.name, id_hex(reader.id));
        }
    }
    readers
}

/// Which subset of the stream to show.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StreamFilter {
    /// Every envelope in the collection, whoever it was for.
    All,
    /// Envelopes delivered to the selected reader.
    Inbox,
    /// Delivered to the selected reader and not acknowledged by them.
    Unread,
}

/// Whether a row belongs in the view. Without a decided reader only ALL
/// admits anything: an inbox nobody can compute is empty, never everything.
fn admits(filter: StreamFilter, scope: Option<&ReaderView>, id: Id) -> bool {
    match filter {
        StreamFilter::All => true,
        StreamFilter::Inbox => scope.map_or(false, |scope| scope.inbox.contains(&id)),
        StreamFilter::Unread => scope.map_or(false, |scope| scope.unread.contains(&id)),
    }
}

/// The rows a frame paints: the reader scope intersected with the search.
fn visible_rows<'a>(
    messages: &'a [MessageRow],
    filter: StreamFilter,
    scope: Option<&ReaderView>,
    names: &HashMap<Id, String>,
    needle: &str,
) -> Vec<&'a MessageRow> {
    messages
        .iter()
        .filter(|msg| admits(filter, scope, msg.id))
        .filter(|msg| needle.is_empty() || message_matches_search(msg, names, needle))
        .collect()
}

/// Cached canonical projections + revision markers + resolved names.
/// Rebuilt whenever the Message or Relations dataset revision changes.
struct MessagesLive {
    cached_revision: DatasetRevision,
    relations_cached_revision: Option<DatasetRevision>,
    people: HashMap<Id, Person>,
    messages: Vec<MessageRow>,
    /// Display name of every id a row paints.
    names: HashMap<Id, String>,
    readers: Vec<Reader>,
    /// Relations' settled identities, or why they could not be read; `None`
    /// when no Relations dataset was supplied.
    identities: Option<Result<IdentityComponents, String>>,
    /// Reader views asked for during this revision.
    reader_views: HashMap<Id, ReaderView>,
    diagnostics: Vec<String>,
}

impl MessagesLive {
    /// Refresh canonical Message/Relations projections from the provided
    /// dataset views.
    fn refresh(view: DatasetView<'_>, relations: Option<DatasetView<'_>>) -> Self {
        let (relations_cached_revision, people, mut diagnostics, identities) = match relations {
            Some(relations) => {
                let (people, mut diagnostics) = build_people(relations);
                let identities = IdentityComponents::from_facts(relations.facts).map_err(|error| {
                    format!("Relations identity catalog cannot classify the inbox: {error}")
                });
                if let Err(error) = &identities {
                    diagnostics.push(error.clone());
                }
                (
                    Some(relations.revision),
                    people,
                    diagnostics,
                    Some(identities),
                )
            }
            None => (None, HashMap::new(), Vec::new(), None),
        };
        let (messages, message_diagnostics) = collect_messages(view);
        diagnostics.extend(message_diagnostics);
        let readers = build_readers(
            &people,
            identities
                .as_ref()
                .and_then(|identities| identities.as_ref().ok()),
        );

        let mut live = MessagesLive {
            cached_revision: view.revision,
            relations_cached_revision,
            people,
            messages,
            names: HashMap::new(),
            readers,
            identities,
            reader_views: HashMap::new(),
            diagnostics,
        };
        let mut names = HashMap::new();
        for m in &live.messages {
            for id in [m.from, m.to]
                .into_iter()
                .chain(m.reads.iter().map(|read| read.reader))
            {
                names.entry(id).or_insert_with(|| live.display_name(id));
            }
        }
        live.names = names;
        live
    }

    /// Friendly display name for an Id, falling back to hex prefix.
    fn display_name(&self, id: Id) -> String {
        match self.people.get(&id) {
            Some(p) => p.display(id),
            None => id_hex(id),
        }
    }

    /// Compute the reader's view the first time this revision is asked for
    /// it, or say why there can be none. Frames then only read the cache.
    fn ensure_reader_view(
        &mut self,
        view: DatasetView<'_>,
        relations: Option<DatasetView<'_>>,
        reader: Id,
    ) -> Result<(), String> {
        let identities = match (&self.identities, relations) {
            (Some(Ok(identities)), Some(relations)) => (identities, relations),
            (Some(Err(error)), _) => return Err(error.clone()),
            _ => return Err("Relations is not available, so no inbox can be decided.".to_owned()),
        };
        if !self.reader_views.contains_key(&reader) {
            let (identities, relations) = identities;
            let mut scope = reader_view(view.facts, relations.facts, identities, reader);
            let drawn: HashSet<Id> = self.messages.iter().map(|m| m.id).collect();
            scope.inbox.retain(|id| drawn.contains(id));
            scope.unread.retain(|id| drawn.contains(id));
            self.reader_views.insert(reader, scope);
        }
        Ok(())
    }
}

fn build_people(relations_view: DatasetView<'_>) -> (HashMap<Id, Person>, Vec<String>) {
    let mut people = HashMap::new();
    let mut diagnostics = Vec::new();
    for (person, view) in
        relations::person_profile_views(relations_view.reader, relations_view.facts)
    {
        match view {
            ProfileView::Current { value, .. } => {
                people.insert(person, Person::from_profile(value));
            }
            ProfileView::Forked(heads) => diagnostics.push(format!(
                "Relations profile {person:x} is forked across {}",
                heads
                    .iter()
                    .map(|id| format!("{id:x}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
            ProfileView::Invalid(error) => {
                diagnostics.push(format!("Relations profile {person:x} is invalid: {error}"));
            }
        }

        match relations::lifecycle_head(relations_view.facts, person) {
            Ok(Head::Unique(snapshot)) => {
                if let Err(error) = relations::lifecycle_snapshot(relations_view.facts, snapshot) {
                    diagnostics.push(format!(
                        "Relations lifecycle {person:x} is invalid: {error}"
                    ));
                }
            }
            Ok(Head::Forked(heads)) => diagnostics.push(format!(
                "Relations lifecycle {person:x} is forked across {}",
                heads
                    .iter()
                    .map(|id| format!("{id:x}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
            Ok(Head::Missing) => diagnostics.push(format!(
                "Relations person {person:x} has no lifecycle snapshot"
            )),
            Err(error) => diagnostics.push(format!(
                "Relations lifecycle {person:x} is invalid: {error}"
            )),
        }
    }
    (people, diagnostics)
}

fn collect_messages(view: DatasetView<'_>) -> (Vec<MessageRow>, Vec<String>) {
    let mut diagnostics = Vec::new();

    // Every envelope this view answers with, and only the columns the panel
    // draws. An entity carrying fields the panel does not model still shows;
    // one missing a field it draws simply does not.
    let mut envelopes: Vec<(
        Id,
        Id,
        Id,
        message_model::TextHandle,
        message_model::IntervalValue,
    )> = find!(
        (
            id: Id,
            from: Id,
            to: Id,
            body: message_model::TextHandle,
            created_at: message_model::IntervalValue
        ),
        pattern!(view.facts, [{ ?id @
            metadata::tag: &KIND_MESSAGE_ID,
            message_attrs::from: ?from,
            message_attrs::to: ?to,
            message_attrs::body: ?body,
            metadata::created_at: ?created_at,
        }])
    )
    .collect();

    // One row per envelope, newest witness first, so a repeated field cannot
    // make the panel show one message twice or mix two witnesses' fields.
    envelopes.sort_by(|left, right| {
        left.0
            .cmp(&right.0)
            .then_with(|| interval_start(right.4).cmp(&interval_start(left.4)))
    });
    envelopes.dedup_by_key(|envelope| envelope.0);

    let mut messages: HashMap<Id, MessageRow> = HashMap::new();
    for (id, from, to, body, created_at) in &envelopes {
        let text = match message_model::read_body(view.reader, *body) {
            Ok(text) => text,
            Err(error) => {
                diagnostics.push(format!("Message {id:x} body is unavailable: {error}"));
                "⚠ body unavailable".to_owned()
            }
        };
        let created_at = match created_at.try_from_inline::<(i128, i128)>() {
            Ok((start, _)) => Some(start),
            Err(error) => {
                diagnostics.push(format!(
                    "Message {id:x} has an invalid creation interval: {error:?}"
                ));
                None
            }
        };
        messages.entry(*id).or_insert_with(|| MessageRow {
            id: *id,
            from: *from,
            to: *to,
            body: text,
            created_at,
            reads: Vec::new(),
        });
    }

    // Canonical `(message, reader)` markers, with every additive observation
    // attached to them. Observations are a set, never a scalar winner.
    let markers: Vec<(Id, Id, Id)> = find!(
        (marker: Id, message: Id, reader: Id),
        pattern!(view.facts, [{ ?marker @
            metadata::tag: &KIND_READ_ID,
            message_attrs::about_message: ?message,
            message_attrs::reader: ?reader,
        }])
    )
    .collect();

    for &(marker, message, reader) in &markers {
        let mut observations: Vec<i128> = find!(
            at: message_model::IntervalValue,
            pattern!(view.facts, [{ marker @ message_attrs::read_at: ?at }])
        )
        .filter_map(|at| match at.try_from_inline::<(i128, i128)>() {
            Ok((start, _)) => Some(start),
            Err(error) => {
                diagnostics.push(format!(
                    "Read marker {marker:x} has an invalid observation: {error:?}"
                ));
                None
            }
        })
        .collect();
        observations.sort_unstable();
        observations.dedup();
        match messages.get_mut(&message) {
            Some(row) => row.reads.push(ReadReceipt {
                reader,
                observations,
            }),
            None => diagnostics.push(format!(
                "Read marker {marker:x} names absent message {message:x}"
            )),
        }
    }

    for message in messages.values_mut() {
        message.reads.sort_by_key(|read| read.reader);
    }
    let mut messages: Vec<_> = messages.into_values().collect();
    messages.sort_by(|left, right| {
        left.sort_key()
            .cmp(&right.sort_key())
            .then_with(|| left.id.cmp(&right.id))
    });
    (messages, diagnostics)
}

// ── Widget ───────────────────────────────────────────────────────────

/// Read-only GORBIE-embeddable message panel: the collection's envelopes,
/// with an explicitly chosen reader whose inbox and unread views can be
/// shown. See the module docs for construction examples.
pub struct MessagesPanel {
    /// Rebuilt when the messages / relations revision changes.
    live: Option<MessagesLive>,
    /// Current stream filter — toggled via the ALL / INBOX / UNREAD chips.
    filter: StreamFilter,
    /// Whose inbox INBOX and UNREAD mean. `None` until a reader list first
    /// exists, when the first operator (if any) is chosen; `Some(None)` is
    /// an explicit choice of nobody.
    reader: Option<Option<Id>>,
}

impl Default for MessagesPanel {
    fn default() -> Self {
        Self {
            live: None,
            filter: StreamFilter::All,
            reader: None,
        }
    }
}

impl MessagesPanel {
    /// New read-only panel.
    pub fn new() -> Self {
        Self::default()
    }

    /// Backwards-compatibility shim: the panel no longer has an
    /// internal scroll area (the notebook's own scroll handles
    /// overflow), so a configured height is a no-op.
    pub fn with_height(self, _height: f32) -> Self {
        self
    }

    /// Render the panel. `view` is the messages dataset;
    /// `relations` is optional and, when provided, resolves names and
    /// decides whose inbox a reader has.
    pub fn render(
        &mut self,
        ctx: &mut CardCtx<'_>,
        view: DatasetView<'_>,
        relations: Option<DatasetView<'_>>,
    ) {
        ctx.section("Messages", |ctx| {
            // Refresh cached state if either logical dataset changed.
            let revision = view.revision;
            let relations_revision = relations.map(|view| view.revision);
            let need_refresh = match self.live.as_ref() {
                None => true,
                Some(l) => {
                    l.cached_revision != revision
                        || l.relations_cached_revision != relations_revision
                }
            };
            if need_refresh {
                self.live = Some(MessagesLive::refresh(view, relations));
            }

            let Some(live) = self.live.as_mut() else {
                return;
            };
            if self.reader.is_none() && !live.readers.is_empty() {
                self.reader = Some(
                    live.readers
                        .iter()
                        .find(|reader| reader.is_operator)
                        .map(|reader| reader.id),
                );
            }
            let reader = self.reader.flatten();
            let scope_error: Option<String> =
                reader.and_then(|reader| live.ensure_reader_view(view, relations, reader).err());
            let live = &*live;
            let ready_scope = reader.and_then(|reader| live.reader_views.get(&reader));
            let filter = &mut self.filter;
            let reader_choice = &mut self.reader;
            let reader_name = reader.map(|reader| {
                live.readers
                    .iter()
                    .find(|candidate| candidate.id == reader)
                    .map(|candidate| candidate.name.clone())
                    .unwrap_or_else(|| live.display_name(reader))
            });

            let messages = &live.messages;
            let names = &live.names;
            let now = now_tai_ns();
            let count = messages.len();
            let latest_age = messages
                .iter()
                .filter_map(|m| m.created_at)
                .max()
                .map(|k| format_age_key(now, k));

            // Open a notebook-wide search session — makes the bar
            // appear in the top-right and lets us filter messages by
            // body / from-name / to-name substring.
            let mut search = ctx.search();
            let needle = search.query().to_lowercase();
            let search_active = !needle.is_empty();
            let visible = visible_rows(messages, *filter, ready_scope, names, &needle);

            ctx.grid(|g| {
                for diagnostic in &live.diagnostics {
                    g.full(|ctx| render_diagnostic(ctx.ui_mut(), diagnostic));
                }

                // Header: whose inbox, the view chips, and "LAST <age>".
                // Wrapped so a narrow card stacks them instead of clipping.
                g.full(|ctx| {
                    let ui = ctx.ui_mut();
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;

                        if !live.readers.is_empty() || reader.is_some() {
                            let selected =
                                reader_name.clone().unwrap_or_else(|| "nobody".to_owned());
                            let mut choice = reader;
                            egui::ComboBox::from_id_salt("messages_reader")
                                .selected_text(
                                    egui::RichText::new(format!("INBOX OF {selected}"))
                                        .monospace()
                                        .small()
                                        .strong(),
                                )
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(&mut choice, None, "nobody");
                                    for candidate in &live.readers {
                                        let label = if candidate.is_operator {
                                            format!("{} · operator", candidate.name)
                                        } else {
                                            candidate.name.clone()
                                        };
                                        ui.selectable_value(&mut choice, Some(candidate.id), label);
                                    }
                                });
                            if choice != reader {
                                *reader_choice = Some(choice);
                                // Choosing nobody is an explicit choice of
                                // the whole stream; a person keeps the view.
                                if choice.is_none() {
                                    *filter = StreamFilter::All;
                                }
                            }
                        }

                        if reader.is_some() || *filter != StreamFilter::All {
                            let (inbox_label, unread_label) = match ready_scope {
                                Some(scope) => (
                                    format!("\u{1F4E5} INBOX {}", scope.inbox.len()),
                                    format!("UNREAD {}", scope.unread.len()),
                                ),
                                None => ("\u{1F4E5} INBOX ?".to_owned(), "UNREAD ?".to_owned()),
                            };
                            for (chip, label) in [
                                (StreamFilter::All, format!("ALL {count}")),
                                (StreamFilter::Inbox, inbox_label),
                                (StreamFilter::Unread, unread_label),
                            ] {
                                if render_filter_chip(ui, &label, *filter == chip) {
                                    *filter = chip;
                                }
                            }
                        } else {
                            ui.label(
                                egui::RichText::new(format!("{count} MESSAGES"))
                                    .monospace()
                                    .strong()
                                    .small()
                                    .color(color_muted(ui)),
                            );
                        }

                        if let Some(age) = latest_age.as_ref() {
                            ui.label(
                                egui::RichText::new(format!("LAST {}", age.to_uppercase()))
                                    .monospace()
                                    .small()
                                    .strong()
                                    .color(color_muted(ui)),
                            );
                        }
                    });
                });

                if messages.is_empty() {
                    g.full(|ctx| {
                        render_messages_empty_state(ctx.ui_mut(), "No messages yet.", None);
                    });
                    return;
                }

                if visible.is_empty() {
                    let name = reader_name.clone().unwrap_or_else(|| "nobody".to_owned());
                    let (headline, hint) = if *filter == StreamFilter::All {
                        ("No message matches the search.".to_owned(), None)
                    } else if let Some(reason) = &scope_error {
                        (reason.clone(), Some("ALL shows every message."))
                    } else if ready_scope.is_none() {
                        (
                            "Choose whose inbox to show.".to_owned(),
                            Some("ALL shows every message."),
                        )
                    } else if search_active {
                        (
                            format!(
                                "No message in this view of {name}'s inbox matches the search."
                            ),
                            None,
                        )
                    } else if *filter == StreamFilter::Inbox {
                        (
                            format!("Nothing here was delivered to {name}."),
                            Some("ALL shows every message."),
                        )
                    } else {
                        (
                            format!("{name} has no unread messages."),
                            Some("INBOX shows what they have read; ALL shows every message."),
                        )
                    };
                    g.full(|ctx| {
                        render_messages_empty_state(ctx.ui_mut(), &headline, hint);
                    });
                    return;
                }

                // One grid cell per message; the notebook's own scroll
                // area handles overflow. No nested ScrollArea + no
                // arrival/stickiness state machine — the viewer is
                // read-only, so the user just scrolls the notebook.
                for msg in visible {
                    let match_info = if search_active {
                        Some(search.report(egui::Id::new(("messages_match", msg.id))))
                    } else {
                        None
                    };
                    let is_focused = match_info.as_ref().map_or(false, |i| i.is_focused);
                    let msg_is_inbox =
                        ready_scope.map_or(false, |scope| scope.inbox.contains(&msg.id));
                    let msg_is_unread =
                        ready_scope.map_or(false, |scope| scope.unread.contains(&msg.id));
                    g.full(|ctx| {
                        let ui = ctx.ui_mut();
                        let pre_y = ui.cursor().min.y;
                        render_message(
                            ui,
                            msg,
                            now,
                            names,
                            &needle,
                            is_focused,
                            msg_is_inbox,
                            msg_is_unread,
                        );
                        if let Some(info) = match_info {
                            if info.should_scroll_to {
                                let post_y = ui.cursor().min.y;
                                let msg_rect = egui::Rect::from_min_max(
                                    egui::pos2(ui.min_rect().left(), pre_y),
                                    egui::pos2(ui.min_rect().right(), post_y),
                                );
                                ui.scroll_to_rect(msg_rect, Some(egui::Align::Center));
                            }
                        }
                    });
                }
            });
        });
    }
}

// ── Row rendering ────────────────────────────────────────────────────

/// True if the message's body, sender display name, or recipient
/// display name contains the (lowercased) needle.
fn message_matches_search(msg: &MessageRow, names: &HashMap<Id, String>, needle: &str) -> bool {
    if msg.body.to_lowercase().contains(needle) {
        return true;
    }
    for id in [msg.from, msg.to] {
        if let Some(name) = names.get(&id) {
            if name.to_lowercase().contains(needle) {
                return true;
            }
        }
    }
    false
}

/// Toggle chip for the stream filter. Active chip fills with RAL 1003
/// signal yellow; inactive renders on the frame colour. Returns true
/// on click.
fn render_filter_chip(ui: &mut egui::Ui, label: &str, active: bool) -> bool {
    let (fill, text) = if active {
        let fill = egui::Color32::from_rgb(0xf7, 0xba, 0x0b); // RAL 1003
        (fill, colorhash::text_color_on(fill))
    } else {
        (color_frame(ui), color_muted(ui))
    };
    let resp = ui.add(
        egui::Button::new(
            egui::RichText::new(label)
                .monospace()
                .small()
                .strong()
                .color(text),
        )
        .fill(fill)
        .corner_radius(egui::CornerRadius::ZERO)
        .min_size(egui::vec2(0.0, 18.0)),
    );
    resp.clicked()
}

/// Small filled badge used for 📥 INBOX / NEW markers in the bubble
/// header row.
fn render_badge(ui: &mut egui::Ui, label: &str, fill: egui::Color32) {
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

#[allow(clippy::too_many_arguments)]
fn render_message(
    ui: &mut egui::Ui,
    msg: &MessageRow,
    now: Option<i128>,
    names: &HashMap<Id, String>,
    // Lowercased search needle ("" = no search).
    search_needle: &str,
    // True when this bubble is the bar's currently-focused match;
    // makes every needle occurrence inside render with the double
    // underline (same emphasis the typst widget uses).
    focused: bool,
    // True when the envelope was delivered to the selected reader — gets
    // an 📥 badge so their mail stands out in the ALL stream.
    is_inbox: bool,
    // True when the selected reader has not acknowledged it — gets a NEW
    // badge in RAL 1003.
    is_unread: bool,
) {
    let bubble_fill = ui.visuals().window_fill;
    let from_color = person_color(msg.from);
    let to_color = person_color(msg.to);
    // Sender/recipient stripes flank the bubble (goals-card idiom).
    // Width 18 fits a 9-pt monospace name rotated 90°. Inner content
    // is inset on both sides to leave room.
    const STRIPE_WIDTH: f32 = 18.0;
    const STRIPE_GAP: f32 = 8.0;
    const STROKE_INSET: f32 = 1.0;

    ui.vertical(|ui| {
        let inner_margin = egui::Margin {
            left: (STROKE_INSET + STRIPE_WIDTH + STRIPE_GAP) as i8,
            right: (STROKE_INSET + STRIPE_WIDTH + STRIPE_GAP) as i8,
            top: 6,
            bottom: 6,
        };
        let frame_resp = egui::Frame::NONE
            .fill(bubble_fill)
            .stroke(egui::Stroke::new(STROKE_INSET, color_frame(ui)))
            // Hard offset shadow + sharp corners: same paper-card idiom
            // goals use, giving the bubble physical "lift" instead
            // of a backlit LCD look.
            .shadow(egui::epaint::Shadow {
                offset: [2, 2],
                blur: 0,
                spread: 0,
                color: egui::Color32::from_black_alpha(48),
            })
            .corner_radius(egui::CornerRadius::ZERO)
            .inner_margin(inner_margin)
            .show(ui, |ui| {
                // Header row: just the age, right-aligned. Sender/recipient
                // are conveyed via the colored side stripes painted after
                // the Frame returns — no need for in-header chips.
                //
                // `Align::Min` on the cross-axis (top) so the layout
                // doesn't try to fill the cell's available_rect.height —
                // with frame-delayed cell sizing, that fill would feed
                // back into next frame's larger cell, growing forever.
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                    let (age, hover) = match msg.created_at {
                        Some(k) => (format_age_key(now, k), Some(format_timestamp_key(k))),
                        None => ("-".to_string(), None),
                    };
                    let resp = ui.label(
                        egui::RichText::new(age)
                            .monospace()
                            .small()
                            .color(color_muted(ui)),
                    );
                    if let Some(h) = hover {
                        resp.on_hover_text(h);
                    }

                    // Inbox badges flow in from the LEFT edge of this
                    // right-to-left row, i.e. they render before the
                    // age. NEW (RAL 1003) only while the selected reader
                    // hasn't read-receipted; 📥 marks their mail so it
                    // stands out in the ALL stream.
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Min), |ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        if is_inbox {
                            render_badge(
                                ui,
                                "\u{1F4E5} INBOX",
                                egui::Color32::from_rgb(0x23, 0x7f, 0x52), // RAL 6032
                            );
                        }
                        if is_unread {
                            render_badge(
                                ui,
                                "NEW",
                                egui::Color32::from_rgb(0xf7, 0xba, 0x0b), // RAL 1003
                            );
                        }
                    });
                });

                ui.add_space(2.0);

                // Body. When a search is active, occurrences of the needle
                // are underlined inline; the bar's focused match gets a
                // second underline overlay via `highlight_label`.
                let base = egui::TextFormat {
                    font_id: egui::TextStyle::Body.resolve(ui.style()),
                    color: ui.visuals().text_color(),
                    ..Default::default()
                };
                GORBIE::search::highlight_label(ui, &msg.body, search_needle, base, focused);

                // Read receipts — compact "✓✓ NameA · NameB · 2h" line in
                // the may-green accent. Newest receipt's age is used as the
                // overall age; individual ages show on hover.
                if !msg.reads.is_empty() {
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        ui.label(
                            egui::RichText::new("\u{2713}\u{2713}")
                                .small()
                                .color(color_read()),
                        );
                        let mut first = true;
                        for read in &msg.reads {
                            if !first {
                                ui.label(
                                    egui::RichText::new("\u{00b7}")
                                        .small()
                                        .color(color_muted(ui)),
                                );
                            }
                            first = false;
                            let name = names
                                .get(&read.reader)
                                .cloned()
                                .unwrap_or_else(|| id_hex(read.reader));
                            // Tint each reader name with its own person
                            // color so the reader list matches the
                            // sender/recipient chips above.
                            let response = ui.label(
                                egui::RichText::new(name)
                                    .small()
                                    .color(person_color(read.reader)),
                            );
                            let hover = if read.observations.is_empty() {
                                "read · no timestamp observation".to_owned()
                            } else {
                                read.observations
                                    .iter()
                                    .map(|timestamp| {
                                        format!(
                                            "read {} · {}",
                                            format_age_key(now, *timestamp),
                                            format_timestamp_key(*timestamp),
                                        )
                                    })
                                    .collect::<Vec<_>>()
                                    .join("\n")
                            };
                            response.on_hover_text(hover);
                        }
                        // Most recent observation is a compact presentation
                        // summary; every observation remains visible on hover.
                        if let Some(newest_ts) = msg
                            .reads
                            .iter()
                            .flat_map(|read| read.observations.iter())
                            .max()
                        {
                            ui.label(
                                egui::RichText::new(format!(
                                    "\u{00b7} {}",
                                    format_age_key(now, *newest_ts)
                                ))
                                .small()
                                .color(color_muted(ui)),
                            );
                        }
                    });
                }

                // Short id footer.
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new(id_hex(msg.id))
                            .monospace()
                            .small()
                            .color(color_muted(ui)),
                    );
                });
            });

        // ── Sender / recipient stripes (goals-card idiom) ─────────────
        //
        // After the Frame has measured + painted, lay two colored stripes
        // along the bubble's left and right edges (inset by the stroke so
        // the 1px outline draws around them). Each stripe carries the
        // person's monospace name rotated 90° — sender top-down on the
        // left, recipient bottom-up on the right — so the bubble reads
        // like an envelope: FROM ➝ TO without any in-body chips eating
        // the header.
        let outer = frame_resp.response.rect;
        let from_name = names
            .get(&msg.from)
            .cloned()
            .unwrap_or_else(|| id_hex(msg.from));
        let to_name = names
            .get(&msg.to)
            .cloned()
            .unwrap_or_else(|| id_hex(msg.to));
        paint_party_stripe(
            ui.painter(),
            outer,
            StripeSide::Left,
            from_color,
            &from_name.to_uppercase(),
        );
        paint_party_stripe(
            ui.painter(),
            outer,
            StripeSide::Right,
            to_color,
            &to_name.to_uppercase(),
        );
    });
}

#[derive(Clone, Copy)]
enum StripeSide {
    Left,
    Right,
}

/// Paint a goals-style colored stripe along one vertical edge of
/// `outer`, with `label` rendered as monospace rotated 90°. The text
/// is skipped when the stripe is too short to hold the glyphs (avoids
/// overflowing into the bubble body on one-line messages).
fn paint_party_stripe(
    painter: &egui::Painter,
    outer: egui::Rect,
    side: StripeSide,
    color: egui::Color32,
    label: &str,
) {
    const STRIPE_WIDTH: f32 = 18.0;
    const STROKE_INSET: f32 = 1.0;
    let stripe_min = match side {
        StripeSide::Left => outer.min + egui::vec2(STROKE_INSET, STROKE_INSET),
        StripeSide::Right => egui::pos2(
            outer.right() - STROKE_INSET - STRIPE_WIDTH,
            outer.top() + STROKE_INSET,
        ),
    };
    let stripe_rect = egui::Rect::from_min_size(
        stripe_min,
        egui::vec2(STRIPE_WIDTH, outer.height() - 2.0 * STROKE_INSET),
    );
    painter.rect_filled(stripe_rect, egui::CornerRadius::ZERO, color);

    let font = egui::FontId::monospace(9.0);
    let text_color = colorhash::text_color_on(color);
    let galley = painter.layout_no_wrap(label.to_string(), font, text_color);
    // Need height for the glyphs + a little breathing room.
    if galley.size().x + 6.0 > stripe_rect.height() {
        return;
    }
    let gh = galley.size().y;
    let mut text_shape = match side {
        StripeSide::Left => {
            // 90° clockwise rotation: text reads top-to-bottom. egui's
            // `TextShape::angle = +π/2` rotates around `pos` such that
            // the galley extends LEFT and DOWN from `pos`. So `pos`
            // sits on the right edge of where the text should appear.
            let pos = egui::pos2(
                stripe_rect.left() + (STRIPE_WIDTH + gh) * 0.5,
                stripe_rect.top() + 5.0,
            );
            let mut s = egui::epaint::TextShape::new(pos, galley, text_color);
            s.angle = std::f32::consts::FRAC_PI_2;
            s
        }
        StripeSide::Right => {
            // 90° counter-clockwise (bottom-to-top read) so the
            // recipient name visually faces the sender across the
            // bubble. `angle = -π/2` rotates around `pos` such that
            // the galley extends RIGHT and UP — so `pos` sits at the
            // left edge of where the rotated text should appear.
            let pos = egui::pos2(
                stripe_rect.left() + (STRIPE_WIDTH - gh) * 0.5,
                stripe_rect.bottom() - 5.0,
            );
            let mut s = egui::epaint::TextShape::new(pos, galley, text_color);
            s.angle = -std::f32::consts::FRAC_PI_2;
            s
        }
    };
    text_shape.fallback_color = text_color;
    painter.add(text_shape);
}

fn render_diagnostic(ui: &mut egui::Ui, message: &str) {
    let accent = egui::Color32::from_rgb(0xe6, 0x32, 0x46);
    egui::Frame::NONE
        .fill(accent.gamma_multiply(0.12))
        .stroke(egui::Stroke::new(1.0, accent))
        .corner_radius(egui::CornerRadius::ZERO)
        .inner_margin(egui::Margin::symmetric(8, 6))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label(
                egui::RichText::new(format!("⚠ {message}"))
                    .monospace()
                    .small()
                    .color(ui.visuals().text_color()),
            );
        });
}

/// Centered empty-state block with an envelope glyph, a headline
/// message, and an optional muted sub-line. Used whenever the
/// messages panel has nothing to show.
fn render_messages_empty_state(ui: &mut egui::Ui, headline: &str, hint: Option<&str>) {
    ui.add_space(24.0);
    ui.vertical_centered(|ui| {
        ui.label(
            egui::RichText::new("\u{2709}")
                .size(32.0)
                .color(color_muted(ui)),
        );
        ui.add_space(6.0);
        ui.label(
            egui::RichText::new(headline)
                .monospace()
                .small()
                .strong()
                .color(color_muted(ui)),
        );
        if let Some(h) = hint {
            ui.add_space(2.0);
            ui.label(egui::RichText::new(h).small().color(color_muted(ui)));
        }
    });
    ui.add_space(24.0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_relation_profile_controls_name_and_operator_classification() {
        let person = Person::from_profile(ProfileInput {
            label: "Example".to_owned(),
            aliases: vec!["sample".to_owned()],
            affinities: vec!["Operator".to_owned()],
            first_name: Some("Example".to_owned()),
            ..ProfileInput::default()
        });

        let id = Id::new([1; 16]).unwrap();
        assert_eq!(person.display(id), "Example");
        assert!(person.is_operator);
    }

    #[test]
    fn read_marker_without_observation_remains_visible() {
        let reader = Id::new([2; 16]).unwrap();
        let message = MessageRow {
            id: Id::new([3; 16]).unwrap(),
            from: Id::new([4; 16]).unwrap(),
            to: reader,
            body: "hello".to_owned(),
            created_at: None,
            reads: vec![ReadReceipt {
                reader,
                observations: Vec::new(),
            }],
        };

        assert_eq!(message.reads.len(), 1);
        assert_eq!(message.reads[0].reader, reader);
        assert!(message.reads[0].observations.is_empty());
    }

    use crate::message as message_model;
    use triblespace::prelude::*;

    fn test_id(byte: u8) -> Id {
        Id::new([byte; 16]).unwrap()
    }

    fn at(seconds: f64) -> message_model::IntervalValue {
        let epoch = hifitime::Epoch::from_tai_seconds(seconds);
        (epoch, epoch).try_to_inline().unwrap()
    }

    fn body() -> message_model::TextHandle {
        "body".to_owned().to_blob().get_handle()
    }

    fn person_anchor(person: Id) -> TribleSet {
        entity! { ExclusiveId::force_ref(&person) @
            metadata::tag: &crate::schemas::relations::KIND_PERSON_ID
        }
        .into_facts()
    }

    fn row(id: Id, from: Id, to: Id, text: &str) -> MessageRow {
        MessageRow {
            id,
            from,
            to,
            body: text.to_owned(),
            created_at: None,
            reads: Vec::new(),
        }
    }

    /// Two members of one group, one self-addressed note and one broadcast
    /// from A herself: the colony's ordinary shapes, all synthetic.
    struct Fixture {
        group: Id,
        a: Id,
        b: Id,
        sender: Id,
        group_message: Id,
        self_note: Id,
        own_broadcast: Id,
        messages: TribleSet,
        relations: TribleSet,
        identities: IdentityComponents,
    }

    fn fixture() -> Fixture {
        let (a, b, sender, group) = (test_id(0x51), test_id(0x52), test_id(0x53), test_id(0x54));
        let mut relations = TribleSet::new();
        for person in [a, b, sender] {
            relations += person_anchor(person);
        }
        let snapshot = relations::group_snapshot_fragment(group, "pair", &[a, b], &[]).unwrap();
        let audience = snapshot.root().unwrap();
        relations += snapshot.into_facts();
        let basis = Some(crate::schemas::message::GROUP_SNAPSHOT_BASIS_WITNESSED);

        let to_group =
            message_model::envelope_fragment(sender, group, body(), at(1.0), Some(audience), basis);
        let self_note = message_model::envelope_fragment(a, a, body(), at(2.0), None, None);
        let own_broadcast =
            message_model::envelope_fragment(a, group, body(), at(3.0), Some(audience), basis);
        let ids = (
            to_group.root().unwrap(),
            self_note.root().unwrap(),
            own_broadcast.root().unwrap(),
        );
        let mut messages =
            to_group.into_facts() + self_note.into_facts() + own_broadcast.into_facts();
        // A read the group message; B did not.
        messages += message_model::read_fragment(ids.0, a, Some(at(4.0)))
            .0
            .into_facts();
        let identities = IdentityComponents::from_facts(&relations).unwrap();
        Fixture {
            group,
            a,
            b,
            sender,
            group_message: ids.0,
            self_note: ids.1,
            own_broadcast: ids.2,
            messages,
            relations,
            identities,
        }
    }

    fn set(ids: &[Id]) -> HashSet<Id> {
        ids.iter().copied().collect()
    }

    #[test]
    fn one_group_message_is_read_for_one_member_and_unread_for_the_other() {
        let f = fixture();
        let for_a = reader_view(&f.messages, &f.relations, &f.identities, f.a);
        let for_b = reader_view(&f.messages, &f.relations, &f.identities, f.b);

        assert!(for_a.inbox.contains(&f.group_message));
        assert!(!for_a.unread.contains(&f.group_message));
        assert!(for_b.inbox.contains(&f.group_message));
        assert!(for_b.unread.contains(&f.group_message));
        // The sender is not a member: nothing of the group send is theirs.
        assert!(
            reader_view(&f.messages, &f.relations, &f.identities, f.sender)
                .inbox
                .is_empty()
        );
    }

    #[test]
    fn self_addressed_mail_is_inbox_and_own_broadcast_is_not() {
        let f = fixture();
        let for_a = reader_view(&f.messages, &f.relations, &f.identities, f.a);
        assert_eq!(for_a.inbox, set(&[f.group_message, f.self_note]));
        assert_eq!(for_a.unread, set(&[f.self_note]));
        assert!(!for_a.inbox.contains(&f.own_broadcast));
        // B is in the snapshot A broadcast to, so it reached B, unread.
        let for_b = reader_view(&f.messages, &f.relations, &f.identities, f.b);
        assert_eq!(for_b.inbox, set(&[f.group_message, f.own_broadcast]));
        assert_eq!(for_b.unread, set(&[f.group_message, f.own_broadcast]));
    }

    #[test]
    fn an_empty_unread_view_stays_empty_and_all_still_shows_everything() {
        let mut f = fixture();
        f.messages += message_model::read_fragment(f.self_note, f.a, None)
            .0
            .into_facts();
        let scope = reader_view(&f.messages, &f.relations, &f.identities, f.a);
        assert!(scope.unread.is_empty());

        let rows = vec![
            row(f.group_message, f.sender, f.group, "group"),
            row(f.self_note, f.a, f.a, "note"),
            row(f.own_broadcast, f.a, f.group, "broadcast"),
        ];
        let names = HashMap::new();
        assert!(visible_rows(&rows, StreamFilter::Unread, Some(&scope), &names, "").is_empty());
        assert_eq!(
            visible_rows(&rows, StreamFilter::Inbox, Some(&scope), &names, "").len(),
            2
        );
        assert_eq!(
            visible_rows(&rows, StreamFilter::All, Some(&scope), &names, "").len(),
            3
        );
        // An inbox nobody could decide is empty, never the whole stream.
        assert!(visible_rows(&rows, StreamFilter::Unread, None, &names, "").is_empty());
        assert!(visible_rows(&rows, StreamFilter::Inbox, None, &names, "").is_empty());
    }

    #[test]
    fn search_intersects_the_reader_scope() {
        let f = fixture();
        let scope = reader_view(&f.messages, &f.relations, &f.identities, f.b);
        let rows = vec![
            row(f.group_message, f.sender, f.group, "lantern in the hall"),
            row(f.self_note, f.a, f.a, "lantern note"),
            row(f.own_broadcast, f.a, f.group, "quiet broadcast"),
        ];
        let names: HashMap<Id, String> = [
            (f.a, "ada".to_owned()),
            (f.b, "ben".to_owned()),
            (f.sender, "sam".to_owned()),
        ]
        .into_iter()
        .collect();
        let ids = |rows: Vec<&MessageRow>| rows.iter().map(|m| m.id).collect::<Vec<_>>();

        // "lantern" matches two rows; only one of them is B's unread mail.
        assert_eq!(
            ids(visible_rows(
                &rows,
                StreamFilter::Unread,
                Some(&scope),
                &names,
                "lantern"
            )),
            vec![f.group_message]
        );
        assert_eq!(
            ids(visible_rows(
                &rows,
                StreamFilter::All,
                Some(&scope),
                &names,
                "lantern"
            )),
            vec![f.group_message, f.self_note]
        );
        // A name matches through the names map, still inside the scope.
        assert_eq!(
            ids(visible_rows(
                &rows,
                StreamFilter::Inbox,
                Some(&scope),
                &names,
                "sam"
            )),
            vec![f.group_message]
        );
        assert_eq!(
            ids(visible_rows(
                &rows,
                StreamFilter::Unread,
                Some(&scope),
                &names,
                "quiet"
            )),
            vec![f.own_broadcast]
        );
        // A's self-note matches "lantern" but was never B's.
        assert!(visible_rows(&rows, StreamFilter::Inbox, Some(&scope), &names, "note").is_empty());
    }

    #[test]
    fn every_person_can_be_the_reader_operators_first_and_settled_once() {
        let (op, zooid, twin) = (test_id(0x61), test_id(0x62), test_id(0x63));
        let person = |label: &str, operator: bool| {
            Person::from_profile(ProfileInput {
                label: label.to_owned(),
                affinities: if operator {
                    vec!["operator".to_owned()]
                } else {
                    vec!["zooid".to_owned()]
                },
                ..ProfileInput::default()
            })
        };
        let people: HashMap<Id, Person> = [
            (zooid, person("astra", false)),
            (op, person("zed", true)),
            (twin, person("astra-two", false)),
        ]
        .into_iter()
        .collect();

        let readers = build_readers(&people, None);
        assert_eq!(
            readers.iter().map(|r| r.id).collect::<Vec<_>>(),
            vec![op, zooid, twin]
        );
        assert!(readers[0].is_operator && !readers[1].is_operator);

        let mut relations = TribleSet::new();
        for id in [op, zooid, twin] {
            relations += person_anchor(id);
        }
        relations += relations::identity_verdict_fragment(zooid, twin, true, &[])
            .unwrap()
            .into_facts();
        let identities = IdentityComponents::from_facts(&relations).unwrap();
        let readers = build_readers(&people, Some(&identities));
        assert_eq!(
            readers.iter().map(|r| r.id).collect::<Vec<_>>(),
            vec![op, zooid]
        );
        assert_eq!(readers[1].name, "astra");
    }

    #[test]
    fn two_distinct_people_with_one_name_are_two_distinguishable_readers() {
        // Same-millisecond ids share a prefix; these differ only in their
        // last byte, so any shortened suffix would print the same text twice.
        let mut last = [0x64; 16];
        let first = Id::new(last).unwrap();
        last[15] = 0x65;
        let second = Id::new(last).unwrap();
        let other = test_id(0x66);
        let person = |label: &str| {
            Person::from_profile(ProfileInput {
                label: label.to_owned(),
                affinities: vec!["operator".to_owned()],
                ..ProfileInput::default()
            })
        };
        let people: HashMap<Id, Person> = [
            (first, person("Sam")),
            (second, person("sam")),
            (other, person("Ada")),
        ]
        .into_iter()
        .collect();
        let mut relations = TribleSet::new();
        for id in [first, second, other] {
            relations += person_anchor(id);
        }
        let identities = IdentityComponents::from_facts(&relations).unwrap();
        let readers = build_readers(&people, Some(&identities));

        assert_eq!(readers.len(), 3);
        let names: Vec<&str> = readers.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names[0], "Ada");
        assert_ne!(names[1].to_lowercase(), names[2].to_lowercase());
        let mut suffixed: Vec<String> = names[1..].iter().map(|name| name.to_lowercase()).collect();
        suffixed.sort();
        assert_eq!(
            suffixed,
            vec![
                format!("sam · {}", id_hex(first)),
                format!("sam · {}", id_hex(second))
            ]
        );
    }
}
