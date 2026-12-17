//! `archive thread --compact`: a thread's newest records, small enough to read
//! whole.
//!
//! The view walks back from the thread's start, newest first, and renders
//! each node as one short record: text as it was said (long text cut, with
//! its size), a tool call as its name and the start of its arguments, and a
//! tool result or any other large body as its node and byte count only, so
//! `archive show <node>` reads that exact one. Thinking and sealed reasoning
//! are left out. The walk stops at the first record that would take the
//! output past its byte cap, before reading anything older, and the view
//! names where it stopped so a further read can go on from there.

use super::*;

/// The cap `--compact` applies when none is given: about eight thousand
/// tokens.
pub const DEFAULT_MAX_BYTES: usize = 32 * 1024;
/// The smallest cap a compact read takes: room for the lines that say what
/// it shows and one short record.
pub const MIN_MAX_BYTES: usize = 1024;
/// Room kept for the summary line before the records.
const SUMMARY_ROOM: usize = 400;
/// How much of a tool call's arguments, an event or a short result shows.
const GIST: usize = 200;

/// The prefix of `text` of at most `max` bytes that ends on a character
/// boundary.
fn head(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// One line: newlines as spaces, at most `max` bytes, `...` when cut.
fn gist(text: &str, max: usize) -> String {
    let cut = head(text, max);
    let mut line: String = cut
        .chars()
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .collect();
    if cut.len() < text.len() {
        line.push_str("...");
    }
    line
}

/// A tool call's name and the start of its arguments. Importers keep calls
/// as canonical JSON of their own shapes (`{"name","input"}`,
/// `{"name","arguments"}`, a list of `{"function":{...}}`); anything else
/// shows as text.
fn call_gist(text: &str) -> String {
    fn one(call: &serde_json::Value) -> Option<String> {
        let call = call.get("function").unwrap_or(call);
        let name = call.get("name")?.as_str()?;
        let arguments = ["input", "arguments", "args", "parameters"]
            .iter()
            .find_map(|key| call.get(*key))
            .map(|value| match value {
                serde_json::Value::String(text) => text.clone(),
                value => value.to_string(),
            })
            .unwrap_or_default();
        Some(format!("{name} {}", gist(&arguments, GIST)))
    }
    // A call too large to parse cheaply shows its raw start.
    if text.len() <= 1 << 20 {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(text) {
            let named = match &value {
                serde_json::Value::Array(calls) => calls
                    .iter()
                    .map(one)
                    .collect::<Option<Vec<_>>>()
                    .map(|calls| calls.join("; ")),
                call => one(call),
            };
            if let Some(named) = named {
                return named;
            }
        }
    }
    gist(text, GIST)
}

/// One node as a compact record, or `None` when it holds only reasoning.
fn record(
    facts: &FactArchive,
    reader: &PileSnapshot,
    block: Id,
    text_max: usize,
    visibility: Guard,
) -> Result<Option<String>> {
    let time = find!(
        value: (i128, i128),
        pattern!(facts, [{ block @ archive_schema::block::timestamp: ?value }])
    )
    .min()
    .map(|(lower, _)| utc(lower))
    .unwrap_or_else(|| "untimed".to_owned());
    let mut out = format!("{block:X} {time}\n");
    match visibility {
        Guard::Withhold(line) => {
            writeln!(out, "{line}")?;
            return Ok(Some(out));
        }
        Guard::Note(line) => writeln!(out, "{line}")?,
        Guard::Clear => {}
    }
    let read = format!("`archive show {block:X}`");
    let held: BTreeSet<(Id, Id, Id)> = find!(
        (fact: Id, modality: Id, direction: Id),
        pattern!(facts, [
            { block @ archive_schema::block::holds: ?fact },
            { ?fact @ archive_schema::content_fact::modality: ?modality,
                archive_schema::content_fact::direction: ?direction },
        ])
    )
    .collect();
    let mut shown = false;
    for (fact, modality, direction) in held {
        use archive_schema::content_fact::modality as m;
        if modality == m::THINKING {
            continue;
        }
        shown = true;
        let direction = if direction == archive_schema::content_fact::direction::OUT {
            "out"
        } else {
            "in"
        };
        let kind = if modality == m::TEXT {
            "text".to_owned()
        } else if modality == m::TOOL_CALL {
            "call".to_owned()
        } else if modality == m::TOOL_RESULT {
            "result".to_owned()
        } else {
            entity_label(facts, reader, modality, "modality")?
        };
        for payload in find!(
            text: TextHandle,
            pattern!(facts, [{ fact @ archive_schema::content_fact::payload: ?text }])
        ) {
            // Read in place: only what is shown is copied.
            let text: View<str> = reader.get(payload).context("read Archive text")?;
            let text: &str = &text;
            let size = text.len();
            if modality == m::TEXT {
                let shown = head(text, text_max);
                writeln!(out, "{direction} text:")?;
                for line in shown.lines() {
                    writeln!(out, "  {line}")?;
                }
                if shown.len() < size {
                    writeln!(out, "  ... {size} bytes in all: {read}")?;
                }
            } else if modality == m::TOOL_CALL {
                write!(out, "{direction} call {}", call_gist(text))?;
                if size > GIST {
                    write!(out, " ({size} bytes: {read})")?;
                }
                writeln!(out)?;
            } else if size <= GIST {
                writeln!(out, "{direction} {kind}: {}", gist(text, GIST))?;
            } else {
                writeln!(out, "{direction} {kind}: {size} bytes: {read}")?;
            }
        }
        for blob in find!(
            blob: RawHandle,
            pattern!(facts, [{ fact @ archive_schema::content_fact::blob: ?blob }])
        ) {
            let size = reader
                .get::<anybytes::Bytes, _>(blob)
                .map(|bytes| bytes.len().to_string())
                .unwrap_or_else(|_| "unread".to_owned());
            writeln!(
                out,
                "{direction} {kind}: resident blob, {size} bytes: {read}"
            )?;
        }
        for pointer in find!(
            pointer: TextHandle,
            pattern!(facts, [{ fact @ archive_schema::content_fact::asset_pointer: ?pointer }])
        ) {
            writeln!(
                out,
                "{direction} {kind}: external {}",
                gist(&read_text(reader, pointer)?, GIST)
            )?;
        }
    }
    Ok(shown.then_some(out))
}

/// What `archive thread --compact` showed.
#[derive(Debug)]
pub(super) struct Compact {
    /// Reading order, roots first, each with its record.
    pub records: Vec<(Id, String)>,
    /// Nodes walked that hold only reasoning, left out.
    pub reasoning: usize,
    /// Nodes reached but not taken: where an older read goes on.
    pub left_out: BTreeSet<Id>,
}

/// The thread's newest records from `starts`, newest first along
/// `previous` (breadth-first, ids in order within a step, as
/// [`thread_tail`]), until the next record would pass `budget` bytes. No
/// node older than the first one that does not fit is read.
pub(super) fn compact_thread(
    facts: &FactArchive,
    reader: &PileSnapshot,
    starts: BTreeSet<Id>,
    budget: usize,
    reading: Reading<'_>,
) -> Result<Compact> {
    // Long text keeps a quarter of the room, so one message never fills it.
    let text_max = (budget / 4).max(256);
    // Thousands of wake calls and results can form one uninterrupted turn.
    // Find affected nodes once, then recover the exact notice only where needed.
    let stopped = classifier_stopped(facts);
    let mut parents = BTreeMap::<Id, BTreeSet<Id>>::new();
    let mut rendered = BTreeMap::<Id, String>::new();
    let mut used = 0;
    let mut reasoning = 0;
    let mut step = starts.clone();
    'walk: while !step.is_empty() {
        let mut next = BTreeSet::new();
        for block in step {
            if parents.contains_key(&block) {
                continue;
            }
            let visibility = if stopped.contains(&block) {
                guard(facts, reader, block, reading)?
            } else {
                Guard::Clear
            };
            let record = record(facts, reader, block, text_max, visibility)?;
            let size = record.as_ref().map_or(0, |record| record.len() + 4);
            if used + size > budget {
                break 'walk;
            }
            used += size;
            match record {
                Some(record) => {
                    rendered.insert(block, record);
                }
                None => reasoning += 1,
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
    let left_out: BTreeSet<Id> = parents
        .values()
        .flatten()
        .chain(starts.iter())
        .filter(|block| !parents.contains_key(*block))
        .copied()
        .collect();
    let records = reading_order(&parents)?
        .into_iter()
        .filter_map(|block| rendered.remove(&block).map(|record| (block, record)))
        .collect();
    Ok(Compact {
        records,
        reasoning,
        left_out,
    })
}

pub(super) fn run_thread_compact(
    storage: ArchiveStorage<'_>,
    prefix: &str,
    max_bytes: usize,
    reading: Reading<'_>,
    out: &mut Out<'_>,
) -> Result<()> {
    if max_bytes < MIN_MAX_BYTES {
        bail!("a compact thread needs --max-bytes of at least {MIN_MAX_BYTES}");
    }
    let observed = storage.load()?;
    let facts = storage.read_facts(&observed, out)?;
    let mut budget = max_bytes - SUMMARY_ROOM;
    let leaf;
    let prefix = match conversation::Locator::parse(prefix) {
        Some(locator) => {
            let (node, line) = conversation::conversation_leaf(&facts, &locator)?;
            budget = budget.saturating_sub(line.len() + 1);
            out.line(line)?;
            leaf = format!("{node:X}");
            leaf.as_str()
        }
        None => prefix,
    };
    let compact = compact_thread(
        &facts,
        observed.snapshot(),
        thread_starts(&facts, prefix)?,
        budget,
        reading,
    )?;
    let mut summary = format!(
        "thread, compact (at most {max_bytes} bytes; tool results and long bodies by node and \
         size, reasoning left out): the newest {} record(s)",
        compact.records.len()
    );
    if compact.reasoning > 0 {
        write!(summary, " and {} reasoning-only node(s)", compact.reasoning)?;
    }
    match compact.left_out.len() {
        0 => summary.push_str("; nothing older"),
        _ => {
            let older: Vec<String> = compact
                .left_out
                .iter()
                .take(3)
                .map(|block| format!("{block:X}"))
                .collect();
            write!(
                summary,
                "; older records exist, the next back {}: `archive thread <it> --compact` \
                 reads on",
                older.join(", ")
            )?;
            if compact.left_out.len() > 3 {
                write!(summary, " (+{} more)", compact.left_out.len() - 3)?;
            }
        }
    }
    out.line(head(&summary, SUMMARY_ROOM - 1))?;
    for (_, record) in compact.records {
        out.line("---")?;
        out.text(record)?;
    }
    Ok(())
}
